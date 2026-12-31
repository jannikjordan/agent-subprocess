//! The scripted interactive session: one engine for the Claude stream-json
//! mode and the Codex App Server mode. Both speak one JSON object per line on
//! stdin and stdout; the providers differ only in the frames, which come from
//! the scenario and the recorded shapes in `templates.json`.
//!
//! A reader thread records every received line and passes it on. The script
//! consumes frames in wire order: `expect` takes the next frame and fails on
//! anything else, except frames its `defer` patterns name, which stay queued
//! for later steps (the way Claude queues a user frame sent during a turn).
//! `send` writes a frame, and the shared steps sleep, write raw output or exit.
//! After the script the session waits, within `eof_timeout_ms`, for stdin to
//! close, like the real CLIs at EOF. Input the script never consumed fails the
//! run unless the scenario allows it, also before a scripted `exit`. A
//! `get_context_usage` request that no step expects stays unanswered: it asks
//! for a reading only, and a CLI may give none. Only a
//! script that ran to its end writes the `completed` record, so a runner can
//! tell a finished conversation from a fake that was killed or failed; each
//! step writes a `step` record first, which shows where a fake stopped.
//!
//! Values in `send` and `expect` may hold `{"$var": name}` (a scenario or
//! captured value), `{"$concat": [...]}` (joined strings) and
//! `{"$template": name, ...}` (a recorded shape; the other keys are a JSON
//! merge patch, RFC 7396, so `null` removes a key).

use crate::scenario::Observer;
use crate::stdio::{self, Stream};
use crate::steps::{StepResult, common_step, count, status, stdout, wait_for_file, write_bytes};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_WAIT_MS: u64 = 10_000;
/// Room for a prompt or attachments of the largest accepted size.
const MAX_LINE_BYTES: u64 = 4 * 1024 * 1024;
/// Input received but not yet consumed by the script, across all frames.
const MAX_BUFFERED_BYTES: u64 = 16 * 1024 * 1024;
const MAX_REPEAT: u64 = 100_000;
const TEMPLATES: &str = include_str!("templates.json");

