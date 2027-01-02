//! The steps both binaries run, and the output helpers they share.

use crate::scenario::resolve;
use serde_json::{Map, Value};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Exit code for a failed scenario assertion. Observations name the cause.
pub const ASSERTION_EXIT: i32 = 99;

/// `Some(code)` ends the process with that code.
pub type StepResult = Result<Option<i32>, String>;

// Limits keep a mistaken scenario from exhausting memory. Each stays well
// above the deliberate overflow fixtures (1.2 MB records, 4 MiB+ answers).
/// Largest single generated string or raw write.
pub const MAX_GENERATED_BYTES: usize = 16 * 1024 * 1024;
/// Total text one `emit` payload may expand to.
const MAX_EXPANSION_BYTES: usize = 64 * 1024 * 1024;
const MAX_REPEAT: u64 = 100_000;
const DEFAULT_WAIT_MS: u64 = 10_000;

/// Floats below this carry every integer exactly; at or above it neighbours
/// share a value, so such a spelling cannot be trusted.
const MAX_EXACT_FLOAT: f64 = 9_007_199_254_740_992.0;

/// A scenario number as an integer. JSON Schema calls `5.0` an integer, but
/// serde_json keeps it a float, so both spellings are accepted here.
fn integer(value: &Value) -> Option<i128> {
    let number = value.as_number()?;
    if let Some(unsigned) = number.as_u64() {
        return Some(i128::from(unsigned));
    }
    if let Some(signed) = number.as_i64() {
        return Some(i128::from(signed));
    }
    let float = number.as_f64()?;
    (float.fract() == 0.0 && float.abs() < MAX_EXACT_FLOAT).then_some(float as i128)
}

/// The non-negative integer in `key`: `None` when the field is absent, an
/// error when it is present but not such an integer, so a malformed value
/// never behaves like an omitted one.
pub fn count(map: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    let Some(value) = map.get(key) else {
        return Ok(None);
    };
    integer(value)
        .and_then(|number| u64::try_from(number).ok())
        .map(Some)
        .ok_or_else(|| format!("{key} must be a non-negative integer, got {value}"))
}

/// The process exit code in `key`, checked to fit the platform's range.
pub fn status(map: &Map<String, Value>, key: &str) -> Result<Option<i32>, String> {
    let Some(value) = map.get(key) else {
        return Ok(None);
    };
    integer(value)
        .and_then(|number| i32::try_from(number).ok())
        .map(Some)
        .ok_or_else(|| format!("{key} must be an exit code that fits 32 bits, got {value}"))
}

/// Lock the file at `path` until this process ends.
pub fn hold_lock(path: &Path) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| format!("open lock {}: {error}", path.display()))?;
    file.lock()
        .map_err(|error| format!("lock {}: {error}", path.display()))?;
    // The lock must last as long as this process, so its handle is never closed.
    std::mem::forget(file);
    Ok(())
}

/// Whether a process holds the lock of the file at `path`.
pub fn lock_held(path: &Path) -> Result<bool, String> {
    let error = |error: io::Error| format!("probe lock {}: {error}", path.display());
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(error)?;
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(cause)) => Err(error(cause)),
    }
}

/// Run a step that does not depend on the binary: output, sleeping, files
/// and exit. `None` when the step is not one of these.
pub fn common_step(base: &Path, step: &Map<String, Value>) -> Option<StepResult> {
    run_common(base, step).transpose()
}

