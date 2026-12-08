//! Wire protocol v1: frame reading and validation, and the bounded writer.
//!
//! The stdin reader and the stdout writer run on their own threads, so
//! cancellation, deadlines and cleanup never wait on a stalled pipe.

use crate::failure::Failure;
use crate::providers::{EventKind, Provider};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::mpsc;

pub const PROTOCOL: u32 = 1;
/// Largest SDK frame, newline included.
pub const MAX_SDK_FRAME: usize = 8 * 1024 * 1024;
/// Largest core frame, newline included.
pub const MAX_CORE_FRAME: usize = 32 * 1024 * 1024;
/// Live frames the writer holds before it starts dropping.
pub const WRITER_QUEUE: usize = 256;

/// A validated `run` frame.
#[derive(Debug)]
pub struct RunFrame {
    pub run_id: String,
    pub provider: Provider,
    pub cwd: String,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permissions: String,
    pub deadline_seconds: f64,
    pub executable: Option<Vec<String>>,
}

/// A validated `list_providers` frame.
#[derive(Debug)]
pub struct InventoryFrame {
    pub include_usage: bool,
    pub deadline_seconds: f64,
    pub codex: Option<Vec<String>>,
    pub claude: Option<Vec<String>>,
}

/// What the stdin reader saw.
#[derive(Debug)]
pub enum Inbound {
    Run(RunFrame),
    Inventory(InventoryFrame),
    Cancel,
    /// A `run` frame that broke its schema but names a valid run and provider.
    InvalidRun {
        run_id: String,
        provider: Provider,
    },
    /// A `list_providers` frame that broke its schema.
    InvalidInventory,
    /// Anything else that is not a valid frame.
    Invalid,
    Eof,
}

fn is_run_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn optional_string(frame: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    match frame.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(()),
    }
}

fn deadline(frame: &Map<String, Value>) -> Result<f64, ()> {
    match frame.get("deadline_seconds").and_then(Value::as_f64) {
        Some(seconds) if seconds > 0.0 && seconds.is_finite() => Ok(seconds),
        _ => Err(()),
    }
}

fn executable(value: Option<&Value>) -> Result<Option<Vec<String>>, ()> {
    let Some(value) = value else { return Ok(None) };
    let items = value.as_array().ok_or(())?;
    let argv = items
        .iter()
        .map(|item| item.as_str().map(str::to_owned).ok_or(()))
        .collect::<Result<Vec<_>, ()>>()?;
    if argv.first().is_none_or(String::is_empty) {
        return Err(());
    }
    Ok(Some(argv))
}

fn parse_run(frame: &Map<String, Value>) -> Inbound {
    let run_id = frame
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|id| is_run_id(id));
    let provider = frame
        .get("provider")
        .and_then(Value::as_str)
        .and_then(Provider::parse);
    let (Some(run_id), Some(provider)) = (run_id, provider) else {
        return Inbound::Invalid;
    };
    let parsed = (|| {
        Ok::<_, ()>(RunFrame {
            run_id: run_id.to_owned(),
            provider,
            cwd: frame
                .get("cwd")
                .and_then(Value::as_str)
                .ok_or(())?
                .to_owned(),
            prompt: frame
                .get("prompt")
                .and_then(Value::as_str)
                .ok_or(())?
                .to_owned(),
            model: optional_string(frame, "model")?,
            effort: optional_string(frame, "effort")?,
            permissions: frame
                .get("permissions")
                .and_then(Value::as_str)
                .ok_or(())?
                .to_owned(),
            deadline_seconds: deadline(frame)?,
            executable: executable(frame.get("executable"))?,
        })
    })();
    match parsed {
        Ok(run) => Inbound::Run(run),
        Err(()) => Inbound::InvalidRun {
            run_id: run_id.to_owned(),
            provider,
        },
    }
}