/// Synthetic identities every template can use; the scenario's `vars` and
/// captures override them.
fn default_vars() -> Map<String, Value> {
    let cwd = std::env::current_dir()
        .map_or_else(|_| String::new(), |dir| dir.to_string_lossy().into_owned());
    let codex_home = std::env::var("CODEX_HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .unwrap_or_else(|| "/synthetic/codex-home".to_owned());
    let defaults = json!({
        "cwd": cwd,
        "codex_home": codex_home,
        "session_id": "00000000-0000-4000-8000-00000000c1a0",
        "thread_id": "00000000-0000-7000-8000-00000000c0de",
        "turn_id": "00000000-0000-7000-8000-0000000000a1",
        "item_id": "item-1",
        "tool_use_id": "toolu_fake_1",
        "approval_id": "fake-approval-1",
        "server_request_id": 0,
        "permission_mode": "default",
        "title": "Synthetic title",
        "text": "Synthetic reply.",
    });
    match defaults {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// What the reader thread passes on. A frame carries its size in bytes.
enum Inbound {
    Frame(Value, u64),
    Invalid(String),
    Eof,
}

struct Session<'a> {
    base: &'a Path,
    observer: &'a Observer,
    vars: Map<String, Value>,
    /// Frames received or deferred but not consumed yet, in wire order.
    queued: VecDeque<(Value, u64)>,
    /// Whether the last `command` step's input ran as that command.
    command_taken: bool,
    inbox: Receiver<Inbound>,
    closed: bool,
    allow_unexpected: bool,
    stop_reading: Arc<AtomicBool>,
    buffered: Arc<AtomicU64>,
    finished: Arc<Mutex<bool>>,
}

/// Run the `session` section and return the exit code.
pub fn run(base: &Path, observer: &Observer, spec: &Map<String, Value>) -> Result<i32, String> {
    let script = spec
        .get("script")
        .and_then(Value::as_array)
        .ok_or("session.script must be a list of steps")?;
    let stop_reading = Arc::new(AtomicBool::new(false));
    let buffered = Arc::new(AtomicU64::new(0));
    let finished = Arc::new(Mutex::new(false));
    let barrier = match spec.get("reader_barrier") {
        None => None,
        Some(barrier) => Some((
            count(
                barrier
                    .as_object()
                    .ok_or("reader_barrier must be an object")?,
                "frame",
            )?
            .ok_or("reader_barrier needs a frame number")?,
            barrier["file"]
                .as_str()
                .ok_or("reader_barrier needs a file")?
                .to_owned(),
        )),
    };
    let mut vars = default_vars();
    if let Some(Value::Object(extra)) = spec.get("vars") {
        vars.extend(extra.clone());
    }
    let inbox = start_reader(Reader {
        observer: observer.clone(),
        stop: stop_reading.clone(),
        buffered: buffered.clone(),
        finished: finished.clone(),
        base: base.to_path_buf(),
        barrier,
    });
    let mut session = Session {
        base,
        observer,
        vars,
        queued: VecDeque::new(),
        command_taken: true,
        inbox,
        closed: false,
        allow_unexpected: spec.get("allow_unexpected") == Some(&Value::Bool(true)),
        stop_reading,
        buffered,
        finished,
    };
    for (index, step) in script.iter().enumerate() {
        observer.record(json!({ "step": index }))?;
        let step = step.as_object().ok_or("each step must be an object")?;
        if let Some(code) = session.step(step)? {
            return session.complete(code);
        }
    }
    let limit = count(spec, "eof_timeout_ms")?.unwrap_or(DEFAULT_WAIT_MS);
    session.wait_for_eof(Duration::from_millis(limit))?;
    session.complete(status(spec, "exit_code")?.unwrap_or(0))
}

/// Read stdin lines on their own thread, so input that arrives while the
/// script sleeps or writes is recorded at once, never lost. Recording and
/// passing on a line happen under `finished`, which `complete` holds while it
/// checks the input, so a frame is either seen by that check or never
/// recorded after the script ended. A `barrier` holds one frame between the
/// two until a file exists, so a test can widen exactly that window.
fn start_reader(reader: Reader) -> Receiver<Inbound> {
    let (sender, inbox) = mpsc::channel();
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut received = 0;
        loop {
            let (inbound, record) = read_line(&mut input);
            let finished = lock(&reader.finished);
            if *finished {
                return;
            }
            let inbound = match reader.observer.record(record) {
                Err(error) => Inbound::Invalid(error),
                Ok(()) => match inbound {
                    Inbound::Frame(_, size)
                        if reader.buffered.fetch_add(size, Ordering::SeqCst) + size
                            > MAX_BUFFERED_BYTES =>
                    {
                        Inbound::Invalid(format!(
                            "unconsumed input exceeds {MAX_BUFFERED_BYTES} bytes"
                        ))
                    }
                    inbound => inbound,
                },
            };
            received += u64::from(matches!(inbound, Inbound::Frame(..)));
            let inbound = match &reader.barrier {
                Some((frame, file))
                    if *frame == received && matches!(inbound, Inbound::Frame(..)) =>
                {
                    match wait_for_file(&reader.base, file, Duration::from_millis(DEFAULT_WAIT_MS))
                    {
                        Ok(_) => inbound,
                        Err(error) => Inbound::Invalid(error),
                    }
                }
                _ => inbound,
            };
            let last = !matches!(inbound, Inbound::Frame(..));
            if sender.send(inbound).is_err() || last {
                return;
            }
            drop(finished);
            // The flag is checked between lines, so a reader already blocked
            // in a read takes at most one more line.
            if reader.stop.load(Ordering::SeqCst) {
                loop {
                    thread::park();
                }
            }
        }
    });
    inbox
}

/// What the reader thread shares with the script.
struct Reader {
    observer: Observer,
    stop: Arc<AtomicBool>,
    buffered: Arc<AtomicU64>,
    finished: Arc<Mutex<bool>>,
    base: PathBuf,
    /// The received frame number (from 1) to hold, and the file that releases it.
    barrier: Option<(u64, String)>,
}

fn lock(finished: &Mutex<bool>) -> MutexGuard<'_, bool> {
    finished.lock().unwrap_or_else(|error| error.into_inner())
}

/// Read one line and the observation that records it.
fn read_line(input: &mut impl BufRead) -> (Inbound, Value) {
    let mut line = String::new();
    let read = input.by_ref().take(MAX_LINE_BYTES + 1).read_line(&mut line);
    let inbound = match read {
        Ok(0) => Inbound::Eof,
        Ok(size) if size as u64 > MAX_LINE_BYTES => {
            Inbound::Invalid(format!("a stdin line exceeds {MAX_LINE_BYTES} bytes"))
        }
        Ok(size) => match serde_json::from_str(&line) {
            Ok(frame) => Inbound::Frame(frame, size as u64),
            Err(error) => Inbound::Invalid(format!("stdin line is not JSON: {error}")),
        },
        Err(error) => Inbound::Invalid(format!("reading stdin failed: {error}")),
    };
    let record = match &inbound {
        Inbound::Frame(frame, _) => json!({ "received": frame }),
        Inbound::Invalid(_) => json!({ "received_invalid": line }),
        Inbound::Eof => json!({ "stdin_eof": true }),
    };
    (inbound, record)
}

