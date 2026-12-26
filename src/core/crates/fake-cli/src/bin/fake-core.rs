//! Scripted stand-in for `agent-subprocess-core`, for testing an SDK's side
//! of protocol 1 without a real core or provider.
//!
//! Usage: `fake-core <scenario.json>`, or a sidecar file named
//! `<executable>.scenario.json` for a launcher that can pass no arguments
//! (an SDK starts the core by path alone). The scenario format is
//! `src/protocol/schema/fake-core-scenario.schema.json`.
//!
//! The fake runs the scenario's steps in order, then exits with code 0.
//! Everything it learns about stdin goes to the observations file. No fake can
//! detect every early write; these records make a violation visible:
//!
//! - `checkpoint`: before the fake first writes or reads, a snapshot of how
//!   many bytes were already in the stdin pipe (`pending`; `null` when stdin
//!   is not a pipe). Nothing has consumed them, so this is a fact about the
//!   pipe. Above 0 means the SDK wrote before it saw any output.
//! - `first_output`: written after the first step whose output was flushed
//!   to the pipe successfully and nonempty (`bytes` says how much; a raw step
//!   can end mid-frame, so no complete frame is claimed), with the `pending`
//!   count at that moment. The SDK may have read the output and replied by
//!   then, so a count here is a lead to compare with the reads, not proof
//!   alone; with `on_demand` and no reader running it holds every byte sent
//!   so far. Its step may be one that was not announced as a write, such as
//!   a `read_stdin`; the record names it.
//! - `write_failed`: the first step whose output the pipe refused, with the
//!   error kind (`BrokenPipe` once the SDK closed its read end). A late
//!   reply the SDK never reads shows here instead of vanishing.
//! - record order: `seq` numbers the records in the order they were appended
//!   (not when bytes crossed the pipe). The reader starts after the
//!   checkpoint and a `write` record precedes the output it announces, so a
//!   `read` with a lower `seq` than the first `write` is early input too.
//!
//! `check_frame` validates the first complete line the fake read against the
//! protocol's message schema, with the same validator as the Rust schema
//! tests, so every SDK runner judges its request frame by one implementation.
//!
//! `fake-core --check-sdk-cases` validates SDK conformance cases instead:
//! it reads one JSON array of cases on stdin and prints one JSON array with
//! the `sdk-case.schema.json` errors of each, in order, so an SDK runner
//! checks every case it discovers by the same validator as the Rust tests.
//!
//! What stays undetectable: with a running reader, bytes that arrive after
//! the `write` record and before the output is flushed cannot be told from a
//! reply to the frame's first bytes. An SDK runner must record its own first
//! stdin write against receipt of the complete `hello`.

