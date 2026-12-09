//! The scripted interactive session: one engine for the Claude stream-json
//! mode and the Codex App Server mode. Both speak one JSON object per line on
//! stdin and stdout; the providers differ only in the frames, which come from
//! the scenario and the recorded shapes in `templates.json`.
//!
//! A reader thread records every received line and queues it. The script runs
//! in order: `expect` takes the first queued frame that matches its pattern
//! (later frames stay queued, the way the CLIs queue input that arrives during
//! a turn), `send` writes a frame, and the shared steps sleep, write raw output
//! or exit. After the script the session waits for stdin to close and exits,
//! like the real CLIs at EOF. Frames the script never took fail the run unless
//! the scenario allows them.
//!
//! Values in `send` and `expect` may hold `{"$var": name}` (a scenario or
//! captured value), `{"$concat": [...]}` (joined strings) and
//! `{"$template": name, ...}` (a recorded shape; the other keys are a JSON
//! merge patch, RFC 7396, so `null` removes a key).

use crate::scenario::Observer;
use crate::steps::{StepResult, common_step, count, status, stdout, write_json};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{self, BufRead, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_EXPECT_MS: u64 = 10_000;
const MAX_LINE_BYTES: u64 = 1024 * 1024;
const MAX_REPEAT: u64 = 100_000;
const TEMPLATES: &str = include_str!("templates.json");

/// Synthetic identities every template can use; the scenario's `vars` and
/// captures override them.
fn default_vars() -> Map<String, Value> {
    let cwd = std::env::current_dir()
        .map_or_else(|_| String::new(), |dir| dir.to_string_lossy().into_owned());
    let defaults = json!({
        "cwd": cwd,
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

/// What the reader thread passes on.
enum Inbound {
    Frame(Value),
    Invalid(String),
    Eof,
}

struct Session<'a> {
    base: &'a Path,
    observer: &'a Observer,
    vars: Map<String, Value>,
    queued: VecDeque<Value>,
    inbox: Receiver<Inbound>,
    closed: bool,
    stop_reading: Arc<AtomicBool>,
}

/// Run the `session` section and return the exit code.
pub fn run(base: &Path, observer: &Observer, spec: &Map<String, Value>) -> Result<i32, String> {
    let stop_reading = Arc::new(AtomicBool::new(false));
    let mut vars = default_vars();
    if let Some(Value::Object(extra)) = spec.get("vars") {
        vars.extend(extra.clone());
    }
    let mut session = Session {
        base,
        observer,
        vars,
        queued: VecDeque::new(),
        inbox: start_reader(observer.clone(), stop_reading.clone()),
        closed: false,
        stop_reading,
    };
    let script = spec.get("script").and_then(Value::as_array);
    for step in script.into_iter().flatten() {
        let step = step.as_object().ok_or("each step must be an object")?;
        if let Some(code) = session.step(step)? {
            return Ok(code);
        }
    }
    session.wait_for_eof(None)?;
    if spec.get("allow_unexpected") != Some(&Value::Bool(true)) && !session.queued.is_empty() {
        let frames: Vec<Value> = session.queued.into();
        return Err(format!(
            "frames the script never expected: {}",
            Value::Array(frames)
        ));
    }
    Ok(status(spec, "exit_code")?.unwrap_or(0))
}

/// Read stdin lines on their own thread, so input that arrives while the
/// script sleeps or writes is recorded and queued, never lost.
fn start_reader(observer: Observer, stop: Arc<AtomicBool>) -> Receiver<Inbound> {
    let (sender, inbox) = mpsc::channel();
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            let inbound = read_line(&mut input, &observer);
            let done = matches!(inbound, Inbound::Eof);
            if sender.send(inbound).is_err() || done {
                return;
            }
            // The flag is checked between lines, so a reader already blocked
            // in a read takes at most one more line.
            if stop.load(Ordering::SeqCst) {
                let _ = observer.record(json!({ "stopped_reading": true }));
                loop {
                    thread::park();
                }
            }
        }
    });
    inbox
}

