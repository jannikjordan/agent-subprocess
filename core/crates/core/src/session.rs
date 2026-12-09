//! Interactive session lifecycle shared by provider adapters.

#[cfg(debug_assertions)]
mod scripted;

use crate::failure::Failure;
use crate::operation::deadline_after;
use crate::protocol::{self, Inbound, ModelSelection, RunIdentity, Writer};
use crate::providers::{NONESSENTIAL_ENV, is_session_id, validate_model_effort};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_GRACE: Duration = Duration::from_secs(5);
const TEXT_LIMIT: usize = 1024 * 1024;
type Result<T> = std::result::Result<T, Failure>;

// The scripted adapter is the only consumer of adapter-facing fields in I1a.
#[cfg_attr(not(debug_assertions), allow(dead_code))]
struct OpenSession {
    cwd: String,
    mode: String,
    selection: ModelSelection,
    title: Option<String>,
    startup: f64,
    turn: Option<f64>,
    idle: Option<f64>,
}

fn invalid() -> Failure {
    Failure::invalid_frame()
}

fn mode(value: &Value) -> Result<&str> {
    match value.as_str() {
        Some(mode @ ("ask" | "accept_edits" | "plan")) => Ok(mode),
        Some(_) => Err(Failure::new(
            "unsupported_setting",
            "Unknown approval mode.",
        )),
        None => Err(invalid()),
    }
}

fn seconds(frame: &Map<String, Value>, key: &str) -> Result<Option<f64>> {
    frame
        .get(key)
        .map(|value| {
            value
                .as_f64()
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                .ok_or_else(invalid)
        })
        .transpose()
}

impl OpenSession {
    fn parse(frame: Map<String, Value>) -> Result<Self> {
        if frame.get("permissions").and_then(Value::as_str) != Some("user_cli")
            || frame.get("workspace_trusted").and_then(Value::as_bool) != Some(true)
            || frame
                .get("trust_workspace")
                .is_some_and(|value| !value.is_boolean())
        {
            return Err(invalid());
        }
        let optional = |key| protocol::string_if_present(&frame, key).map_err(|()| invalid());
        let title = optional("title")?;
        if title.as_ref().is_some_and(String::is_empty)
            || optional("resume_session_id")?
                .as_deref()
                .is_some_and(|id| !is_session_id(id))
        {
            return Err(invalid());
        }
        protocol::executable(frame.get("executable")).map_err(|()| invalid())?;
        if let Some(names) = frame.get("env_passthrough") {
            validate_env(names)?;
        }
        seconds(&frame, "approval_timeout_seconds")?;
        let selection = ModelSelection::parse(&frame).map_err(|()| invalid())?;
        validate_model_effort(selection.model.as_deref(), selection.effort.as_deref())?;
        let cwd = frame
            .get("cwd")
            .and_then(Value::as_str)
            .and_then(|path| crate::platform::resolve(Path::new(path)).ok())
            .filter(|path| path.is_dir())
            .ok_or_else(|| {
                Failure::new("invalid_request", "Choose an existing working directory.")
            })?;
        Ok(Self {
            cwd: cwd.to_string_lossy().into_owned(),
            mode: mode(frame.get("approval_mode").ok_or_else(invalid)?)?.to_owned(),
            selection,
            title,
            startup: seconds(&frame, "startup_timeout_seconds")?.unwrap_or(120.0),
            turn: seconds(&frame, "turn_deadline_seconds")?,
            idle: seconds(&frame, "idle_close_seconds")?,
        })
    }
}

fn validate_env(value: &Value) -> Result<()> {
    let names = value
        .as_array()
        .filter(|names| names.len() <= 64)
        .ok_or_else(invalid)?;
    let mut seen = HashSet::new();
    for name in names {
        let name = name.as_str().ok_or_else(invalid)?;
        let mut bytes = name.bytes();
        if name.len() > 128
            || !bytes
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            || !bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || NONESSENTIAL_ENV
                .iter()
                .any(|(key, _)| name == *key || (cfg!(windows) && name.eq_ignore_ascii_case(key)))
            || !seen.insert(if cfg!(windows) {
                name.to_ascii_uppercase()
            } else {
                name.to_owned()
            })
        {
            return Err(invalid());
        }
    }
    Ok(())
}

#[cfg_attr(not(debug_assertions), allow(dead_code))]
enum Control {
    Send { turn: u64, text: String },
    Interrupt(u64),
    Close,
}