use fake_cli::scenario::{self, Observer};
use fake_cli::schemas;
use fake_cli::stdio::{self, Readiness, Stream};
use fake_cli::steps::{
    ASSERTION_EXIT, MAX_GENERATED_BYTES, StepResult, common_step, count, stdout, stdout_failure,
    stdout_flushed, write_bytes,
};
use serde_json::{Map, Value, json};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const USAGE: &str = "fake-core <scenario.json> | fake-core --check-sdk-cases";
/// Validate SDK conformance cases on stdin instead of running a scenario.
const CHECK_SDK_CASES_FLAG: &str = "--check-sdk-cases";
/// Started by `spawn`: `--fake-core-holder <milliseconds> [<ready> <release>
/// [acknowledge] [--done <done>]]` keeps the output pipes it inherited open
/// until the release file exists or the time is up, and creates the ready
/// file once it holds them.
const HOLDER_FLAG: &str = "--fake-core-holder";
/// Holder argument that asks for the acknowledgment.
const ACKNOWLEDGE: &str = "acknowledge";
/// Holder argument before the file it creates once it closed its outputs.
const DONE_FLAG: &str = "--done";
/// The longest request line `check_frame` keeps: the protocol's 8 MiB cap.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// What a released holder writes to the stdout it inherited.
const HOLDER_ACK: &[u8] = b"holder released\n";
const READ_CHUNK: usize = 8192;
/// How long the reader waits for input before it looks at its state again.
/// It bounds how long shutdown waits for a read that is just starting.
const READ_POLL_MS: u64 = 10;
/// Why a scenario cannot read an unsupported stdin.
const UNSUPPORTED_STDIN: &str = "stdin is a console, a socket or another device the fake cannot wait on; read_stdin needs a pipe, a file or the null device";
const FLOOD_BLOCK_BYTES: usize = 64 * 1024;
const MAX_FLOOD_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_HOLD_MS: u64 = 600_000;
/// Step keys that write to stdout; each is announced by a `write` record.
const STDOUT_STEPS: [&str; 5] = ["emit", "emit_raw", "stdout", "stdout_hex", "flood"];
/// Step keys that need the stdin reader to exist.
const STDIN_STEPS: [&str; 1] = ["read_stdin"];
fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if args.first().map(String::as_str) == Some(HOLDER_FLAG) {
        process::exit(hold(&args[1..]));
    }
    if args == [CHECK_SDK_CASES_FLAG] {
        process::exit(match check_sdk_cases() {
            Ok(()) => 0,
            Err(message) => {
                eprintln!("fake-core: {message}");
                2
            }
        });
    }
    let opened = match scenario::open(&args, USAGE) {
        Ok(opened) => opened,
        Err(message) => {
            eprintln!("fake-core: {message}");
            process::exit(2);
        }
    };
    let on_demand = opened.scenario.get("stdin").and_then(Value::as_str) == Some("on_demand");
    let steps = opened
        .scenario
        .get("steps")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let checks_frame = steps.iter().any(|step| step.get("check_frame").is_some());
    let shared = Arc::new(Shared::new(
        Observer::new(opened.observations, "core"),
        on_demand,
        checks_frame,
    ));
    let outcome = run_steps(&shared, &opened.base, steps);
    // Completed reads are on record before the terminal record, so the file
    // is whole when the process is gone.
    let stopped = shared.shutdown();
    let outcome = outcome.and_then(|code| stopped.map(|()| code));
    let code = match outcome {
        Ok(code) => code,
        Err(message) => {
            // Best effort: the failure may be that observations cannot be written.
            let _ = shared.record("assertion_failed", json!({ "message": message }));
            eprintln!("fake-core: assertion failed: {message}");
            ASSERTION_EXIT
        }
    };
    let unread = stdio::stdin_pending();
    if let Err(message) = shared.record("exit", json!({ "code": code, "unread": unread })) {
        eprintln!("fake-core: {message}");
        process::exit(ASSERTION_EXIT);
    }
    process::exit(code);
}

/// Hold the inherited output pipes, as `spawn` describes. The acknowledgment
/// is written only when asked for and only after the release file was seen,
/// never when the deadline ran out.
fn hold(args: &[String]) -> i32 {
    let Some(millis) = args.first().and_then(|value| value.parse().ok()) else {
        return 2;
    };
    if let [_, ready, release, rest @ ..] = args {
        if File::create(ready).is_err() {
            return 2;
        }
        let deadline = Instant::now() + Duration::from_millis(millis);
        while !Path::new(release).exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let released = Path::new(release).exists();
        if rest.iter().any(|arg| arg == ACKNOWLEDGE) && released {
            let _ = io::stdout().write_all(HOLDER_ACK);
        }
        if let Some(done) = rest
            .iter()
            .position(|arg| arg == DONE_FLAG)
            .and_then(|index| rest.get(index + 1))
        {
            // The done file proves the inherited outputs are closed, so a
            // fixture can wait for it instead of for an exit it cannot see.
            if stdio::close(&[Stream::Stdout, Stream::Stderr]).is_err()
                || File::create(done).is_err()
            {
                return 2;
            }
        }
    } else {
        thread::sleep(Duration::from_millis(millis));
    }
    0
}

