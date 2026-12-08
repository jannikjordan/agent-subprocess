//! Scripted stand-in for `agent-subprocess-core`, for testing an SDK's side
//! of protocol 1 without a real core or provider.
//!
//! Usage: `fake-core <scenario.json>`, or a sidecar file named
//! `<executable>.scenario.json` for a launcher that can pass no arguments
//! (an SDK starts the core by path alone). The scenario format is
//! `protocol/schema/fake-core-scenario.schema.json`.
//!
//! The fake runs the scenario's steps in order, then exits with code 0. A
//! reader thread takes bytes from stdin and appends each chunk to the
//! observations file; every record has a sequence number shared with the
//! fake's own `write` records, which are written before the output they
//! announce. So a runner can prove that the SDK sent nothing before `hello`:
//! no `read` record precedes the first `write` record.

use fake_cli::scenario::{self, Observer};
use fake_cli::stdio::{self, Stream};
use fake_cli::steps::{ASSERTION_EXIT, MAX_GENERATED_BYTES, StepResult, common_step, write_bytes};
use serde_json::{Map, Value, json};
use std::io::{self, Read};
use std::process::{self, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

const USAGE: &str = "fake-core <scenario.json>";
/// Started by `spawn`: `--fake-core-holder <milliseconds>` keeps the output
/// pipes it inherited open for that long.
const HOLDER_FLAG: &str = "--fake-core-holder";
const READ_CHUNK: usize = 8192;
const FLOOD_BLOCK_BYTES: usize = 64 * 1024;
/// A budget that never runs out.
const UNLIMITED: u64 = u64::MAX;
/// Step keys that write to stdout; each is announced by a `write` record.
const STDOUT_STEPS: [&str; 4] = ["emit", "stdout", "stdout_hex", "flood"];

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if args.first().map(String::as_str) == Some(HOLDER_FLAG) {
        process::exit(hold(&args[1..]));
    }
    let opened = match scenario::open(&args, USAGE) {
        Ok(opened) => opened,
        Err(message) => {
            eprintln!("fake-core: {message}");
            process::exit(2);
        }
    };
    let continuous = opened.scenario.get("stdin").and_then(Value::as_str) != Some("on_demand");
    let shared = Arc::new(Shared::new(
        Observer::new(opened.observations, "core"),
        if continuous { UNLIMITED } else { 0 },
    ));
    let reader = Arc::clone(&shared);
    thread::spawn(move || reader.read_stdin());
    let steps = opened
        .scenario
        .get("steps")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let code = match run_steps(&shared, &opened.base, steps) {
        Ok(code) => code,
        Err(message) => {
            shared.record("assertion_failed", json!({ "message": message }));
            eprintln!("fake-core: assertion failed: {message}");
            ASSERTION_EXIT
        }
    };
    shared.record("exit", json!({ "code": code }));
    process::exit(code);
}

/// Keep the inherited output pipes open for `args[0]` milliseconds.
fn hold(args: &[String]) -> i32 {
    let Some(millis) = args.first().and_then(|value| value.parse().ok()) else {
        return 2;
    };
    thread::sleep(Duration::from_millis(millis));
    0
}

/// What stdin may supply, and what the observations file says about it.
struct Shared {
    observer: Observer,
    /// The next sequence number; its lock also orders the records.
    next: Mutex<u64>,
    reads: Mutex<Reads>,
    changed: Condvar,
}

struct Reads {
    /// Bytes the reader may still take, or `UNLIMITED`.
    budget: u64,
    eof: bool,
}

impl Shared {
    fn new(observer: Observer, budget: u64) -> Self {
        Self {
            observer,
            next: Mutex::new(0),
            reads: Mutex::new(Reads { budget, eof: false }),
            changed: Condvar::new(),
        }
    }