#[cfg_attr(not(debug_assertions), allow(dead_code))]
enum ProviderEvent {
    Ready(Value),
    Event(u64, String, Value),
    Finished(u64, &'static str),
    Interrupted(u64),
    Failed(Failure),
}

// The reader publishes normalized events. The control writer uses its own
// queue so a provider write can wait without blocking command settlement.
trait Adapter {
    fn start(
        self: Box<Self>,
        request: &OpenSession,
        events: mpsc::Sender<ProviderEvent>,
    ) -> (mpsc::Sender<Control>, JoinHandle<()>);
}

fn adapter() -> Result<Box<dyn Adapter>> {
    #[cfg(debug_assertions)]
    if let Some(path) = crate::hooks::get(crate::hooks::ADAPTER) {
        return scripted::load(Path::new(&path))
            .map(|adapter| Box::new(adapter) as Box<dyn Adapter>);
    }
    Err(Failure::new(
        "unsupported_setting",
        "The provider does not support interactive sessions.",
    ))
}

pub(crate) async fn run(
    id: RunIdentity,
    frame: Option<Map<String, Value>>,
    writer: &Writer,
    mut frames: mpsc::Receiver<Inbound>,
    start: Instant,
) {
    let prepared = frame
        .ok_or_else(invalid)
        .and_then(OpenSession::parse)
        .and_then(|request| Ok((adapter()?, request)));
    let (status, error, native_id) = match prepared {
        Ok((adapter, request)) => {
            let (events_tx, mut events) = mpsc::channel(protocol::WRITER_QUEUE);
            let (transport, reader) = adapter.start(&request, events_tx);
            let (control, mut controls) = mpsc::channel(protocol::WRITER_QUEUE);
            let control_writer = tokio::spawn(async move {
                while let Some(control) = controls.recv().await {
                    if transport.send(control).await.is_err() {
                        break;
                    }
                }
            });
            let (arm, deadlines) = watch::channel(None);
            let (elapsed, mut alarms) = mpsc::channel(1);
            let timer = tokio::spawn(run_timer(deadlines, elapsed));
            let mut session = Session {
                id: &id,
                writer,
                control,
                request: &request,
                commands: HashSet::new(),
                turn: None,
                turn_count: 0,
                interrupt: None,
                native_id: Value::Null,
                startup: Some(deadline_after(request.startup, start)),
                idle: None,
                closing: None,
            };
            let outcome = session
                .drive(&mut frames, &mut events, &arm, &mut alarms)
                .await;
            let (status, error) = match outcome {
                Ok(()) => ("closed", None),
                Err(failure) => {
                    let status = match failure.code {
                        "timeout" => "timed_out",
                        "cancelled" => "cancelled",
                        _ => "failed",
                    };
                    (status, Some(failure))
                }
            };
            let pending_error = error.clone().unwrap_or_else(provider_exit);
            let _ = session.end_turn(
                if status == "failed" {
                    "failed"
                } else {
                    "interrupted"
                },
                Some(&pending_error),
            );
            for task in [control_writer, reader, timer] {
                task.abort();
                let _ = task.await;
            }
            (status, error, session.native_id)
        }
        Err(error) => ("failed", Some(error), Value::Null),
    };
    writer.finish_session(json!({
        "session_ref": id.run_id, "provider": id.provider.name(), "status": status,
        "error": error.map(|error| error.to_json()), "native_session_id": native_id,
    }));
}

struct Turn {
    id: u64,
    pending: Option<(String, String)>,
    deadline: Option<Instant>,
}

struct Interrupt {
    commands: Vec<String>,
    deadline: Instant,
}

struct Session<'a> {
    id: &'a RunIdentity,
    writer: &'a Writer,
    control: mpsc::Sender<Control>,
    request: &'a OpenSession,
    commands: HashSet<String>,
    turn: Option<Turn>,
    turn_count: u64,
    interrupt: Option<Interrupt>,
    native_id: Value,
    startup: Option<Instant>,
    idle: Option<Instant>,
    closing: Option<Instant>,
}

fn provider_exit() -> Failure {
    Failure::new("provider_error", "The interactive provider exited.")
}

