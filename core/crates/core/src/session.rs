//! Interactive session lifecycle shared by provider adapters.

#[cfg(debug_assertions)]
mod scripted;

use crate::claims::{Claim, Store};
use crate::failure::Failure;
use crate::operation::deadline_after;
use crate::process::{Stop, StopReason};
use crate::protocol::{self, Inbound, ModelSelection, RunIdentity, SessionCapacity, Writer};
use crate::providers::{is_session_id, validate_model_effort};
use crate::user_cli::NONESSENTIAL_ENV;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_GRACE: Duration = Duration::from_secs(5);
const TEXT_LIMIT: usize = 1024 * 1024;
const COMMAND_LIMIT: usize = 16_384;
type Result<T> = std::result::Result<T, Failure>;

// The scripted adapter is the only consumer of adapter-facing fields in I1a.
#[cfg_attr(not(debug_assertions), allow(dead_code))]
struct OpenSession {
    cwd: String,
    mode: String,
    selection: ModelSelection,
    title: Option<String>,
    resume: Option<String>,
    startup: f64,
    turn: Option<f64>,
    idle: Option<f64>,
}

fn invalid() -> Failure {
    Failure::invalid_frame()
}

fn identifier(value: &Value) -> Result<&str> {
    let value = value.as_str().ok_or_else(invalid)?;
    let name = value
        .strip_prefix("--")
        .or_else(|| value.strip_prefix('-'))
        .unwrap_or(value);
    let mut bytes = name.bytes();
    if name.len() <= 64
        && bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    {
        Ok(value)
    } else {
        Err(invalid())
    }
}