fn parse_inventory(frame: &Map<String, Value>) -> Inbound {
    let parsed = (|| {
        let include_usage = frame
            .get("include_usage")
            .and_then(Value::as_bool)
            .ok_or(())?;
        let deadline_seconds = deadline(frame)?;
        let (codex, claude) = match frame.get("executables") {
            None => (None, None),
            Some(Value::Object(executables)) => (
                executable(executables.get("codex"))?,
                executable(executables.get("claude"))?,
            ),
            Some(_) => return Err(()),
        };
        Ok(InventoryFrame {
            include_usage,
            deadline_seconds,
            codex,
            claude,
        })
    })();
    parsed.map_or(Inbound::InvalidInventory, Inbound::Inventory)
}

/// Parse one SDK frame. `first` selects which frame types are in order.
pub fn parse_frame(line: &[u8], first: bool) -> Inbound {
    let Ok(text) = std::str::from_utf8(line) else {
        return Inbound::Invalid;
    };
    let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(text) else {
        return Inbound::Invalid;
    };
    match (frame.get("type").and_then(Value::as_str), first) {
        (Some("run"), true) => parse_run(&frame),
        (Some("list_providers"), true) => parse_inventory(&frame),
        (Some("cancel"), false) => Inbound::Cancel,
        _ => Inbound::Invalid,
    }
}

/// Read one newline-terminated frame of at most [`MAX_SDK_FRAME`] bytes.
/// Returns `Ok(None)` at a clean EOF and an error for an oversized or
/// unterminated frame.
pub fn read_line(input: &mut impl BufRead) -> Result<Option<Vec<u8>>, ()> {
    let mut line = Vec::new();
    let read = input
        .take(MAX_SDK_FRAME as u64)
        .read_until(b'\n', &mut line)
        .map_err(|_| ())?;
    if read == 0 {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') {
        return Err(());
    }
    Ok(Some(line))
}

/// Read SDK frames on a dedicated thread and forward them in order.
///
/// After the first invalid frame or EOF the reader stops: later bytes have
/// no effect on the operation.
pub fn spawn_reader(sender: mpsc::UnboundedSender<Inbound>) -> io::Result<()> {
    std::thread::Builder::new()
        .name("stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let mut input = stdin.lock();
            let mut first = true;
            loop {
                let frame = match read_line(&mut input) {
                    Ok(Some(line)) => parse_frame(&line, first),
                    Ok(None) => Inbound::Eof,
                    Err(()) => Inbound::Invalid,
                };
                first = false;
                let last = matches!(
                    frame,
                    Inbound::Eof
                        | Inbound::Invalid
                        | Inbound::InvalidRun { .. }
                        | Inbound::InvalidInventory
                );
                if sender.send(frame).is_err() || last {
                    return;
                }
            }
        })
        .map(drop)
}

/// A frame waiting for the writer.
enum Pending {
    Hello,
    Event {
        kind: EventKind,
        value: Option<String>,
    },
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Pending>,
    /// The newest snapshot that arrived while the queue was full.
    snapshot: Option<Pending>,
    finished: Option<Value>,
    truncated: bool,
    /// No `finished` will come; stop after the queued frames.
    closed: bool,
}

impl Queue {
    fn full(&self) -> bool {
        self.frames.len() >= WRITER_QUEUE || self.snapshot.is_some()
    }

    fn next(&mut self) -> Option<Pending> {
        let frame = self.frames.pop_front();
        if self.frames.len() < WRITER_QUEUE
            && let Some(snapshot) = self.snapshot.take()
        {
            self.frames.push_back(snapshot);
        }
        frame.or_else(|| self.frames.pop_front())
    }
}

/// Run identity echoed in every event frame.
#[derive(Clone)]
pub struct RunIdentity {
    pub run_id: String,
    pub provider: Provider,
}

/// The bounded stdout writer.
///
/// It holds at most [`WRITER_QUEUE`] live frames. When full it drops further
/// `activity` and `answer_delta` frames, keeps the newest `answer_snapshot`
/// and always has room for `finished`, which then carries `truncated: true`.
/// Sequence numbers are assigned when a frame is written, so they stay
/// contiguous among the frames the SDK receives.
#[derive(Clone)]
pub struct Writer {
    shared: Arc<(Mutex<Queue>, Condvar)>,
}