/// A request that a script may leave out, as if the CLI never answered it.
fn optional(frame: &Value) -> bool {
    frame["type"] == "control_request" && frame["request"]["subtype"] == "get_context_usage"
}

impl Session<'_> {
    /// Perform one script step. `Some(code)` ends the process.
    fn step(&mut self, step: &Map<String, Value>) -> StepResult {
        // A step of only one of the two ways a command's input can go.
        if step.get("as_command").and_then(Value::as_bool).is_some_and(|taken| taken != self.command_taken) {
            return Ok(None);
        }
        if let Some(frame) = step.get("send") {
            let frame = resolve(frame, &self.vars)?;
            self.send(step, &frame.to_string())?;
        } else if let Some(raw) = step.get("send_raw").and_then(Value::as_str) {
            self.send(step, raw)?;
        } else if let Some(pattern) = step.get("expect") {
            let pattern = resolve(pattern, &self.vars)?;
            let exact = match step.get("exact") {
                None => false,
                Some(Value::Bool(exact)) => *exact,
                Some(other) => return Err(format!("exact must be a boolean, got {other}")),
            };
            let defer = match step.get("defer") {
                None => Vec::new(),
                Some(Value::Array(patterns)) => patterns
                    .iter()
                    .map(|pattern| resolve(pattern, &self.vars))
                    .collect::<Result<_, _>>()?,
                Some(other) => return Err(format!("defer must be a list, got {other}")),
            };
            let frame = self.expect(&pattern, exact, &defer, timeout(step)?)?;
            self.capture(step, &frame)?;
            if let Some(command) = step.get("command") {
                self.take_command(command, &frame);
            }
        } else if step.contains_key("expect_eof") {
            self.wait_for_eof(timeout(step)?)?;
        } else if step.contains_key("close_stdout") {
            stdio::close(&[Stream::Stdout]).map_err(|error| format!("close_stdout: {error}"))?;
        } else if let Some(spawn) = step.get("spawn") {
            // A helper that keeps the output pipes open after the session exits.
            let steps = spawn
                .get("steps")
                .cloned()
                .unwrap_or(Value::Array(Vec::new()));
            crate::steps::spawn_grandchild(self.base, &steps)?;
        } else if step.contains_key("stop_reading") {
            self.stop_reading.store(true, Ordering::SeqCst);
            self.observer.record(json!({ "stopped_reading": true }))?;
        } else if let Some(outcome) = common_step(self.base, step) {
            return outcome;
        } else {
            return Err(format!(
                "unknown session step {}",
                Value::Object(step.clone())
            ));
        }
        Ok(None)
    }

    /// Claude Code runs a command only where the message's content is its plain
    /// text; the same words as a content block go to the model, one turn.
    fn take_command(&mut self, command: &Value, frame: &Value) {
        self.command_taken = frame.pointer("/message/content") == Some(command);
        let turns = u64::from(!self.command_taken);
        self.vars.insert("turns".to_owned(), turns.into());
    }

    fn send(&mut self, step: &Map<String, Value>, frame: &str) -> Result<(), String> {
        let line = format!("{frame}\n");
        let repeat = count(step, "repeat")?.unwrap_or(1);
        if repeat > MAX_REPEAT {
            return Err(format!("repeat {repeat} exceeds {MAX_REPEAT} frames"));
        }
        let mut output = stdout();
        for _ in 0..repeat {
            if !write_bytes(&mut output, line.as_bytes(), None) {
                return Err("stdout closed while sending a frame".to_owned());
            }
        }
        Ok(())
    }

    /// Take the next frame in wire order, which must fit `pattern`. Frames
    /// that match a `defer` pattern stay queued, ahead of later input.
    fn expect(
        &mut self,
        pattern: &Value,
        exact: bool,
        defer: &[Value],
        limit: Duration,
    ) -> Result<Value, String> {
        let deadline = Instant::now() + limit;
        let mut deferred = Vec::new();
        let found = loop {
            let (frame, size) = self.next(deadline, pattern)?;
            if if exact {
                *pattern == frame
            } else {
                matches(pattern, &frame)
            } {
                self.buffered.fetch_sub(size, Ordering::SeqCst);
                break frame;
            }
            if optional(&frame) {
                self.buffered.fetch_sub(size, Ordering::SeqCst);
                continue;
            }
            if defer.iter().any(|kept| matches(kept, &frame)) {
                deferred.push((frame, size));
                continue;
            }
            return Err(format!("expected a frame like {pattern}, received {frame}"));
        };
        for entry in deferred.into_iter().rev() {
            self.queued.push_front(entry);
        }
        Ok(found)
    }

    /// The next queued or arriving frame, an error at the deadline or EOF.
    fn next(&mut self, deadline: Instant, pattern: &Value) -> Result<(Value, u64), String> {
        if Instant::now() >= deadline {
            return Err(format!("no frame like {pattern} arrived in time"));
        }
        if let Some(entry) = self.queued.pop_front() {
            return Ok(entry);
        }
        match self.receive(deadline)? {
            Some(entry) => Ok(entry),
            None if self.closed => Err(format!("stdin closed before a frame like {pattern}")),
            None => Err(format!("no frame like {pattern} arrived in time")),
        }
    }

    /// Wait for stdin to close. Input before it is unexpected unless allowed.
    fn wait_for_eof(&mut self, limit: Duration) -> Result<(), String> {
        let deadline = Instant::now() + limit;
        while !self.closed {
            if Instant::now() >= deadline {
                return Err("stdin did not close in time".to_owned());
            }
            if let Some(entry) = self.receive(deadline)? {
                self.unexpected(entry)?;
            }
        }
        Ok(())
    }

    /// Finish after checking the input that already arrived, then record
    /// that the script ran to its end.
    fn complete(&mut self, code: i32) -> Result<i32, String> {
        self.observer.record(json!({ "completing": code }))?;
        // Held to the end: the reader cannot record a frame this check misses.
        let finished = self.finished.clone();
        let mut finished = lock(&finished);
        *finished = true;
        loop {
            match self.inbox.try_recv() {
                Ok(Inbound::Frame(frame, size)) => self.unexpected((frame, size))?,
                Ok(Inbound::Invalid(message)) => return Err(message),
                Ok(Inbound::Eof) | Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => break,
            }
        }
        if !self.allow_unexpected && !self.queued.is_empty() {
            let frames: Vec<Value> = self.queued.drain(..).map(|(frame, _)| frame).collect();
            return Err(format!(
                "frames the script never consumed: {}",
                Value::Array(frames)
            ));
        }
        self.observer
            .record(json!({ "completed": true, "exit_code": code }))?;
        Ok(code)
    }

    /// Queue a frame the script did not ask for, or fail when none is allowed.
    fn unexpected(&mut self, (frame, size): (Value, u64)) -> Result<(), String> {
        if optional(&frame) {
            return Ok(());
        }
        if !self.allow_unexpected {
            return Err(format!("unexpected frame {frame}"));
        }
        self.queued.push_back((frame, size));
        Ok(())
    }

    /// The next frame, `None` at the deadline or at EOF (which sets `closed`).
    fn receive(&mut self, deadline: Instant) -> Result<Option<(Value, u64)>, String> {
        let wait = deadline.saturating_duration_since(Instant::now());
        match self.inbox.recv_timeout(wait) {
            Ok(Inbound::Frame(frame, size)) => Ok(Some((frame, size))),
            Ok(Inbound::Invalid(message)) => Err(message),
            Ok(Inbound::Eof) | Err(RecvTimeoutError::Disconnected) => {
                self.closed = true;
                Ok(None)
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
        }
    }

    /// Store the values `capture` names, by JSON pointer into the frame.
    fn capture(&mut self, step: &Map<String, Value>, frame: &Value) -> Result<(), String> {
        let Some(captures) = step.get("capture").and_then(Value::as_object) else {
            return Ok(());
        };
        for (name, pointer) in captures {
            let pointer = pointer.as_str().ok_or("capture pointers must be strings")?;
            let value = frame
                .pointer(pointer)
                .ok_or_else(|| format!("frame {frame} has no {pointer}"))?;
            self.vars.insert(name.clone(), value.clone());
        }
        self.observer
            .record(json!({ "captured": step.get("capture") }))
    }
}

