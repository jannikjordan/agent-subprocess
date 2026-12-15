//! Locating, loading and observing a scenario.

use crate::staging::Staging;
use serde_json::{Map, Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process;

const SIDECAR_SUFFIX: &str = ".scenario.json";
/// A scenario bigger than this is a mistake, not a fixture.
const MAX_SCENARIO_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_OBSERVATIONS: &str = "observations.jsonl";

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The sidecar scenario of this executable, when one exists.
pub fn sidecar() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let mut name = executable.file_name()?.to_os_string();
    name.push(SIDECAR_SUFFIX);
    let path = executable.with_file_name(name);
    path.is_file().then_some(path)
}

/// The scenario path and the arguments that remain for the program. The
/// scenario path is a fixed launcher argument, because the library passes
/// only an allowlisted environment to the processes it starts. A sidecar file
/// takes precedence, and then every argument belongs to the program.
fn locate<'a>(args: &'a [String], usage: &str) -> Result<(PathBuf, &'a [String]), String> {
    if let Some(path) = sidecar() {
        return Ok((path, args));
    }
    match args.split_first() {
        Some((path, rest)) => Ok((absolute(Path::new(path)), rest)),
        None => Err(format!("usage: {usage}")),
    }
}

fn load(path: &Path) -> Result<Value, String> {
    let file = File::open(path).map_err(|error| format!("cannot read scenario: {error}"))?;
    let mut text = String::new();
    file.take(MAX_SCENARIO_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("cannot read scenario: {error}"))?;
    if text.len() as u64 > MAX_SCENARIO_BYTES {
        return Err(format!("the scenario exceeds {MAX_SCENARIO_BYTES} bytes"));
    }
    let value: Value =
        serde_json::from_str(&text).map_err(|error| format!("invalid scenario JSON: {error}"))?;
    if !value.is_object() {
        return Err("the scenario must be a JSON object".to_owned());
    }
    Ok(value)
}

/// Resolve a path the scenario names. It must stay inside the scenario's
/// directory, so a fixture cannot touch files elsewhere. The check follows
/// symbolic links and junctions: an existing target, or the directory that
/// will hold a new one, must resolve to a place under the directory.
pub fn resolve(base: &Path, name: &str) -> Result<PathBuf, String> {
    let relative = Path::new(name);
    let plain = !relative.as_os_str().is_empty()
        && relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
    let outside =
        || format!("path {name:?} must be relative and stay inside the scenario directory");
    if !plain {
        return Err(outside());
    }
    let path = base.join(relative);
    let root = fs::canonicalize(base).map_err(|error| format!("scenario directory: {error}"))?;
    // A dangling link exists but cannot be resolved, so it is refused too.
    let anchor = if path.symlink_metadata().is_ok() {
        fs::canonicalize(&path)
    } else {
        fs::canonicalize(path.parent().unwrap_or(base))
    };
    match anchor {
        Ok(anchor) if anchor.starts_with(&root) => Ok(path),
        _ => Err(outside()),
    }
}

/// A scenario with where it lives and where its observations go.
pub struct Opened<'a> {
    pub scenario: Value,
    /// The scenario's directory; relative scenario paths resolve against it.
    pub base: PathBuf,
    pub observations: PathBuf,
    /// The arguments left for the program.
    pub args: &'a [String],
}

/// Find and load the scenario named by the launcher arguments or the sidecar.
pub fn open<'a>(args: &'a [String], usage: &str) -> Result<Opened<'a>, String> {
    let (path, args) = locate(args, usage)?;
    let scenario = load(&path)?;
    let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let name = scenario
        .get("observe")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_OBSERVATIONS);
    let observations = resolve(&base, name)?;
    // Keep writing to an existing in-scenario link's target after replacement.
    let observations = fs::canonicalize(&observations).unwrap_or(observations);
    Ok(Opened {
        scenario,
        base,
        observations,
        args,
    })
}

/// Appends one JSON object per line, tagged with the invocation kind and PID.
#[derive(Clone)]
pub struct Observer {
    path: PathBuf,
    kind: &'static str,
}

impl Observer {
    pub fn new(path: PathBuf, kind: &'static str) -> Self {
        Self { path, kind }
    }

    /// Append one record. A failure is returned, because a missing record
    /// would make a runner's evidence look complete when it is not.
    pub fn record(&self, entry: Value) -> Result<(), String> {
        let mut entry = match entry {
            Value::Object(map) => map,
            other => Map::from_iter([("value".to_owned(), other)]),
        };
        entry.insert("kind".to_owned(), json!(self.kind));
        entry.insert("pid".to_owned(), json!(process::id()));
        let mut line = Value::Object(entry).to_string();
        line.push('\n');
        append_record(&self.path, |file| file.write_all(line.as_bytes()))
            .map_err(|error| format!("cannot write observations {}: {error}", self.path.display()))
    }
}

fn append_record(
    path: &Path,
    write_record: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    // Lock a stable sibling because replacing the log would leave its
    // existing lock on the old file. The next writer must copy the new log.
    let mut lock_name = path.file_name().unwrap_or_default().to_owned();
    lock_name.push(".lock");
    let lock_path = path.with_file_name(lock_name);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let lock = options.open(lock_path)?;
    lock.lock()?;

    let (staging, mut file) = Staging::create(path)?;
    match File::open(path) {
        Ok(mut current) => {
            io::copy(&mut current, &mut file)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // The core can kill the fake during a write. Readers must still see
    // the previous log until every byte of the new record is in place.
    write_record(&mut file)?;
    drop(file);
    fs::rename(staging.path(), path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread};

    #[test]
    fn interrupted_append_leaves_only_complete_observations_visible() {
        let directory = std::env::temp_dir().join(format!("fake-observations-{}", process::id()));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("observations.jsonl");
        let before = b"{\"first\":true}\n";
        append_record(&path, |file| file.write_all(before)).unwrap();

        let failure = append_record(&path, |file| {
            file.write_all(b"{\"second\":")?;
            assert_eq!(fs::read(&path)?, before);
            Err(io::Error::other("simulated interrupted write"))
        });
        assert!(failure.is_err());
        assert_eq!(fs::read(&path).unwrap(), before);

        let after = b"{\"third\":true}\n";
        append_record(&path, |file| file.write_all(after)).unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            [before.as_slice(), after].concat()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn concurrent_observers_preserve_each_others_records() {
        let directory =
            std::env::temp_dir().join(format!("fake-concurrent-observations-{}", process::id()));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("observations.jsonl");
        let observer = Observer::new(path.clone(), "test");
        let start = Barrier::new(4);
        thread::scope(|scope| {
            for worker in 0..4 {
                let observer = observer.clone();
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for entry in worker * 16..(worker + 1) * 16 {
                        observer.record(json!(entry)).unwrap();
                    }
                });
            }
        });
        let mut entries: Vec<_> = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["value"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        entries.sort_unstable();
        assert_eq!(entries, (0..64).collect::<Vec<_>>());
        fs::remove_dir_all(directory).unwrap();
    }
}
