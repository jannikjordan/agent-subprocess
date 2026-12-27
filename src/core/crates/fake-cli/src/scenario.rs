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
const OBSERVATION_STATE: &str = ".fake-observations";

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
    resolve_paths(base, name).map(|(path, _)| path)
}

fn resolve_paths(base: &Path, name: &str) -> Result<(PathBuf, PathBuf), String> {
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
    let reserved = || format!("path {name:?} is reserved for observations");
    if observation_state_path(relative) {
        return Err(reserved());
    }
    let path = base.join(relative);
    let root = fs::canonicalize(base).map_err(|error| format!("scenario directory: {error}"))?;
    // A dangling link exists but cannot be resolved, so it is refused too.
    let resolved = match path.symlink_metadata() {
        Ok(_) => fs::canonicalize(&path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::canonicalize(path.parent().unwrap_or(base))
                .map(|parent| parent.join(path.file_name().unwrap_or_default()))
        }
        Err(error) => Err(error),
    }
    .map_err(|_| outside())?;
    if !resolved.starts_with(root) {
        return Err(outside());
    }
    if observation_state_path(&resolved) {
        return Err(reserved());
    }
    Ok((path, resolved))
}

fn observation_state_path(path: &Path) -> bool {
    path.components().any(|part| {
        matches!(part, Component::Normal(name) if name.eq_ignore_ascii_case(OBSERVATION_STATE))
    })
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

/// The arguments after the program's own name, as a scripted binary reads them.
pub fn arguments() -> Vec<String> {
    std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

/// `open`, or end the process with exit code 2 and the reason under the name
/// `program`. `unopened` runs first, with that reason.
pub fn open_or_exit<'a>(
    args: &'a [String],
    usage: &str,
    program: &str,
    unopened: impl FnOnce(&str),
) -> Opened<'a> {
    open(args, usage).unwrap_or_else(|message| {
        unopened(&message);
        eprintln!("{program}: {message}");
        process::exit(2);
    })
}

/// Find and load the scenario named by the launcher arguments or the sidecar.
fn open<'a>(args: &'a [String], usage: &str) -> Result<Opened<'a>, String> {
    let (path, args) = locate(args, usage)?;
    let scenario = load(&path)?;
    let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let name = scenario
        .get("observe")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_OBSERVATIONS);
    // Keep writing to an existing in-scenario link's target after replacement.
    let (_, observations) = resolve_paths(&base, name)?;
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

    /// Record a failed assertion, and leave a note where the log cannot hold it.
    pub fn record_failure(&self, message: &str) {
        let unlogged = self.record(json!({ "assertion_failed": message })).is_err();
        if unlogged || message.starts_with("cannot write observations") {
            leave_failure_note(&self.path, message);
        }
    }
}

fn append_record(
    path: &Path,
    write_record: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let state = state_directory(path)?;

    // The lock serializes all logs in this directory, including across replacements.
    let _lock = observation_lock(&state.join("lock"))?;
    let pending = state.join("pending");
    // With no other writer holding the lock, any pending file is from an aborted write.
    match past_foreign_handle(|| fs::remove_file(&pending)) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let (staging, mut file) = Staging::create_at(pending)?;
    match past_foreign_handle(|| File::open(path)) {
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
    past_foreign_handle(|| fs::rename(staging.path(), path))
}

/// Repeat a step on a log that another program, such as a virus scanner, holds
/// open for a moment. Windows refuses the step then; Unix does not.
fn past_foreign_handle<T>(mut step: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        let held = [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION];
        let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < end {
            match step() {
                Err(error)
                    if error
                        .raw_os_error()
                        .is_some_and(|code| held.contains(&code.cast_unsigned())) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                outcome => return outcome,
            }
        }
    }
    step()
}

/// Leave a file that says why a fake failed, for a fake whose log cannot be
/// written. A runner that finds one must not trust what the fake answered.
/// Best effort: there is nowhere left to report a failure of this.
fn leave_failure_note(observations: &Path, message: &str) {
    let Ok(state) = state_directory(observations) else {
        return;
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let note = state.join(format!("failed-{}-{stamp}", process::id()));
    if let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(note) {
        let _ = file.write_all(message.as_bytes());
    }
}

/// Leave the note of a fake whose scenario could not be opened, beside it.
pub fn note_unopened(args: &[String], usage: &str, message: &str) {
    let Ok((path, _)) = locate(args, usage) else {
        return;
    };
    leave_failure_note(&path, message);
}

/// The reserved directory beside a log, created where it is missing. It must be a
/// directory of its own, so nothing written there lands elsewhere.
fn state_directory(observations: &Path) -> io::Result<PathBuf> {
    let parent = observations.parent().unwrap_or_else(|| Path::new("."));
    let state = fs::canonicalize(parent)?.join(OBSERVATION_STATE);
    match fs::create_dir(&state) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if !state.symlink_metadata()?.is_dir() || fs::canonicalize(&state)? != state {
        return Err(io::Error::other(
            "the reserved observation directory must be a regular directory",
        ));
    }
    Ok(state)
}

fn observation_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let lock = match options.open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match options.clone().create_new(true).open(path) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            // Some shared filesystems attach a different lock to the creating handle.
            options.open(path)?
        }
        opened => opened?,
    };
    if !lock.metadata()?.is_file() || observation_lock_links(&lock)? != 1 {
        return Err(io::Error::other(
            "the reserved observation lock must be a regular file with one link",
        ));
    }
    lock.lock()?;
    Ok(lock)
}