impl Session<'_> {
    async fn drive(
        &mut self,
        frames: &mut mpsc::Receiver<Inbound>,
        events: &mut mpsc::Receiver<ProviderEvent>,
        arm: &watch::Sender<Option<Instant>>,
        alarms: &mut mpsc::Receiver<Instant>,
    ) -> Result<()> {
        loop {
            let turn = self.turn.as_ref().and_then(|turn| turn.deadline);
            let interrupt = self.interrupt.as_ref().map(|pending| pending.deadline);
            let deadline = [self.startup, self.idle, turn, interrupt, self.closing]
                .into_iter()
                .flatten()
                .min();
            arm.send_if_modified(|armed| {
                if *armed == deadline {
                    return false;
                }
                *armed = deadline;
                true
            });
            tokio::select! {
                alarm = alarms.recv() => {
                    if alarm != deadline || alarm.is_none() { continue; }
                    if deadline == self.closing { return Ok(()); }
                    if deadline == self.startup {
                        return Err(Failure::new("timeout", "The interactive provider did not become ready."));
                    }
                    if deadline == interrupt {
                        return Err(Failure::new("provider_error", "The provider did not acknowledge the interrupt."));
                    }
                    if deadline == self.idle { self.close()?; } else { self.interrupt(None)?; }
                }
                frame = frames.recv() => match frame {
                    Some(Inbound::Command(frame)) => self.command(frame)?,
                    Some(Inbound::Cancel | Inbound::Eof) | None => {
                        return Err(Failure::new("cancelled", "The interactive session was cancelled."));
                    }
                    _ => return Err(invalid()),
                },
                event = events.recv() => match event {
                    Some(event) => self.provider_event(event)?,
                    None if self.closing.is_some() => return Ok(()),
                    None => return Err(provider_exit()),
                },
            }
        }
    }

    fn emit(&self, kind: &str, turn: Option<u64>, data: Value, lifecycle: bool) -> Result<()> {
        let frame = json!({
            "type": "session_event", "session_ref": self.id.run_id, "provider": self.id.provider.name(),
            "kind": kind, "turn_id": turn.map(|id| format!("t{id}")), "data": data,
        });
        if self.writer.session_event(frame, lifecycle) {
            Ok(())
        } else {
            Err(Failure::new(
                "core_error",
                "The interactive event queue is full.",
            ))
        }
    }

    fn result(&self, command: &str, error: Option<&Failure>) -> Result<()> {
        self.emit("command_result", None, json!({
            "command_id": command, "outcome": if error.is_some() { "rejected" } else { "accepted" },
            "error": error.map(Failure::to_json),
        }), true)
    }

    fn write(&self, control: Control) -> Result<()> {
        self.control.try_send(control).map_err(|_| provider_exit())
    }

    fn command(&mut self, frame: Map<String, Value>) -> Result<()> {
        let id = frame
            .get("command_id")
            .and_then(Value::as_str)
            .filter(|id| protocol::is_wire_id(id))
            .ok_or_else(invalid)?;
        if !self.commands.insert(id.to_owned()) {
            return Err(invalid());
        }
        let kind = frame["type"].as_str().ok_or_else(invalid)?;
        let rejection = match kind {
            _ if self.closing.is_some() => session_closing(),
            "send" | "set_mode" if self.turn.is_some() => {
                Failure::new("turn_active", "A turn is already running.")
            }
            "send" => {
                let text = frame.get("text").and_then(Value::as_str).filter(|text| {
                    !text.is_empty() && text.len() <= TEXT_LIMIT && !text.contains('\0')
                });
                if let Some(text) = text {
                    return self.start_turn(id, text.to_owned());
                }
                invalid()
            }
            "close" => {
                self.result(id, None)?;
                return self.close();
            }
            "interrupt" => return self.interrupt(Some(id)),
            "set_mode" => mode(frame.get("approval_mode").unwrap_or(&Value::Null))
                .err()
                .unwrap_or_else(unsupported),
            "set_title"
                if frame
                    .get("title")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty) =>
            {
                invalid()
            }
            _ => unsupported(),
        };
        self.reset_idle();
        self.result(id, Some(&rejection))
    }

    fn start_turn(&mut self, command: &str, text: String) -> Result<()> {
        self.turn_count += 1;
        self.turn = Some(Turn {
            id: self.turn_count,
            pending: Some((command.to_owned(), text)),
            deadline: None,
        });
        self.idle = None;
        self.result(command, None)?;
        self.begin_turn()
    }

    fn begin_turn(&mut self) -> Result<()> {
        // Acknowledge the SDK command in order, while keeping its prompt
        // local until the adapter has reported its settings.
        if self.startup.is_none()
            && let Some(turn) = self.turn.as_mut()
            && let Some((command, text)) = turn.pending.take()
        {
            turn.deadline = self
                .request
                .turn
                .map(|seconds| deadline_after(seconds, Instant::now()));
            let id = turn.id;
            self.turn_started(id, &command)?;
            self.write(Control::Send { turn: id, text })?;
        }
        Ok(())
    }

    fn reset_idle(&mut self) {
        self.idle = (self.startup.is_none() && self.turn.is_none() && self.closing.is_none())
            .then(|| {
                self.request
                    .idle
                    .map(|seconds| deadline_after(seconds, Instant::now()))
            })
            .flatten();
    }

    fn interrupt(&mut self, command: Option<&str>) -> Result<()> {
        let Some(turn) = self.turn.as_mut() else {
            self.reset_idle();
            return command.map_or(Ok(()), |id| self.result(id, None));
        };
        if turn.pending.is_some() {
            if let Some(command) = command {
                self.result(command, None)?;
            }
            return self.end_turn("interrupted", None);
        }
        turn.deadline = None;
        let id = turn.id;
        if self.interrupt.is_none() {
            if let Err(failure) = self.write(Control::Interrupt(id)) {
                if let Some(command) = command {
                    self.result(command, Some(&failure))?;
                }
                return Err(failure);
            }
            self.interrupt = Some(Interrupt {
                commands: Vec::new(),
                deadline: Instant::now() + CONTROL_TIMEOUT,
            });
        }
        self.interrupt
            .as_mut()
            .unwrap()
            .commands
            .extend(command.map(str::to_owned));
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.closing = Some(Instant::now() + CLOSE_GRACE);
        self.startup = None;
        self.idle = None;
        self.interrupt(None)?;
        self.write(Control::Close)
    }

    fn provider_event(&mut self, event: ProviderEvent) -> Result<()> {
        match event {
            ProviderEvent::Ready(report) if self.closing.is_none() => {
                if report["approval_mode"] != self.request.mode || report["cwd"] != self.request.cwd
                {
                    return Err(Failure::new(
                        "unsupported_setting",
                        "The provider reported different session settings.",
                    ));
                }
                self.native_id = report["native_session_id"].clone();
                self.emit("session", None, report, true)?;
                self.startup = None;
                self.begin_turn()?;
                self.reset_idle();
            }
            ProviderEvent::Event(turn, kind, data)
                if self.is_current(turn) && self.closing.is_none() =>
            {
                self.emit(&kind, Some(turn), data, false)?;
            }
            ProviderEvent::Finished(turn, outcome) if self.is_current(turn) => {
                if self.interrupt.is_none() {
                    let error = (outcome == "failed")
                        .then(|| Failure::new("provider_error", "The turn failed."));
                    self.end_turn(outcome, error.as_ref())?;
                }
            }
            ProviderEvent::Interrupted(turn)
                if self.is_current(turn) && self.interrupt.is_some() =>
            {
                self.end_turn("interrupted", None)?
            }
            ProviderEvent::Failed(error) => return Err(error),
            _ => {}
        }
        Ok(())
    }

    fn is_current(&self, id: u64) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.id == id)
    }

    fn turn_started(&self, id: u64, command: &str) -> Result<()> {
        self.emit(
            "turn_started",
            Some(id),
            json!({"command_id": command}),
            true,
        )
    }

    fn end_turn(&mut self, outcome: &str, error: Option<&Failure>) -> Result<()> {
        if let Some(interrupt) = self.interrupt.take() {
            for id in interrupt.commands {
                self.result(&id, error)?;
            }
        }
        if let Some(turn) = self.turn.take() {
            if let Some((command, _)) = turn.pending {
                self.turn_started(turn.id, &command)?;
            }
            self.emit("turn_finished", Some(turn.id), json!({
                "outcome": outcome, "error": if outcome == "failed" { error.map(Failure::to_json) } else { None },
            }), true)?;
        }
        self.reset_idle();
        Ok(())
    }
}

async fn run_timer(
    mut deadlines: watch::Receiver<Option<Instant>>,
    elapsed: mpsc::Sender<Instant>,
) {
    loop {
        let deadline = *deadlines.borrow_and_update();
        if let Some(deadline) = deadline {
            tokio::select! {
                () = sleep_until(deadline) => {
                    if elapsed.send(deadline).await.is_err() { return; }
                }
                changed = deadlines.changed() => {
                    if changed.is_err() { return; }
                    continue;
                }
            }
        }
        if deadlines.changed().await.is_err() {
            return;
        }
    }
}

fn unsupported() -> Failure {
    Failure::new(
        "unsupported_operation",
        "The adapter does not support this command.",
    )
}

fn session_closing() -> Failure {
    Failure::new("session_closing", "The session is closing.")
}