/// How much stdin the reader may take.
#[derive(Clone, Copy, PartialEq)]
enum Allowance {
    Unlimited,
    /// This many more bytes; 0 parks the reader.
    Bytes(u64),
    /// One byte at a time until this many more line feeds were read, so the
    /// read ends exactly after the last of them; 0 parks the reader.
    Lines(u64),
}

struct Reader {
    allowance: Allowance,
    started: bool,
    /// The reader is between deciding to read and having logged what it read.
    busy: bool,
    eof: bool,
    /// The reader stopped without reading because stdin is a handle it
    /// cannot wait on; see `stdio::Readiness::Unsupported`.
    unsupported: bool,
    done: bool,
    closing: bool,
    failure: Option<String>,
}

/// How the reader reaches stdin: its readiness, and the unbuffered
/// duplicate it reads from. A test replaces them.
struct StdinAccess {
    wait: fn(u64) -> io::Result<Readiness>,
    open: fn() -> io::Result<File>,
}

/// The observations file, the stdin reader and what ties them together.
struct Shared {
    observer: Observer,
    stdin: StdinAccess,
    on_demand: bool,
    /// The next sequence number; its lock also orders the appends.
    next: Mutex<u64>,
    reader: Mutex<Reader>,
    /// The first line the reader took, up to its line feed, kept only for a
    /// scenario with `check_frame` and at most `MAX_FRAME_BYTES` long.
    first_line: Mutex<Option<Vec<u8>>>,
    changed: Condvar,
}

impl Shared {
    fn new(observer: Observer, on_demand: bool, checks_frame: bool) -> Self {
        Self {
            observer,
            stdin: StdinAccess {
                wait: stdio::wait_for_stdin,
                open: stdio::unbuffered_stdin,
            },
            on_demand,
            next: Mutex::new(0),
            reader: Mutex::new(Reader {
                allowance: if on_demand {
                    Allowance::Bytes(0)
                } else {
                    Allowance::Unlimited
                },
                started: false,
                busy: false,
                eof: false,
                unsupported: false,
                done: false,
                closing: false,
                failure: None,
            }),
            changed: Condvar::new(),
            first_line: Mutex::new(checks_frame.then(Vec::new)),
        }
    }