#[cfg(unix)]
fn observation_lock_links(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink())
}

#[cfg(windows)]
fn observation_lock_links(file: &File) -> io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file handle is open and info is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(info.nNumberOfLinks))
}

#[cfg(test)]
#[path = "../tests/common/private_directory.rs"]
mod test_directory;

#[cfg(test)]
mod tests {
    use super::test_directory::private_directory;
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::sync::{Barrier, mpsc};
    use std::{thread, time::Duration};

    #[test]
    fn observation_tests_get_fresh_private_directories() {
        let first = private_directory();
        let second = private_directory();
        assert_ne!(first, second);
        fs::remove_dir_all(first).unwrap();
        fs::remove_dir_all(second).unwrap();
    }

    #[test]
    fn interrupted_append_leaves_only_complete_observations_visible() {
        let directory = private_directory();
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

    #[cfg(windows)]
    #[test]
    fn an_append_waits_for_a_handle_that_refuses_replacement() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let directory = private_directory();
        let path = directory.join("observations.jsonl");
        append_record(&path, |file| file.write_all(b"first\n")).unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
            .unwrap();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(held);
        });

        append_record(&path, |file| file.write_all(b"second\n")).unwrap();

        release.join().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first\nsecond\n");
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_note_follows_no_link_out_of_the_scenario() {
        let directory = private_directory();
        let elsewhere = private_directory();
        std::os::unix::fs::symlink(&elsewhere, directory.join(OBSERVATION_STATE)).unwrap();
        leave_failure_note(&directory.join("observations.jsonl"), "lost");
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(elsewhere).unwrap();
    }

    #[test]
    fn a_failure_note_is_a_new_file_each_time() {
        let directory = private_directory();
        let path = directory.join("observations.jsonl");
        leave_failure_note(&path, "first");
        leave_failure_note(&path, "second");
        let notes = fs::read_dir(directory.join(OBSERVATION_STATE))
            .unwrap()
            .count();
        assert_eq!(notes, 2);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn concurrent_observers_preserve_each_others_records() {
        let directory = private_directory();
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

    #[test]
    fn observers_reject_hard_links_to_the_lock() {
        let directory = private_directory();
        let path = directory.join("observations.jsonl");
        let observer = Observer::new(path.clone(), "test");
        observer.record(json!("committed")).unwrap();
        let committed = fs::read(&path).unwrap();
        fs::hard_link(
            directory.join(OBSERVATION_STATE).join("lock"),
            directory.join("lock-alias"),
        )
        .unwrap();
        let error = observer.record(json!("rejected")).unwrap_err();
        assert!(error.contains("regular file with one link"), "{error}");
        assert_eq!(fs::read(path).unwrap(), committed);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn next_append_reclaims_staging_left_by_a_killed_writer() {
        const CHILD_PATH: &str = "FAKE_OBSERVATION_CRASH_TEST_PATH";
        const READY: &str = "partial observation staged";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            append_record(Path::new(&path), |file| {
                file.write_all(b"{\"second\":")?;
                println!("{READY}");
                io::stdout().flush()?;
                // Keep the lock and stage until the kill, even if stdin closes.
                loop {
                    thread::park();
                }
            })
            .unwrap();
            return;
        }

        let directory = private_directory();
        let path = directory.join("observations.jsonl");
        let pending = directory.join(OBSERVATION_STATE).join("pending");
        let before = b"{\"first\":true}\n";
        append_record(&path, |file| file.write_all(before)).unwrap();

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "scenario::tests::next_append_reclaims_staging_left_by_a_killed_writer",
                "--nocapture",
            ])
            .env(CHILD_PATH, &path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (ready, waiting) = mpsc::channel();
        let reader = thread::spawn(move || {
            if BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .any(|line| line.contains(READY))
            {
                let _ = ready.send(());
            }
        });
        let staged = waiting.recv_timeout(Duration::from_secs(10));
        let killed = child.kill();
        let status = child.wait().unwrap();
        reader.join().unwrap();
        staged.expect("the child staged a partial record");
        killed.unwrap();
        assert!(!status.success());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(
            fs::read(&pending).unwrap(),
            [before.as_slice(), b"{\"second\":"].concat()
        );

        let after = b"{\"third\":true}\n";
        append_record(&path, |file| file.write_all(after)).unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            [before.as_slice(), after].concat()
        );
        assert!(!pending.exists(), "the abandoned stage is still present");
        fs::remove_dir_all(directory).unwrap();
    }
}