fn timeout(step: &Map<String, Value>) -> Result<Duration, String> {
    Ok(Duration::from_millis(
        count(step, "timeout_ms")?.unwrap_or(DEFAULT_WAIT_MS),
    ))
}

/// True when every key of a pattern object is in the frame with a matching
/// value, arrays have the same length and match element by element, and
/// other values are equal.
fn matches(pattern: &Value, frame: &Value) -> bool {
    match (pattern, frame) {
        (Value::Object(pattern), Value::Object(frame)) => pattern
            .iter()
            .all(|(key, value)| frame.get(key).is_some_and(|actual| matches(value, actual))),
        (Value::Array(pattern), Value::Array(frame)) => {
            pattern.len() == frame.len()
                && pattern
                    .iter()
                    .zip(frame)
                    .all(|(item, actual)| matches(item, actual))
        }
        _ => pattern == frame,
    }
}

/// Expand `$var`, `$concat` and `$template` objects.
pub fn resolve(value: &Value, vars: &Map<String, Value>) -> Result<Value, String> {
    match value {
        Value::Object(map) if map.contains_key("$var") => {
            let name = map["$var"].as_str().ok_or("$var takes a name")?;
            vars.get(name)
                .cloned()
                .ok_or_else(|| format!("no value for $var {name:?}"))
        }
        Value::Object(map) if map.contains_key("$concat") => {
            let parts = map["$concat"].as_array().ok_or("$concat takes a list")?;
            let mut text = String::new();
            for part in parts {
                match resolve(part, vars)? {
                    Value::String(part) => text.push_str(&part),
                    other => return Err(format!("$concat part {other} is not a string")),
                }
            }
            Ok(Value::String(text))
        }
        Value::Object(map) if map.contains_key("$template") => {
            let name = map["$template"].as_str().ok_or("$template takes a name")?;
            let mut frame = template(name)?;
            let patch: Map<String, Value> = map
                .iter()
                .filter(|(key, _)| *key != "$template")
                .map(|(key, item)| (key.clone(), item.clone()))
                .collect();
            merge_patch(&mut frame, Value::Object(patch));
            resolve(&frame, vars)
        }
        Value::Object(map) => map
            .iter()
            .map(|(key, item)| Ok((key.clone(), resolve(item, vars)?)))
            .collect::<Result<_, String>>()
            .map(Value::Object),
        Value::Array(items) => items
            .iter()
            .map(|item| resolve(item, vars))
            .collect::<Result<_, _>>()
            .map(Value::Array),
        other => Ok(other.clone()),
    }
}