impl Writer {
    /// Start the writer thread. The returned handle finishes when
    /// `finished` was written or stdout failed.
    pub fn start(
        identity: Arc<Mutex<Option<RunIdentity>>>,
    ) -> io::Result<(Self, std::thread::JoinHandle<()>)> {
        let writer = Self {
            shared: Arc::new((Mutex::new(Queue::default()), Condvar::new())),
        };
        let shared = Arc::clone(&writer.shared);
        let thread = std::thread::Builder::new()
            .name("stdout".to_owned())
            .spawn(move || write_frames(&shared, &identity))?;
        writer.push_hello();
        Ok((writer, thread))
    }

    fn with_queue(&self, change: impl FnOnce(&mut Queue)) {
        let (lock, ready) = &*self.shared;
        change(
            &mut lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        ready.notify_one();
    }

    fn push_hello(&self) {
        self.with_queue(|queue| queue.frames.push_back(Pending::Hello));
    }

    /// Queue a live event, dropping it under the overflow policy.
    pub fn event(&self, kind: EventKind, value: Option<String>) {
        self.with_queue(|queue| {
            let frame = Pending::Event { kind, value };
            match kind {
                EventKind::Activity | EventKind::AnswerDelta if queue.full() => {
                    queue.truncated = true;
                }
                EventKind::AnswerSnapshot if queue.full() => {
                    if queue.snapshot.replace(frame).is_some() {
                        queue.truncated = true;
                    }
                }
                _ => queue.frames.push_back(frame),
            }
        });
    }

    /// Queue the run's `finished` frame. `truncated` is added on write.
    pub fn finish_run(&self, result: Value) {
        self.with_queue(|queue| {
            queue.finished = Some(json!({ "type": "finished", "result": result }))
        });
    }

    /// Stop after the queued frames without a `finished` frame.
    pub fn close(&self) {
        self.with_queue(|queue| queue.closed = true);
    }

    /// Queue the inventory's `finished` frame.
    pub fn finish_inventory(&self, providers: Vec<Value>) {
        self.with_queue(|queue| {
            queue.finished = Some(json!({ "type": "finished", "providers": providers }));
        });
    }
}

fn hello() -> Value {
    json!({
        "type": "hello",
        "protocol": PROTOCOL,
        "core_version": env!("CARGO_PKG_VERSION"),
        "cli_versions": {
            "codex": Provider::Codex.cli_version(),
            "claude": Provider::Claude.cli_version(),
        },
    })
}

fn write_frames(shared: &(Mutex<Queue>, Condvar), identity: &Mutex<Option<RunIdentity>>) {
    let (lock, ready) = shared;
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let mut sequence = 0u64;
    loop {
        let (frame, last) = {
            let mut queue = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if let Some(pending) = queue.next() {
                    break (Some(pending), None);
                }
                if let Some(mut finished) = queue.finished.take() {
                    if queue.truncated && finished.get("result").is_some() {
                        finished["truncated"] = Value::Bool(true);
                    }
                    break (None, Some(finished));
                }
                if queue.closed {
                    return;
                }
                queue = ready
                    .wait(queue)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let value = match (frame, last) {
            (Some(Pending::Hello), _) => hello(),
            (Some(Pending::Event { kind, value }), _) => {
                let Some(run) = identity
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                else {
                    continue;
                };
                sequence += 1;
                let (text, activity) = match kind {
                    EventKind::Activity => (None, value),
                    EventKind::AnswerDelta | EventKind::AnswerSnapshot => (value, None),
                    EventKind::Started => (None, None),
                };
                json!({
                    "type": "event",
                    "run_id": run.run_id,
                    "provider": run.provider.name(),
                    "sequence": sequence,
                    "kind": kind.name(),
                    "text": text,
                    "activity": activity,
                })
            }
            (None, Some(finished)) => finished,
            (None, None) => continue,
        };
        let mut line = value.to_string().into_bytes();
        line.push(b'\n');
        debug_assert!(line.len() <= MAX_CORE_FRAME, "core frame over the cap");
        // A closed or failed stdout ends the writer; cleanup never waits on it.
        if output
            .write_all(&line)
            .and_then(|()| output.flush())
            .is_err()
        {
            return;
        }
        if value.get("type").and_then(Value::as_str) == Some("finished") {
            return;
        }
    }
}

/// A failed run result for a request the core rejected or stopped.
pub fn failed_result(run_id: &str, provider: Provider, failure: &Failure) -> Value {
    json!({
        "run_id": run_id,
        "provider": provider.name(),
        "status": "failed",
        "text": null,
        "error": failure.to_json(),
        "native_session_id": null,
        "actual_model": null,
        "usage": null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(writer: &Writer) -> (Vec<&'static str>, bool) {
        let (lock, _) = &*writer.shared;
        let mut queue = lock.lock().unwrap();
        let mut kinds = Vec::new();
        while let Some(frame) = queue.next() {
            kinds.push(match frame {
                Pending::Hello => "hello",
                Pending::Event { kind, .. } => kind.name(),
            });
        }
        (kinds, queue.truncated)
    }

    fn idle_writer() -> Writer {
        Writer {
            shared: Arc::new((Mutex::new(Queue::default()), Condvar::new())),
        }
    }

    #[test]
    fn overflow_drops_live_updates_and_keeps_the_newest_snapshot() {
        let writer = idle_writer();
        for _ in 0..WRITER_QUEUE {
            writer.event(EventKind::Activity, Some("turn_started".to_owned()));
        }
        writer.event(EventKind::AnswerDelta, Some("lost".to_owned()));
        writer.event(EventKind::AnswerSnapshot, Some("old".to_owned()));
        writer.event(EventKind::AnswerSnapshot, Some("new".to_owned()));
        let (kinds, truncated) = kinds(&writer);
        assert!(truncated);
        assert_eq!(kinds.len(), WRITER_QUEUE + 1);
        assert_eq!(kinds.last(), Some(&"answer_snapshot"));
    }

    #[test]
    fn frames_are_validated() {
        let run = br#"{"type":"run","run_id":"r1","provider":"codex","cwd":"/w","prompt":"Hi","permissions":"prompt_only","deadline_seconds":1,"extra":true}"#;
        assert!(matches!(parse_frame(run, true), Inbound::Run(_)));
        assert!(matches!(parse_frame(run, false), Inbound::Invalid));
        let bad = br#"{"type":"run","run_id":"r1","provider":"codex","cwd":"/w","prompt":"Hi","permissions":"prompt_only","deadline_seconds":0}"#;
        assert!(matches!(parse_frame(bad, true), Inbound::InvalidRun { .. }));
        let anonymous = br#"{"type":"run","provider":"codex"}"#;
        assert!(matches!(parse_frame(anonymous, true), Inbound::Invalid));
        assert!(matches!(
            parse_frame(br#"{"type":"list_providers"}"#, true),
            Inbound::InvalidInventory
        ));
        assert!(matches!(
            parse_frame(br#"{"type":"cancel"}"#, true),
            Inbound::Invalid
        ));
        assert!(matches!(
            parse_frame(br#"{"type":"cancel"}"#, false),
            Inbound::Cancel
        ));
        assert!(matches!(parse_frame(b"[1]", true), Inbound::Invalid));
        assert!(matches!(parse_frame(b"\xff", true), Inbound::Invalid));
    }

    #[test]
    fn unterminated_and_oversized_lines_are_errors() {
        let mut input = io::Cursor::new(b"{}\n{}".to_vec());
        assert_eq!(read_line(&mut input), Ok(Some(b"{}\n".to_vec())));
        assert_eq!(read_line(&mut input), Err(()));
        let mut big = io::Cursor::new(vec![b' '; MAX_SDK_FRAME + 1]);
        assert_eq!(read_line(&mut big), Err(()));
        let mut empty = io::Cursor::new(Vec::new());
        assert_eq!(read_line(&mut empty), Ok(None));
    }
}
