//! Locating, loading and observing a scenario.

use serde_json::{Map, Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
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
    reject_inexact_numbers(&text)?;
    let value: Value =
        serde_json::from_str(&text).map_err(|error| format!("invalid scenario JSON: {error}"))?;
    if !value.is_object() {
        return Err("the scenario must be a JSON object".to_owned());
    }
    Ok(value)
}

/// serde_json turns `5.0000000000000001` into the float 5.0 before any step
/// can see the spelling, so a count or exit code could silently change. A
/// number that is written with a fraction or exponent and whose value is
/// whole must therefore be spelled as an integer plus an optional `.0`
/// suffix; anything else (`5.0000000000000001`, `1e2`) is refused here, while
/// the text is still exact. Fractional values such as `12.5` are unaffected.
fn reject_inexact_numbers(text: &str) -> Result<(), String> {
    let bytes = text.as_bytes();
    let (mut at, mut in_string) = (0, false);
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if in_string => at += 1,
            b'"' => in_string = !in_string,
            b'-' | b'0'..=b'9' if !in_string => {
                let length = bytes[at..]
                    .iter()
                    .take_while(|byte| {
                        matches!(byte, b'-' | b'+' | b'.' | b'0'..=b'9' | b'e' | b'E')
                    })
                    .count();
                let literal = &text[at..at + length];
                if literal.contains(['.', 'e', 'E']) && !is_plain_integer(literal) {
                    let whole = literal
                        .parse::<f64>()
                        .is_ok_and(|float| float.fract() == 0.0);
                    if whole {
                        return Err(format!(
                            "number {literal} must be spelled as an integer, with at most a .0 suffix"
                        ));
                    }
                }
                at += length;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    Ok(())
}

/// `-?digits`, optionally followed by `.` and only zeros.
fn is_plain_integer(literal: &str) -> bool {
    let digits = literal.strip_prefix('-').unwrap_or(literal);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    !whole.is_empty()
        && whole.bytes().all(|byte| byte.is_ascii_digit())
        && fraction.bytes().all(|byte| byte == b'0')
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
    Ok(Opened {
        scenario,
        base,
        observations,
        args,
    })
}

/// Appends one JSON object per line, tagged with the invocation kind and PID.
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
        // One write per line keeps entries whole when processes append concurrently.
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| file.write_all(line.as_bytes()))
            .map_err(|error| format!("cannot write observations {}: {error}", self.path.display()))
    }
}