    fn record(&self, event: &str, detail: Value) {
        let mut next = lock(&self.next);
        let mut entry = match detail {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        entry.insert("seq".to_owned(), json!(*next));
        entry.insert("event".to_owned(), json!(event));
        *next += 1;
        self.observer.record(Value::Object(entry));
    }

    /// Read stdin in chunks, never more than the budget allows, and record
    /// every chunk before the budget shrinks. Runs on its own thread.
    fn read_stdin(&self) {
        let mut buffer = [0u8; READ_CHUNK];
        if let Ok(mut input) = stdio::unbuffered_stdin() {
            loop {
                let limit = self.wait_for_budget();
                match input.read(&mut buffer[..limit]) {
                    Ok(0) => break,
                    Ok(count) => {
                        let hex: String = buffer[..count]
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect();
                        self.record("read", json!({ "hex": hex }));
                        self.consumed(count as u64);
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        self.record("eof", Value::Null);
        lock(&self.reads).eof = true;
        self.changed.notify_all();
    }

    fn wait_for_budget(&self) -> usize {
        let mut reads = lock(&self.reads);
        while reads.budget == 0 {
            reads = self.changed.wait(reads).unwrap_or_else(|e| e.into_inner());
        }
        usize::try_from(reads.budget).map_or(READ_CHUNK, |budget| budget.min(READ_CHUNK))
    }

    fn consumed(&self, count: u64) {
        let mut reads = lock(&self.reads);
        if reads.budget != UNLIMITED {
            reads.budget -= count;
        }
        drop(reads);
        self.changed.notify_all();
    }

    /// Let the reader take `bytes` more bytes (all of stdin for `None`) and
    /// wait until they are read, or until stdin ends.
    fn read_until(&self, bytes: Option<u64>) {
        let mut reads = lock(&self.reads);
        reads.budget = match bytes {
            Some(bytes) if reads.budget != UNLIMITED => reads.budget.saturating_add(bytes),
            _ => UNLIMITED,
        };
        self.changed.notify_all();
        while !reads.eof && (bytes.is_none() || reads.budget != 0) {
            reads = self.changed.wait(reads).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn run_steps(shared: &Shared, base: &std::path::Path, steps: &[Value]) -> Result<i32, String> {
    for step in steps {
        let step = step.as_object().ok_or("each step must be an object")?;
        if let Some(key) = STDOUT_STEPS.iter().find(|key| step.contains_key(**key)) {
            shared.record("write", json!({ "step": key }));
        }
        let outcome = match common_step(base, step) {
            Some(outcome) => outcome,
            None => core_step(shared, step),
        };
        if let Some(code) = outcome? {
            return Ok(code);
        }
    }
    Ok(0)
}

/// Steps only the core has: raw bytes, floods, controlled reads, closing stdout.
fn core_step(shared: &Shared, step: &Map<String, Value>) -> StepResult {
    if let Some(hex) = step.get("stdout_hex").and_then(Value::as_str) {
        write_bytes(&mut io::stdout(), &decode_hex(hex)?, None);
    } else if let Some(flood) = step.get("flood") {
        flood_stdout(shared, flood)?;
    } else if let Some(read) = step.get("read_stdin") {
        shared.read_until(read.get("bytes").and_then(Value::as_u64));
    } else if step.contains_key("close_stdout") {
        stdio::close(&[Stream::Stdout]);
        shared.record("closed_stdout", Value::Null);
    } else if let Some(spawn) = step.get("spawn") {
        let millis = spawn.get("hold_ms").and_then(Value::as_u64).unwrap_or(0);
        spawn_holder(shared, millis)?;
    } else {
        return Err(format!("unknown step {}", Value::Object(step.clone())));
    }
    Ok(None)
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
fn flood_stdout(shared: &Shared, flood: &Value) -> Result<(), String> {
    let bytes = flood.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    let mut line = flood.get("frame").unwrap_or(&Value::Null).to_string();
    line.push('\n');
    let block = line.repeat((FLOOD_BLOCK_BYTES / line.len()).max(1));
    let mut output = io::stdout();
    let mut written = 0u64;
    while written < bytes {
        if !write_bytes(&mut output, block.as_bytes(), None) {
            shared.record("flood_stopped", json!({ "bytes": written }));
            return Ok(());
        }
        written += block.len() as u64;
    }
    shared.record("flood_done", json!({ "bytes": written }));
    Ok(())
}

/// Start a copy of this binary that inherits stdout and stderr and keeps them
/// open, as a provider process left behind by the core would.
fn spawn_holder(shared: &Shared, millis: u64) -> Result<(), String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("locate fake-core: {error}"))?;
    let child = Command::new(executable)
        .arg(HOLDER_FLAG)
        .arg(millis.to_string())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|error| format!("spawn holder: {error}"))?;
    shared.record("spawned", json!({ "child_pid": child.id() }));
    Ok(())
}