/// A recorded frame shape by name.
fn template(name: &str) -> Result<Value, String> {
    static PARSED: OnceLock<Result<Map<String, Value>, String>> = OnceLock::new();
    let templates = PARSED
        .get_or_init(|| {
            serde_json::from_str(TEMPLATES).map_err(|error| format!("templates.json: {error}"))
        })
        .as_ref()?;
    templates
        .get(name)
        .cloned()
        .ok_or_else(|| format!("no template {name:?}"))
}

/// Apply a JSON merge patch (RFC 7396). Placeholder objects count as whole
/// values, so a patch can swap one `$var` for another or for a literal.
fn merge_patch(target: &mut Value, patch: Value) {
    match patch {
        Value::Object(patch) if !is_placeholder(&patch) => {
            if !matches!(target, Value::Object(map) if !is_placeholder(map)) {
                *target = Value::Object(Map::new());
            }
            if let Value::Object(target) = target {
                for (key, value) in patch {
                    if value.is_null() {
                        target.remove(&key);
                    } else {
                        merge_patch(target.entry(key).or_insert(Value::Null), value);
                    }
                }
            }
        }
        other => *target = other,
    }
}

fn is_placeholder(map: &Map<String, Value>) -> bool {
    ["$var", "$concat", "$template"]
        .iter()
        .any(|key| map.contains_key(*key))
}

/// The reference Codex 0.181 sends for a file, `env://<environment>/<path>`.
/// It escapes what a URL would rewrite, and every byte outside ASCII.
pub fn codex_path_uri(environment: &str, path: &std::path::Path) -> String {
    let path = path.to_str().expect("test paths are UTF-8");
    let path = if cfg!(windows) {
        format!("/{}", path.replace('\\', "/"))
    } else {
        path.to_owned()
    };
    let mut uri = format!("env://{environment}");
    for byte in path.bytes() {
        match byte {
            0..=b' ' | b'%' | b'?' | b'#' | b'\\' | 0x7f.. => uri += &format!("%{byte:02X}"),
            _ => uri.push(char::from(byte)),
        }
    }
    uri
}