    fn record(&self, event: &str, detail: Value) -> Result<(), String> {
        let mut next = lock(&self.next);
        let mut entry = match detail {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        entry.insert("seq".to_owned(), json!(*next));
        entry.insert("event".to_owned(), json!(event));
        self.observer.record(Value::Object(entry))?;
        *next += 1;
        Ok(())
    }

    /// Record the checkpoint and start the reader, once. Called before the
    /// fake's first output or read, so the pipe still holds everything the
    /// SDK sent so far.
    fn start_reader(self: &Arc<Self>) -> Result<(), String> {
        if lock(&self.reader).started {
            return Ok(());
        }
        self.record("checkpoint", json!({ "pending": stdio::stdin_pending() }))?;
        // Set only once the thread exists, so a failed checkpoint leaves
        // nothing for shutdown to wait for.
        lock(&self.reader).started = true;
        let reader = Arc::clone(self);
        thread::spawn(move || reader.run_reader());
        Ok(())
    }

    /// Run the reader and keep how it ended, so the steps can fail on it.
    fn run_reader(&self) {
        let result = self.read_loop();
        let mut reader = lock(&self.reader);
        reader.done = true;
        reader.busy = false;
        if let Err(message) = result {
            reader.failure.get_or_insert(message);
        }
        drop(reader);
        self.changed.notify_all();
    }

    /// Read stdin in chunks, never more than the allowance, and log each
    /// chunk before the allowance shrinks. A read starts only when stdin has
    /// data or has ended, so it never blocks and shutdown can wait for it.
    /// On a handle it cannot wait on no read can be known not to block, so
    /// the reader records `stdin_unsupported` and stops before the first: an
    /// output-only run goes on, and `read_until` fails. Stdin is duplicated
    /// only for the first read: a socket may refuse the duplication.
    fn read_loop(&self) -> Result<(), String> {
        let mut input: Option<File> = None;
        let mut buffer = [0u8; READ_CHUNK];
        while let Some((limit, line)) = self.begin_read() {
            let readiness = (self.stdin.wait)(READ_POLL_MS)
                .map_err(|error| format!("wait for stdin: {error}"))?;
            if readiness == Readiness::Unsupported {
                self.record("stdin_unsupported", Value::Null)?;
                lock(&self.reader).unsupported = true;
                return Ok(());
            }
            let mut taken = 0;
            let mut newlines = 0;
            if readiness == Readiness::Ready {
                let input = match &mut input {
                    Some(input) => input,
                    None => input.insert(
                        (self.stdin.open)().map_err(|error| format!("open stdin: {error}"))?,
                    ),
                };
                match self.read_chunk(input, &mut buffer[..limit], line) {
                    Ok(0) => {
                        self.record("eof", Value::Null)?;
                        lock(&self.reader).eof = true;
                        return Ok(());
                    }
                    Ok(count) => {
                        let hex: String = buffer[..count]
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect();
                        self.record("read", json!({ "hex": hex }))?;
                        if let Some(line) = lock(&self.first_line).as_mut() {
                            keep_first_line(line, &buffer[..count]);
                        }
                        taken = count as u64;
                        newlines = buffer[..count]
                            .iter()
                            .filter(|byte| **byte == b'\n')
                            .count() as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(format!("read stdin: {error}")),
                }
            }
            self.end_read(taken, newlines);
        }
        Ok(())
    }

    /// Batch a line's observations without taking any bytes beyond its LF.
    /// Poll between bytes so a partial line cannot block shutdown or a checkpoint.
    fn read_chunk(&self, input: &mut File, buffer: &mut [u8], line: bool) -> io::Result<usize> {
        if !line {
            return input.read(buffer);
        }
        let mut count = 0;
        while count < buffer.len() {
            match input.read(&mut buffer[count..count + 1]) {
                Ok(0) => break,
                Ok(_) => count += 1,
                Err(error) if count == 0 => return Err(error),
                Err(_) => break,
            }
            if buffer[count - 1] == b'\n' || (self.stdin.wait)(0)? != Readiness::Ready {
                break;
            }
        }
        Ok(count)
    }

    /// Wait for permission to read. `None` when the fake is shutting down.
    fn begin_read(&self) -> Option<(usize, bool)> {
        let mut reader = lock(&self.reader);
        loop {
            if reader.closing {
                return None;
            }
            let limit = match reader.allowance {
                Allowance::Unlimited => READ_CHUNK,
                Allowance::Bytes(0) => {
                    reader = self.changed.wait(reader).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                Allowance::Bytes(bytes) => {
                    usize::try_from(bytes).map_or(READ_CHUNK, |bytes| bytes.min(READ_CHUNK))
                }
                Allowance::Lines(0) => {
                    reader = self.changed.wait(reader).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                Allowance::Lines(_) => READ_CHUNK,
            };
            reader.busy = true;
            return Some((limit, matches!(reader.allowance, Allowance::Lines(_))));
        }
    }

    fn end_read(&self, taken: u64, newlines: u64) {
        let mut reader = lock(&self.reader);
        match reader.allowance {
            Allowance::Bytes(bytes) => reader.allowance = Allowance::Bytes(bytes - taken),
            Allowance::Lines(lines) => reader.allowance = Allowance::Lines(lines - newlines),
            Allowance::Unlimited => {}
        }
        reader.busy = false;
        drop(reader);
        self.changed.notify_all();
    }

    /// Let the reader take `allowance` more of stdin (bytes, lines or all of
    /// it) and wait for it. Fails when stdin ends first or the reader fails.
    fn read_until(&self, allowance: Allowance) -> Result<(), String> {
        if allowance != Allowance::Unlimited && !self.on_demand {
            return Err("a read of a given size needs \"stdin\": \"on_demand\"".to_owned());
        }
        let mut reader = lock(&self.reader);
        reader.allowance = allowance;
        self.changed.notify_all();
        loop {
            if let Some(message) = &reader.failure {
                return Err(message.clone());
            }
            let satisfied = match allowance {
                Allowance::Bytes(_) => reader.allowance == Allowance::Bytes(0),
                Allowance::Lines(_) => reader.allowance == Allowance::Lines(0),
                Allowance::Unlimited => reader.eof,
            };
            if satisfied {
                return Ok(());
            }
            if reader.unsupported {
                return Err(UNSUPPORTED_STDIN.to_owned());
            }
            if reader.done {
                return Err(match allowance {
                    Allowance::Bytes(bytes) => {
                        format!("stdin ended before {bytes} bytes were read")
                    }
                    Allowance::Lines(lines) => {
                        format!("stdin ended before {lines} lines were read")
                    }
                    Allowance::Unlimited => {
                        "the stdin reader stopped before the end of stdin".to_owned()
                    }
                });
            }
            reader = self.changed.wait(reader).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Stop the reader once the read it may be in the middle of is logged.
    /// Waits at most one poll interval plus that read, never on an open pipe.
    fn shutdown(&self) -> Result<(), String> {
        let mut reader = lock(&self.reader);
        reader.closing = true;
        self.changed.notify_all();
        while reader.started && !reader.done {
            reader = self.changed.wait(reader).unwrap_or_else(|e| e.into_inner());
        }
        reader.failure.clone().map_or(Ok(()), Err)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn run_steps(shared: &Arc<Shared>, base: &Path, steps: &[Value]) -> Result<i32, String> {
    let mut output_flushed = false;
    let mut failure_recorded = false;
    for step in steps {
        let step = step.as_object().ok_or("each step must be an object")?;
        let key = STDIN_STEPS
            .iter()
            .chain(&STDOUT_STEPS)
            .find(|key| step.contains_key(**key));
        if let Some(key) = key {
            shared.start_reader()?;
            if STDOUT_STEPS.contains(key) {
                shared.record("write", json!({ "step": key }))?;
            }
        }
        let flushed_before = stdout_flushed();
        let outcome = match common_step(base, step) {
            Some(outcome) => outcome,
            None => core_step(shared, base, step),
        };
        let outcome = outcome?;
        let flushed = stdout_flushed() - flushed_before;
        if flushed > 0 && !output_flushed {
            // Some output really reached the pipe. A raw step can end mid-frame,
            // so this claims no complete frame; see the module docs.
            output_flushed = true;
            shared.record(
                "first_output",
                json!({ "step": key, "bytes": flushed, "pending": stdio::stdin_pending() }),
            )?;
        }
        if let (Some(key), Some(kind), false) = (key, stdout_failure(), failure_recorded) {
            failure_recorded = true;
            shared.record(
                "write_failed",
                json!({ "step": key, "error_kind": format!("{kind:?}") }),
            )?;
        }
        if let Some(code) = outcome {
            return Ok(code);
        }
    }
    Ok(0)
}

/// Steps only the core has: raw bytes, floods, controlled reads, closing pipes.
fn core_step(shared: &Shared, base: &Path, step: &Map<String, Value>) -> StepResult {
    if let Some(hex) = step.get("stdout_hex").and_then(Value::as_str) {
        write_bytes(&mut stdout(), &decode_hex(hex)?, None);
    } else if let Some(flood) = step.get("flood").and_then(Value::as_object) {
        flood_stdout(shared, flood)?;
    } else if let Some(read) = step.get("read_stdin").and_then(Value::as_object) {
        let bytes = count(read, "bytes")?;
        let lines = count(read, "lines")?;
        let allowance = match (bytes, lines) {
            (Some(_), Some(_)) => {
                return Err("read_stdin takes bytes or lines, not both".to_owned());
            }
            (Some(bytes), None) => Allowance::Bytes(bytes),
            (None, Some(0)) => return Err("read_stdin lines must be at least 1".to_owned()),
            (None, Some(lines)) => Allowance::Lines(lines),
            (None, None) => Allowance::Unlimited,
        };
        shared.read_until(allowance)?;
        if let Some(bytes) = bytes {
            // What is still in the pipe shows that nothing beyond the prefix
            // was taken.
            let pending = stdio::stdin_pending();
            shared.record("prefix_read", json!({ "bytes": bytes, "pending": pending }))?;
        }
    } else if step.get("check_frame") == Some(&Value::Bool(true)) {
        check_frame(shared)?;
    } else if let Some((name, stream)) = [("stdin", Stream::Stdin), ("stdout", Stream::Stdout)]
        .into_iter()
        .find(|(name, _)| step.contains_key(&format!("close_{name}")))
    {
        if matches!(stream, Stream::Stdin) {
            shared.shutdown()?;
        }
        stdio::close(&[stream]).map_err(|error| format!("close_{name}: {error}"))?;
        shared.record(&format!("closed_{name}"), Value::Null)?;
    } else if let Some(spawn) = step.get("spawn").and_then(Value::as_object) {
        spawn_holder(shared, base, spawn)?;
    } else {
        return Err(format!("unknown step {}", Value::Object(step.clone())));
    }
    Ok(None)
}

/// Validate the first complete line read so far against the message schema
/// and record the verdict. Invalid JSON or UTF-8 is a verdict, not a failure;
/// a missing line fails the step.
/// Print the schema errors of each SDK case in the JSON array on stdin.
fn check_sdk_cases() -> Result<(), String> {
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .map_err(|error| format!("stdin: {error}"))?;
    let cases: Vec<Value> =
        serde_json::from_str(&text).map_err(|error| format!("not a JSON array: {error}"))?;
    let validator = schemas::validator(&schemas::registry()?, "sdk-case.schema.json")?;
    let report: Vec<Vec<String>> = cases
        .iter()
        .map(|case| {
            validator
                .iter_errors(case)
                .map(|error| format!("{error} at {}", error.instance_path()))
                .collect()
        })
        .collect();
    println!("{}", json!(report));
    Ok(())
}

fn check_frame(shared: &Shared) -> Result<(), String> {
    let first_line = lock(&shared.first_line);
    let line = first_line
        .as_deref()
        .filter(|line| line.ends_with(b"\n"))
        .ok_or("check_frame needs a complete line read first")?;
    let errors: Vec<String> = match serde_json::from_slice::<Value>(&line[..line.len() - 1]) {
        Ok(frame) => schemas::validator(&schemas::registry()?, "message.schema.json")?
            .iter_errors(&frame)
            .map(|error| format!("{error} at {}", error.instance_path()))
            .collect(),
        Err(error) => vec![format!("not a UTF-8 JSON value: {error}")],
    };
    shared.record(
        "frame_checked",
        json!({ "valid": errors.is_empty(), "errors": errors }),
    )
}

/// Append to `line` up to and including its first line feed, within the cap.
fn keep_first_line(line: &mut Vec<u8>, read: &[u8]) {
    if line.ends_with(b"\n") {
        return;
    }
    let end = read
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(read.len(), |index| index + 1);
    let room = MAX_FRAME_BYTES.saturating_sub(line.len());
    line.extend_from_slice(&read[..end.min(room)]);
}

fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) || text.len() / 2 > MAX_GENERATED_BYTES {
        return Err("stdout_hex needs an even number of digits within the size limit".to_owned());
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|digits| u8::from_str_radix(digits, 16).ok())
                .ok_or_else(|| "stdout_hex holds a character that is not a hex digit".to_owned())
        })
        .collect()
}

/// Write whole copies of one frame until at least `bytes` bytes are out, then
/// record how far it got. A reader that does not drain stdout blocks it here.
fn flood_stdout(shared: &Shared, flood: &Map<String, Value>) -> Result<(), String> {
    let bytes = count(flood, "bytes")?.ok_or("flood needs bytes")?;
    if bytes == 0 || bytes > MAX_FLOOD_BYTES {
        return Err(format!(
            "flood bytes must be 1 to {MAX_FLOOD_BYTES}, got {bytes}"
        ));
    }
    let mut line = flood.get("frame").unwrap_or(&Value::Null).to_string();
    line.push('\n');
    let block = line.repeat((FLOOD_BLOCK_BYTES / line.len()).max(1));
    let mut output = stdout();
    let mut written = 0u64;
    while written < bytes {
        if !write_bytes(&mut output, block.as_bytes(), None) {
            return shared.record("flood_stopped", json!({ "bytes": written }));
        }
        written += block.len() as u64;
    }
    shared.record("flood_done", json!({ "bytes": written }))
}

/// Start a copy of this binary that inherits stdout and stderr and keeps them
/// open, as a provider process left behind by the core would. Its `ready`
/// file shows it holds them; its `release` file lets it go; its optional
/// `done` file shows it closed them again.
fn spawn_holder(shared: &Shared, base: &Path, spawn: &Map<String, Value>) -> Result<(), String> {
    let hold_ms = count(spawn, "hold_ms")?.ok_or("spawn needs hold_ms")?;
    if hold_ms > MAX_HOLD_MS {
        return Err(format!(
            "hold_ms must be at most {MAX_HOLD_MS}, got {hold_ms}"
        ));
    }
    let executable =
        std::env::current_exe().map_err(|error| format!("locate fake-core: {error}"))?;
    let mut command = Command::new(executable);
    command.arg(HOLDER_FLAG).arg(hold_ms.to_string());
    let named = |key| spawn.get(key).and_then(Value::as_str);
    match (named("ready"), named("release")) {
        (Some(ready), Some(release)) => {
            command.arg(scenario::resolve(base, ready)?);
            command.arg(scenario::resolve(base, release)?);
        }
        (None, None) => {}
        _ => return Err("spawn needs both ready and release, or neither".to_owned()),
    }
    if spawn.get("acknowledge") == Some(&Value::Bool(true)) {
        if named("release").is_none() {
            return Err("acknowledge needs a release file".to_owned());
        }
        command.arg(ACKNOWLEDGE);
    }
    if let Some(done) = named("done") {
        if named("release").is_none() {
            return Err("done needs a release file".to_owned());
        }
        command.arg(DONE_FLAG).arg(scenario::resolve(base, done)?);
    }
    let child = command
        .stdin(Stdio::null())
        .spawn()
        .map_err(|error| format!("spawn holder: {error}"))?;
    shared.record("spawned", json!({ "child_pid": child.id() }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stdin the reader must not touch is classified on the original
    /// handle; the duplicate, which a socket's provider may refuse, is
    /// never made.
    #[test]
    fn unsupported_stdin_is_never_duplicated() {
        let directory = std::env::temp_dir().join(format!("fake-core-dup-{}", process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut shared = Shared::new(
            Observer::new(directory.join("observations.jsonl"), "core"),
            false,
            false,
        );
        shared.stdin = StdinAccess {
            wait: |_| Ok(Readiness::Unsupported),
            open: || panic!("stdin was duplicated before it was classified"),
        };
        assert_eq!(shared.read_loop(), Ok(()));
        assert!(lock(&shared.reader).unsupported);
        let observed = std::fs::read_to_string(directory.join("observations.jsonl")).unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(observed.contains("stdin_unsupported"), "{observed}");
    }
}