fn run_common(base: &Path, step: &Map<String, Value>) -> Result<Option<Option<i32>>, String> {
    let done = if let Some(value) = step.get("emit") {
        emit(step, value)?
    } else if let Some(line) = step.get("emit_raw").and_then(Value::as_str) {
        if line.is_empty() || line.contains(['\n', '\r']) {
            return Err("emit_raw needs one nonempty line".to_owned());
        }
        write_json_line(step, || Ok(line.to_owned()))?
    } else if let Some(text) = step.get("stdout").and_then(Value::as_str) {
        // A raw chunk can contain both a newline and the start of the next
        // frame. Both need to reach the pipe in the same write.
        match crate::stdio::unbuffered_stdout() {
            Ok(inner) => write_text(base, &mut Stdout::new(inner), step, text)?,
            Err(error) => {
                note_failure(error);
                None
            }
        }
    } else if let Some(text) = step.get("stderr").and_then(Value::as_str) {
        write_text(base, &mut io::stderr(), step, text)?
    } else if let Some(millis) = count(step, "sleep_ms")? {
        thread::sleep(Duration::from_millis(millis));
        None
    } else if let Some(name) = step.get("touch").and_then(Value::as_str) {
        touch(base, name)?
    } else if let Some(name) = step.get("write_pid").and_then(Value::as_str) {
        std::fs::write(resolve(base, name)?, process::id().to_string())
            .map_err(|error| format!("write_pid {name}: {error}"))?;
        None
    } else if let Some(name) = step.get("mkdir").and_then(Value::as_str) {
        std::fs::create_dir(resolve(base, name)?).map_err(|error| error.to_string())?;
        None
    } else if let Some(edit) = step.get("check_file") {
        let name = edit["path"].as_str().ok_or("check_file requires a path")?;
        let before = edit["contents"]
            .as_str()
            .ok_or("check_file requires contents")?;
        let path = resolve(base, name)?;
        let contents = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
        if contents != before {
            return Err(format!("unexpected contents in {name}"));
        }
        if let Some(replacement) = edit["replace"].as_str() {
            std::fs::write(path, replacement).map_err(|error| error.to_string())?;
        }
        None
    } else if let Some(names) = step.get("rename") {
        rename(base, names)?
    } else if let Some(names) = step.get("copy") {
        copy(base, names)?
    } else if let Some(name) = step.get("wait_for_file").and_then(Value::as_str) {
        let limit = count(step, "timeout_ms")?.unwrap_or(DEFAULT_WAIT_MS);
        wait_for_file(base, name, Duration::from_millis(limit))?
    } else if let Some(code) = status(step, "exit")? {
        Some(code)
    } else {
        return Ok(None);
    };
    Ok(Some(done))
}

fn repeat_of(step: &Map<String, Value>) -> Result<usize, String> {
    let repeat = count(step, "repeat")?.unwrap_or(1);
    usize::try_from(repeat).map_err(|_| "repeat is too large".to_owned())
}

fn chunk_of(step: &Map<String, Value>) -> Result<Option<usize>, String> {
    let size = count(step, "chunk_bytes")?;
    Ok(size.map(|size| usize::try_from(size.max(1)).unwrap_or(usize::MAX)))
}

/// Write one compact JSON line, `repeat` times.
fn emit(step: &Map<String, Value>, value: &Value) -> StepResult {
    write_json_line(step, || {
        let mut budget = MAX_EXPANSION_BYTES;
        Ok(expand(value, &mut budget)?.to_string())
    })
}

fn write_json_line(
    step: &Map<String, Value>,
    build: impl FnOnce() -> Result<String, String>,
) -> StepResult {
    let repeat = repeat_of(step)?;
    if repeat as u64 > MAX_REPEAT {
        return Err(format!("repeat {repeat} exceeds {MAX_REPEAT} lines"));
    }
    let mut line = build()?;
    line.push('\n');
    let chunk = chunk_of(step)?;
    let mut output = stdout();
    for _ in 0..repeat {
        if !write_bytes(&mut output, line.as_bytes(), chunk) {
            break;
        }
    }
    Ok(None)
}

/// Write raw text. The file `confirm` names appears only once all of it is
/// written and flushed, so a test can tell that the reader got it.
fn write_text(
    base: &Path,
    output: &mut impl Write,
    step: &Map<String, Value>,
    text: &str,
) -> StepResult {
    let text = repeated(text, repeat_of(step)?)?;
    if write_bytes(output, text.as_bytes(), chunk_of(step)?)
        && let Some(name) = step.get("confirm").and_then(Value::as_str)
    {
        touch(base, name)?;
    }
    Ok(None)
}

fn touch(base: &Path, name: &str) -> StepResult {
    File::create(resolve(base, name)?).map_err(|error| format!("touch {name}: {error}"))?;
    Ok(None)
}

/// Rename `[from, to]` within the scenario directory, as an updater swaps its
/// files. A link is moved, never followed, so both are plain file names.
fn rename(base: &Path, names: &Value) -> StepResult {
    let plain = |index: usize| {
        names[index]
            .as_str()
            .filter(|name| Path::new(name).file_name() == Some(name.as_ref()))
            .map(|name| base.join(name))
            .ok_or("rename requires two file names")
    };
    std::fs::rename(plain(0)?, plain(1)?).map_err(|error| format!("rename {names}: {error}"))?;
    Ok(None)
}

/// Copy `[from, to]` below the scenario directory, as an installer places files.
fn copy(base: &Path, names: &Value) -> StepResult {
    let path = |index: usize| {
        let name = names[index].as_str().ok_or("copy requires two paths")?;
        resolve(base, name)
    };
    std::fs::copy(path(0)?, path(1)?).map_err(|error| format!("copy {names}: {error}"))?;
    Ok(None)
}