fn read_line(input: &mut impl BufRead, observer: &Observer) -> Inbound {
    let mut line = String::new();
    let read = input.by_ref().take(MAX_LINE_BYTES + 1).read_line(&mut line);
    let inbound = match read {
        Ok(0) => Inbound::Eof,
        Ok(size) if size as u64 > MAX_LINE_BYTES => {
            Inbound::Invalid(format!("a stdin line exceeds {MAX_LINE_BYTES} bytes"))
        }
        Ok(_) => match serde_json::from_str(&line) {
            Ok(frame) => Inbound::Frame(frame),
            Err(error) => Inbound::Invalid(format!("stdin line is not JSON: {error}")),
        },
        Err(error) => Inbound::Invalid(format!("reading stdin failed: {error}")),
    };
    // Recording failures surface when the script records next.
    let _ = observer.record(match &inbound {
        Inbound::Frame(frame) => json!({ "received": frame }),
        Inbound::Invalid(_) => json!({ "received_invalid": line }),
        Inbound::Eof => json!({ "stdin_eof": true }),
    });
    inbound
}

impl Session<'_> {
    /// Perform one script step. `Some(code)` ends the process.
    fn step(&mut self, step: &Map<String, Value>) -> StepResult {
        if let Some(frame) = step.get("send") {
            let frame = resolve(frame, &self.vars)?;
            let repeat = count(step, "repeat")?.unwrap_or(1);
            if repeat > MAX_REPEAT {
                return Err(format!("repeat {repeat} exceeds {MAX_REPEAT} frames"));
            }
            let mut output = stdout();
            for _ in 0..repeat {
                write_json(&mut output, &frame);
            }
        } else if let Some(pattern) = step.get("expect") {
            let pattern = resolve(pattern, &self.vars)?;
            let frame = self.expect(&pattern, timeout(step)?)?;
            self.capture(step, &frame)?;
        } else if step.contains_key("expect_eof") {
            self.wait_for_eof(Some(timeout(step)?))?;
        } else if step.contains_key("stop_reading") {
            self.stop_reading.store(true, Ordering::SeqCst);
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

    /// Take the first queued or arriving frame that matches `pattern`.
    fn expect(&mut self, pattern: &Value, limit: Duration) -> Result<Value, String> {
        if let Some(index) = self.queued.iter().position(|frame| matches(pattern, frame)) {
            return Ok(self.queued.remove(index).unwrap_or_default());
        }
        let deadline = Instant::now() + limit;
        loop {
            if self.closed {
                return Err(format!("stdin closed before a frame matching {pattern}"));
            }
            match self.receive(deadline)? {
                Some(frame) if matches(pattern, &frame) => return Ok(frame),
                Some(frame) => self.queued.push_back(frame),
                None => return Err(format!("no frame matching {pattern} arrived in time")),
            }
        }
    }

    /// Queue frames until stdin closes; `None` waits without a limit.
    fn wait_for_eof(&mut self, limit: Option<Duration>) -> Result<(), String> {
        let deadline = limit.map(|limit| Instant::now() + limit);
        while !self.closed {
            // A far deadline stands in for none; the core ends a stuck fake.
            let deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
            match self.receive(deadline)? {
                Some(frame) => self.queued.push_back(frame),
                None if limit.is_some() && !self.closed => {
                    return Err("stdin did not close in time".to_owned());
                }
                None => {}
            }
        }
        Ok(())
    }

    /// The next frame, `None` at the deadline or at EOF (which sets `closed`).
    fn receive(&mut self, deadline: Instant) -> Result<Option<Value>, String> {
        let wait = deadline.saturating_duration_since(Instant::now());
        match self.inbox.recv_timeout(wait) {
            Ok(Inbound::Frame(frame)) => Ok(Some(frame)),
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
        count(step, "timeout_ms")?.unwrap_or(DEFAULT_EXPECT_MS),
    ))
}

/// True when every key of a pattern object is in the frame with a matching
/// value; arrays and scalars must be equal.
fn matches(pattern: &Value, frame: &Value) -> bool {
    match (pattern, frame) {
        (Value::Object(pattern), Value::Object(frame)) => pattern
            .iter()
            .all(|(key, value)| frame.get(key).is_some_and(|actual| matches(value, actual))),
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