fn mode(value: &Value) -> Result<&str> {
    match identifier(value)? {
        mode @ ("ask" | "accept_edits" | "plan") => Ok(mode),
        _ => Err(Failure::new(
            "unsupported_setting",
            "Unknown approval mode.",
        )),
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
        let resume = optional("resume_session_id")?;
        if title.as_ref().is_some_and(String::is_empty)
            || resume.as_deref().is_some_and(|id| !is_session_id(id))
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
            resume,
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
    StartupControl { id: u64, pending: bool },
    Ready(Value),
    Event(u64, String, Value),
    Finished(u64, &'static str),
    Interrupted(u64),
    Failed(Failure),
}

// The control sender reaches the adapter's input directly. Acceptance
// commits only when dispatch to that input succeeds.
trait Adapter {
    /// The environment this adapter will pass to its provider.
    fn environment(&self) -> &[(OsString, OsString)];

    fn start(
        self: Box<Self>,
        request: &OpenSession,
        events: mpsc::Sender<ProviderEvent>,
    ) -> Transport;
}

struct Transport {
    control: mpsc::Sender<Control>,
    tasks: Vec<JoinHandle<()>>,
    #[cfg(debug_assertions)]
    observations: watch::Sender<scripted::Observations>,
    #[cfg(debug_assertions)]
    admission_dir: std::path::PathBuf,
}

async fn adapter(startup: Instant) -> Result<Box<dyn Adapter>> {
    #[cfg(debug_assertions)]
    if let Some(path) = crate::hooks::get(crate::hooks::ADAPTER) {
        let load = tokio::task::spawn_blocking(move || scripted::load(Path::new(&path)));
        let script = tokio::time::timeout_at(startup, load)
            .await
            .map_err(|_| startup_timeout())?
            .map_err(|_| Failure::new("core_error", "The adapter could not be loaded."))??;
        return Ok(Box::new(script));
    }
    let _ = startup;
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
    stop: &Stop,
    start: Instant,
) {
    let prepared = async {
        let request = OpenSession::parse(frame.ok_or_else(invalid)?)?;
        let startup = deadline_after(request.startup, start);
        let adapter = tokio::select! {
            adapter = adapter(startup) => adapter?,
            () = stop.wait() => return Err(input_stop(stop, &mut frames, &HashSet::new())),
        };
        let path = id
            .provider
            .store(adapter.environment(), Path::new(&request.cwd));
        let store = Store::new(id.provider, path);
        let claim = request
            .resume
            .as_deref()
            .map(|id| store.resume(id))
            .transpose()?;
        Ok((adapter, request, startup, store, claim))
    }
    .await;
    let (outcome, native_id) = match prepared {
        Ok((adapter, request, startup, store, claim)) => {
            let (events_tx, mut events) = mpsc::channel(protocol::WRITER_QUEUE);
            let transport = adapter.start(&request, events_tx);
            let (arm, deadlines) = watch::channel(None);
            let (elapsed, mut alarms) = mpsc::channel(1);
            let timer = tokio::spawn(run_timer(deadlines, elapsed));
            let mut session = Session {
                id: &id,
                writer,
                control: transport.control,
                request: &request,
                store,
                claim,
                #[cfg(debug_assertions)]
                observations: transport.observations,
                commands: HashSet::new(),
                pending_send: None,
                turn: None,
                turn_count: 0,
                interrupt: None,
                native_id: Value::Null,
                startup: Some(startup),
                startup_controls: HashMap::new(),
                idle: None,
                closing: None,
            };
            let outcome = session
                .drive(&mut frames, &mut events, &arm, &mut alarms, stop)
                .await;
            let pending_error = outcome
                .as_ref()
                .err()
                .cloned()
                .unwrap_or_else(provider_exit);
            session.reject_send(&pending_error);
            let turn_outcome = if outcome
                .as_ref()
                .is_err_and(|failure| failure.code != "cancelled")
            {
                "failed"
            } else {
                "interrupted"
            };
            session.end_turn(turn_outcome, Some(&pending_error));
            for task in transport.tasks.into_iter().chain([timer]) {
                task.abort();
                let _ = task.await;
            }
            crate::process::settle_orphans().await;
            let outcome = outcome.and(Claim::release(session.claim));
            #[cfg(debug_assertions)]
            let outcome = outcome.and(scripted::record_admitted(
                &transport.admission_dir,
                &session.commands,
            ));
            (outcome, session.native_id)
        }
        Err(error) => (Err(error), Value::Null),
    };
    let status = match outcome.as_ref().err().map(|error| error.code) {
        None => "closed",
        Some("timeout") => "timed_out",
        Some("cancelled") => "cancelled",
        Some(_) => "failed",
    };
    writer.finish_session(json!({
        "session_ref": id.run_id, "provider": id.provider.name(), "status": status,
        "error": outcome.err().map(|error| error.to_json()), "native_session_id": native_id,
    }));
}

struct Command {
    id: String,
    result: OwnedSemaphorePermit,
}

struct Turn {
    id: u64,
    terminal: OwnedSemaphorePermit,
    deadline: Option<Instant>,
}

struct Interrupt {
    commands: Vec<Command>,
    deadline: Instant,
}

struct Session<'a> {
    id: &'a RunIdentity,
    writer: &'a Writer,
    control: mpsc::Sender<Control>,
    #[cfg(debug_assertions)]
    observations: watch::Sender<scripted::Observations>,
    request: &'a OpenSession,
    store: Store,
    claim: Option<Claim>,
    commands: HashSet<String>,
    pending_send: Option<(Command, String)>,
    turn: Option<Turn>,
    turn_count: u64,
    interrupt: Option<Interrupt>,
    native_id: Value,
    startup: Option<Instant>,
    startup_controls: HashMap<u64, Instant>,
    idle: Option<Instant>,
    closing: Option<Instant>,
}

fn provider_exit() -> Failure {
    Failure::new(
        "provider_error",
        "The interactive provider connection closed.",
    )
}

fn startup_timeout() -> Failure {
    Failure::new("timeout", "The interactive provider did not become ready.")
}

fn cancelled() -> Failure {
    Failure::new("cancelled", "The interactive session was cancelled.")
}

fn input_stop(
    stop: &Stop,
    frames: &mut mpsc::Receiver<Inbound>,
    admitted: &HashSet<String>,
) -> Failure {
    if stop.reason() == Some(StopReason::Invalid) {
        return invalid();
    }
    // Stateless frame errors reach Stop directly. Check queued identifiers
    // for the remaining frame error without admitting any more commands.
    let mut queued = HashSet::new();
    while let Ok(Inbound::Command(id, _)) = frames.try_recv() {
        if admitted.contains(&id) || !queued.insert(id) {
            return invalid();
        }
    }
    cancelled()
}

fn admit_id(seen: &mut HashSet<String>, id: &str, limit: usize) -> Result<()> {
    if seen.contains(id) {
        return Err(invalid());
    }
    if seen.len() >= limit {
        return Err(Failure::new(
            "command_limit",
            "The session reached its command limit.",
        ));
    }
    seen.insert(id.to_owned());
    Ok(())
}

#[test]
fn command_budget_retains_the_oldest_id_and_refuses_overflow() {
    let mut seen = HashSet::new();
    for id in ["first", "second", "third"] {
        admit_id(&mut seen, id, 3).unwrap();
    }
    assert_eq!(
        admit_id(&mut seen, "first", 3).unwrap_err().code,
        "invalid_request"
    );
    assert_eq!(
        admit_id(&mut seen, "fourth", 3).unwrap_err().code,
        "command_limit"
    );
    assert_eq!(seen.len(), 3);
}

#[test]
fn queued_duplicate_precedes_cancel() {
    let (signal, stop) = crate::process::stop_channel();
    signal.request(StopReason::Cancel);
    for (admitted, queued) in [
        (HashSet::from(["old".to_owned()]), vec!["old"]),
        (HashSet::new(), vec!["new", "new"]),
    ] {
        let (sender, mut frames) = mpsc::channel(2);
        for id in queued {
            sender
                .try_send(Inbound::Command(id.to_owned(), Map::new()))
                .unwrap();
        }
        assert_eq!(
            input_stop(&stop, &mut frames, &admitted).code,
            "invalid_request"
        );
    }
}

impl Session<'_> {
    async fn drive(
        &mut self,
        frames: &mut mpsc::Receiver<Inbound>,
        events: &mut mpsc::Receiver<ProviderEvent>,
        arm: &watch::Sender<Option<Instant>>,
        alarms: &mut mpsc::Receiver<Instant>,
        stop: &Stop,
    ) -> Result<()> {
        loop {
            let turn = self.turn.as_ref().and_then(|turn| turn.deadline);
            let interrupt = self.interrupt.as_ref().map(|pending| pending.deadline);
            let startup_reply = self.startup_controls.values().copied().min();
            let deadline = [
                self.startup,
                self.idle,
                turn,
                interrupt,
                startup_reply,
                self.closing,
            ]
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
                () = stop.wait() => return Err(input_stop(stop, frames, &self.commands)),
                alarm = alarms.recv() => {
                    if alarm != deadline || alarm.is_none() { continue; }
                    if deadline == self.closing { return Ok(()); }
                    if deadline == self.startup { return Err(startup_timeout()); }
                    if deadline == interrupt || deadline == startup_reply {
                        return Err(Failure::new("provider_error", "A provider control request timed out."));
                    }
                    if deadline == self.idle { self.close()?; } else { self.interrupt(None)?; }
                }
                input = receive(frames, self.writer) => match input? {
                    (Some(Inbound::Command(id, frame)), slot) => self.command(id, frame, slot)?,
                    (Some(Inbound::SessionOverflow), _) if !stop.is_set() => {
                        return Err(Failure::new("core_error", "The SDK command queue overflowed."));
                    }
                    (Some(Inbound::SessionOverflow) | None, _) => {
                        return Err(input_stop(stop, frames, &self.commands));
                    }
                    _ => return Err(invalid()),
                },
                event = events.recv() => match event {
                    Some(event) => self.provider_event(event)?,
                    None if self.closing.is_some() => return Ok(()),
                    None => return Err(provider_exit()),
                },
                () = self.control.closed(), if self.closing.is_none() => {
                    while let Ok(event) = events.try_recv() {
                        self.provider_event(event)?;
                    }
                    return Err(provider_exit());
                },
            }
        }
    }

    fn emit(&self, kind: &str, turn: Option<u64>, data: Value, capacity: SessionCapacity) -> bool {
        let frame = json!({
            "type": "session_event", "session_ref": self.id.run_id, "provider": self.id.provider.name(),
            "kind": kind, "turn_id": turn.map(|id| format!("t{id}")), "data": data,
        });
        self.writer.session_event(frame, capacity)
    }

    fn result(&self, command: Command, error: Option<&Failure>) {
        self.emit("command_result", None, json!({
            "command_id": command.id, "outcome": if error.is_some() { "rejected" } else { "accepted" },
            "error": error.map(Failure::to_json),
        }), SessionCapacity::Reserved(command.result));
        #[cfg(debug_assertions)]
        self.observations.send_if_modified(|state| {
            state.record(&command.id, scripted::CommandMilestone::ResultQueued)
        });
    }

    fn write(&self, control: Control) -> Result<()> {
        self.control.try_send(control).map_err(|_| provider_exit())
    }

    fn command(
        &mut self,
        id: String,
        frame: Map<String, Value>,
        result: OwnedSemaphorePermit,
    ) -> Result<()> {
        let command = Command { id, result };
        if let Err(failure) = admit_id(&mut self.commands, &command.id, COMMAND_LIMIT) {
            if failure.code == "command_limit" {
                self.result(command, Some(&failure));
            }
            return Err(failure);
        }
        #[cfg(debug_assertions)]
        self.observations.send_if_modified(|state| {
            state.record(&command.id, scripted::CommandMilestone::Admitted)
        });
        let kind = frame["type"].as_str().ok_or_else(invalid)?;
        let rejection = match kind {
            _ if self.closing.is_some() => session_closing(),
            "set_mode" if identifier(&frame["approval_mode"]).is_err() => invalid(),
            "send" | "set_mode" if self.turn.is_some() || self.pending_send.is_some() => {
                Failure::new("turn_active", "A turn is already running.")
            }
            "send" => {
                let text = frame.get("text").and_then(Value::as_str).filter(|text| {
                    !text.is_empty() && text.len() <= TEXT_LIMIT && !text.contains('\0')
                });
                if let Some(text) = text {
                    self.pending_send = Some((command, text.to_owned()));
                    self.idle = None;
                    return self.begin_turn();
                }
                invalid()
            }
            "close" => {
                self.result(command, None);
                return self.close();
            }
            "interrupt" => return self.interrupt(Some(command)),
            "set_mode" => mode(&frame["approval_mode"])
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
            "approval_reply"
                if identifier(&frame["decision"]).is_err()
                    || frame
                        .get("next_mode")
                        .is_some_and(|value| identifier(value).is_err()) =>
            {
                invalid()
            }
            _ => unsupported(),
        };
        self.reset_idle();
        self.result(command, Some(&rejection));
        Ok(())
    }

    fn begin_turn(&mut self) -> Result<()> {
        if self.startup.is_some() {
            return Ok(());
        }
        let Some((command, text)) = self.pending_send.take() else {
            return Ok(());
        };
        let Some(terminal) = self.writer.turn_slot() else {
            self.result(
                command,
                Some(&Failure::new(
                    "turn_active",
                    "Earlier turns are still being delivered.",
                )),
            );
            self.reset_idle();
            return Ok(());
        };
        let id = self.turn_count + 1;
        if let Err(failure) = self.write(Control::Send { turn: id, text }) {
            self.result(command, Some(&failure));
            return Err(failure);
        }
        let command_id = command.id.clone();
        self.result(command, None);
        self.emit(
            "turn_started",
            Some(id),
            json!({"command_id": command_id}),
            SessionCapacity::TurnStart,
        );
        self.turn_count = id;
        self.turn = Some(Turn {
            id,
            terminal,
            deadline: self
                .request
                .turn
                .map(|seconds| deadline_after(seconds, Instant::now())),
        });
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

    fn reject_send(&mut self, error: &Failure) {
        if let Some((command, _)) = self.pending_send.take() {
            self.result(command, Some(error));
        }
    }

    fn interrupt(&mut self, command: Option<Command>) -> Result<()> {
        let Some(turn) = self.turn.as_mut() else {
            self.reject_send(&Failure::new(
                "cancelled",
                "The send was interrupted before dispatch.",
            ));
            if let Some(command) = command {
                self.result(command, None);
            }
            self.reset_idle();
            return Ok(());
        };
        turn.deadline = None;
        let id = turn.id;
        if self.interrupt.is_none() {
            if let Err(failure) = self.write(Control::Interrupt(id)) {
                if let Some(command) = command {
                    self.result(command, Some(&failure));
                }
                return Err(failure);
            }
            self.interrupt = Some(Interrupt {
                commands: Vec::new(),
                deadline: Instant::now() + CONTROL_TIMEOUT,
            });
        }
        self.interrupt.as_mut().unwrap().commands.extend(command);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.closing = Some(Instant::now() + CLOSE_GRACE);
        self.startup = None;
        self.startup_controls.clear();
        self.idle = None;
        self.reject_send(&session_closing());
        self.interrupt(None)?;
        self.write(Control::Close)
    }

    fn provider_event(&mut self, event: ProviderEvent) -> Result<()> {
        match event {
            ProviderEvent::StartupControl { id, pending } if self.startup.is_some() => {
                if pending {
                    self.startup_controls
                        .entry(id)
                        .or_insert_with(|| Instant::now() + CONTROL_TIMEOUT);
                } else {
                    self.startup_controls.remove(&id);
                }
            }
            ProviderEvent::Ready(report) => {
                self.store
                    .ready(&mut self.claim, report["native_session_id"].as_str())?;
                if self.closing.is_some() {
                    return Ok(());
                }
                if report["approval_mode"] != self.request.mode || report["cwd"] != self.request.cwd
                {
                    return Err(Failure::new(
                        "unsupported_setting",
                        "The provider reported different session settings.",
                    ));
                }
                self.native_id = report["native_session_id"].clone();
                self.event("session", None, report)?;
                self.startup = None;
                self.startup_controls.clear();
                self.begin_turn()?;
                self.reset_idle();
            }
            ProviderEvent::Event(turn, kind, data)
                if self.is_current(turn) && self.closing.is_none() =>
            {
                self.event(&kind, Some(turn), data)?;
            }
            ProviderEvent::Finished(turn, outcome)
                if self.is_current(turn) && self.interrupt.is_none() =>
            {
                let error = (outcome == "failed")
                    .then(|| Failure::new("provider_error", "The turn failed."));
                self.end_turn(outcome, error.as_ref());
            }
            ProviderEvent::Interrupted(turn)
                if self.is_current(turn) && self.interrupt.is_some() =>
            {
                self.end_turn("interrupted", None);
            }
            ProviderEvent::Failed(error) => return Err(error),
            _ => {}
        }
        Ok(())
    }

    fn is_current(&self, id: u64) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.id == id)
    }

    fn event(&self, kind: &str, turn: Option<u64>, data: Value) -> Result<()> {
        if self.emit(kind, turn, data, SessionCapacity::Event) {
            Ok(())
        } else {
            Err(Failure::new(
                "core_error",
                "The interactive event queue is full.",
            ))
        }
    }

    fn end_turn(&mut self, outcome: &str, error: Option<&Failure>) {
        if let Some(interrupt) = self.interrupt.take() {
            for command in interrupt.commands {
                self.result(command, error);
            }
        }
        if let Some(turn) = self.turn.take() {
            self.emit("turn_finished", Some(turn.id), json!({
                "outcome": outcome, "error": if outcome == "failed" { error.map(Failure::to_json) } else { None },
            }), SessionCapacity::Reserved(turn.terminal));
            #[cfg(debug_assertions)]
            self.observations
                .send_modify(|state| state.finished = turn.id);
        }
        self.reset_idle();
    }
}

async fn receive(
    frames: &mut mpsc::Receiver<Inbound>,
    writer: &Writer,
) -> Result<(Option<Inbound>, OwnedSemaphorePermit)> {
    let slot = writer
        .command_slot()
        .await
        .ok_or_else(|| Failure::new("core_error", "The SDK output closed."))?;
    Ok((frames.recv().await, slot))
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