/// Wait until the scenario file `name` exists.
pub fn wait_for_file(base: &Path, name: &str, limit: Duration) -> StepResult {
    let path = resolve(base, name)?;
    let started = Instant::now();
    while !path.exists() {
        if started.elapsed() > limit {
            return Err(format!("{} did not appear", path.display()));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(None)
}

/// Repeat text after checking the result size, so nothing large is allocated first.
pub fn repeated(text: &str, count: usize) -> Result<String, String> {
    match text.len().checked_mul(count) {
        Some(size) if size <= MAX_GENERATED_BYTES => Ok(text.repeat(count)),
        _ => Err(format!(
            "generated text would exceed {MAX_GENERATED_BYTES} bytes"
        )),
    }
}

/// Replace `{"$repeat": text, "count": n}` objects with the repeated text,
/// charging each expansion against `budget`.
fn expand(value: &Value, budget: &mut usize) -> Result<Value, String> {
    Ok(match value {
        Value::Object(map) => {
            if map.len() == 2
                && let Some(text) = map.get("$repeat").and_then(Value::as_str)
                && let Some(count) = count(map, "count")?
            {
                let count = usize::try_from(count).map_err(|_| "count is too large")?;
                let size = text.len().saturating_mul(count);
                if size > *budget {
                    return Err(format!(
                        "expansion would exceed {MAX_EXPANSION_BYTES} bytes"
                    ));
                }
                *budget -= size;
                return repeated(text, count).map(Value::String);
            }
            Value::Object(
                map.iter()
                    .map(|(key, item)| Ok((key.clone(), expand(item, budget)?)))
                    .collect::<Result<_, String>>()?,
            )
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| expand(item, budget))
                .collect::<Result<_, _>>()?,
        ),
        other => other.clone(),
    })
}

static STDOUT_FLUSHED: AtomicU64 = AtomicU64::new(0);
/// The kind of the first write or flush error a `Stdout` hit.
static STDOUT_FAILURE: Mutex<Option<io::ErrorKind>> = Mutex::new(None);

/// Stdout that counts the bytes it flushed successfully, so a caller can tell
/// that a step really put output on the pipe.
pub struct Stdout<W> {
    inner: W,
    unflushed: u64,
}

pub fn stdout() -> Stdout<io::Stdout> {
    Stdout::new(io::stdout())
}

impl<W> Stdout<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            unflushed: 0,
        }
    }
}

/// Bytes every `Stdout` has flushed so far.
pub fn stdout_flushed() -> u64 {
    STDOUT_FLUSHED.load(Ordering::SeqCst)
}

/// The kind of the first error a `Stdout` write or flush failed with, such
/// as `BrokenPipe` once the reader is gone.
pub fn stdout_failure() -> Option<io::ErrorKind> {
    *STDOUT_FAILURE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// Remember the first failure of the output pipe, then pass it on.
fn note_failure(error: io::Error) -> io::Error {
    STDOUT_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_or_insert(error.kind());
    error
}

impl<W: Write> Write for Stdout<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(data).map_err(note_failure)?;
        self.unflushed += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush().map_err(note_failure)?;
        STDOUT_FLUSHED.fetch_add(std::mem::take(&mut self.unflushed), Ordering::SeqCst);
        Ok(())
    }
}

/// Write and flush, optionally in chunks. Returns false once the reader is gone.
pub fn write_bytes(output: &mut impl Write, data: &[u8], chunk: Option<usize>) -> bool {
    let size = chunk.unwrap_or(data.len().max(1));
    for part in data.chunks(size) {
        if output
            .write_all(part)
            .and_then(|()| output.flush())
            .is_err()
        {
            return false;
        }
    }
    true
}

pub fn write_json(output: &mut impl Write, value: &Value) {
    write_bytes(output, format!("{value}\n").as_bytes(), None);
}

/// The argument that makes a fake CLI run as a grandchild of another one.
pub const GRANDCHILD_FLAG: &str = "--fake-cli-grandchild";

/// Start a copy of this binary that shares stdout and stderr, as a CLI's helper would.
pub fn spawn_grandchild(base: &Path, steps: &Value) -> Result<(), String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("locate fake-cli: {error}"))?;
    Command::new(executable)
        .arg(GRANDCHILD_FLAG)
        .arg(base)
        .arg(steps.to_string())
        .stdin(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|error| format!("spawn grandchild: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A reader that is gone: every write or every flush fails.
    struct Broken {
        writes: bool,
    }

    impl Write for Broken {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.writes {
                Ok(data.len())
            } else {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn only_a_written_and_flushed_text_is_confirmed() {
        let base = std::env::temp_dir().join(format!("steps-confirm-{}", process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let step = json!({ "confirm": "sent" });
        let step = step.as_object().unwrap();
        for writes in [false, true] {
            write_text(&base, &mut Broken { writes }, step, "secret").unwrap();
            assert!(!base.join("sent").exists(), "writes: {writes}");
        }
        write_text(&base, &mut Vec::new(), step, "secret").unwrap();
        assert!(base.join("sent").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
