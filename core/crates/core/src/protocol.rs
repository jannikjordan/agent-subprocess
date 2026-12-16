//! Wire protocol v1: frame reading and validation, and the bounded writer.
//!
//! The stdin reader and the stdout writer run on their own threads, so
//! cancellation, deadlines and cleanup never wait on a stalled pipe.

use crate::failure::Failure;
use crate::process::{StopHandle, StopReason};
use crate::providers::{EventKind, Provider};
use crate::reports::TaskReport;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::time::Instant;

pub const PROTOCOL: u32 = 1;
/// The opt-in request features this core implements on the wire, sent in
/// `hello`. An SDK sends an opt-in field only when its feature is listed.
pub const FEATURES: &[&str] = &[
    "run_user_cli",
    "session",
    "interactive",
    "interactive_permission_modes",
    "interactive_ephemeral",
    crate::evidence::OUTPUT_SCHEMA,
    crate::evidence::REPORTS,
    crate::evidence::ANSWER_DELTAS,
    "approval_policy",
    #[cfg(debug_assertions)]
    "x_test_interactive",
    #[cfg(debug_assertions)]
    "x_test_interactive_control",
];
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
    pub selection: ModelSelection,
    pub permissions: String,
    pub(crate) workspace_trusted: bool,
    pub(crate) approval_timeout_seconds: Option<f64>,
    pub(crate) selector_failure: Option<Box<Failure>>,
    pub deadline_seconds: f64,
    pub executable: Option<Vec<String>>,
    /// `session` is `persistent`; the default `ephemeral` is false.
    pub persistent: bool,
    pub resume_session_id: Option<String>,
    /// Keep the exact JSON for the schema compiler, including duplicate
    /// names and numeric spelling.
    pub(crate) output_schema: Option<Box<RawValue>>,
    /// The exact report specification, compiled once the route is eligible.
    pub(crate) reports: Option<Box<RawValue>>,
    pub(crate) answer_deltas: bool,
}

/// A validated `list_providers` frame.
#[derive(Debug)]
pub struct InventoryFrame {
    pub operation: Option<String>,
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
    OpenSession(RunIdentity, Option<Map<String, Value>>),
    /// An empty map carries a rejected frame with a usable command ID.
    Command(String, Map<String, Value>),
    SessionOverflow,
    Cancel,
    /// A `run` frame that broke its schema but names a valid run and provider.
    InvalidRun {
        run_id: String,
        provider: Provider,
        scoped: bool,
    },
    /// A `list_providers` frame that broke its schema.
    InvalidInventory,
    /// Anything else that is not a valid frame.
    Invalid,
    Eof,
}

pub(crate) fn is_wire_id(value: &str) -> bool {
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

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModelSelection {
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl ModelSelection {
    pub fn parse(frame: &Map<String, Value>) -> Result<Self, ()> {
        Ok(Self {
            model: optional_string(frame, "model")?,
            effort: optional_string(frame, "effort")?,
        })
    }
}

/// A member that, when present, must be a string: unlike `model`, null is
/// not absence.
pub(crate) fn string_if_present(
    frame: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, ()> {
    match frame.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(()),
    }
}

fn persistent(frame: &Map<String, Value>) -> Result<bool, ()> {
    match frame.get("session").map(Value::as_str) {
        None | Some(Some("ephemeral")) => Ok(false),
        Some(Some("persistent")) => Ok(true),
        Some(_) => Err(()),
    }
}

fn deadline(frame: &Map<String, Value>) -> Result<f64, ()> {
    match frame.get("deadline_seconds").and_then(Value::as_f64) {
        Some(seconds) if seconds > 0.0 && seconds.is_finite() => Ok(seconds),
        _ => Err(()),
    }
}

pub(crate) fn executable(value: Option<&Value>) -> Result<Option<Vec<String>>, ()> {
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

/// Validate only the selection, before any opt-in payload is compiled.
fn run_selector_failure(frame: &Map<String, Value>) -> Option<Failure> {
    let invalid = crate::run_rules::invalid_selector;
    if deadline(frame).is_err() {
        return Some(crate::run_rules::validation_failure("deadline"));
    }
    if !matches!(
        frame.get("permissions").and_then(Value::as_str),
        Some("prompt_only" | "workspace_read" | "user_cli")
    ) {
        return Some(invalid("permissions"));
    }
    if frame.get("permissions").and_then(Value::as_str) == Some("user_cli") {
        if frame.get("workspace_trusted") != Some(&Value::Bool(true)) {
            return Some(Failure::new(
                "invalid_request",
                crate::run_rules::CONFIGURED_CONSENT,
            ));
        }
        if frame.get("approval_timeout_seconds").is_some_and(|x| {
            !x.as_f64()
                .is_some_and(|n| n.is_finite() && n > 0.0 && n <= 315360000.0)
        }) {
            return Some(Failure::new(
                "invalid_request",
                crate::run_rules::CONFIGURED_TIMEOUT,
            ));
        }
    }
    if persistent(frame).is_err() {
        return Some(invalid("session"));
    }
    if frame
        .get("resume_session_id")
        .is_some_and(|value| !value.as_str().is_some_and(crate::providers::is_session_id))
    {
        return Some(invalid("resume_session_id"));
    }
    if frame
        .get("answer_deltas")
        .is_some_and(|value| !value.is_boolean())
    {
        return Some(invalid("answer_deltas"));
    }
    if let Some(policy) = frame.get("approval_policy") {
        return crate::session::approval::check_policy(Some(policy), "run", "", "ask", "ephemeral")
            .err();
    }
    if let Some(timeout) = frame.get("approval_timeout_seconds")
        && frame.get("permissions").and_then(Value::as_str) != Some("user_cli")
    {
        return Some(
            if !timeout.as_f64().is_some_and(|x| x.is_finite() && x > 0.0) {
                Failure::new(
                    "invalid_request",
                    "Invalid approval_timeout_seconds. Expected a finite number of seconds above zero.",
                )
            } else {
                Failure::new(
                    "unsupported_setting",
                    "Run approval bounds require a configured manual route. Omit approval_timeout_seconds.",
                )
            },
        );
    }
    if frame.contains_key("resume_session_id") && persistent(frame) == Ok(false) {
        return Some(crate::run_rules::validation_failure("retention_pair"));
    }
    None
}

fn parse_run(frame: &Map<String, Value>) -> Inbound {
    let Some(RunIdentity { run_id, provider }) = identity(frame, "run_id") else {
        return Inbound::Invalid;
    };
    let scoped = frame.get("permissions").and_then(Value::as_str) == Some("user_cli")
        || frame.contains_key("approval_policy")
        || frame.contains_key("approval_timeout_seconds")
        || frame.contains_key("output_schema")
        || frame.contains_key("reports")
        || frame
            .get("answer_deltas")
            .is_some_and(|value| value != &Value::Bool(false));
    // Keep selector errors attributable until the operation applies stop precedence.
    // Placeholder selector values cannot reach launch when selector_failure is set.
    let parsed = (|| {
        Ok::<_, ()>(RunFrame {
            run_id: run_id.clone(),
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
            selection: ModelSelection::parse(frame)?,
            permissions: if scoped {
                frame
                    .get("permissions")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            } else {
                frame
                    .get("permissions")
                    .and_then(Value::as_str)
                    .ok_or(())?
                    .to_owned()
            },
            workspace_trusted: frame.get("workspace_trusted") == Some(&Value::Bool(true)),
            approval_timeout_seconds: frame
                .get("approval_timeout_seconds")
                .and_then(Value::as_f64),
            selector_failure: scoped
                .then(|| run_selector_failure(frame))
                .flatten()
                .map(Box::new),
            deadline_seconds: if scoped {
                deadline(frame).unwrap_or(120.0)
            } else {
                deadline(frame)?
            },
            executable: executable(frame.get("executable"))?,
            persistent: if scoped {
                persistent(frame).unwrap_or(false)
            } else {
                persistent(frame)?
            },
            resume_session_id: if scoped {
                frame
                    .get("resume_session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                string_if_present(frame, "resume_session_id")?
            },
            output_schema: raw_object(frame, "output_schema")?,
            reports: raw_object(frame, "reports")?,
            answer_deltas: frame
                .get("answer_deltas")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    })();
    match parsed {
        Ok(run) => Inbound::Run(run),
        Err(()) => Inbound::InvalidRun {
            run_id,
            provider,
            scoped,
        },
    }
}

/// Preserve even a non-object payload until static eligibility is checked.
/// A repeated member projects to null and makes the frame invalid.
fn raw_object(frame: &Map<String, Value>, key: &str) -> Result<Option<Box<RawValue>>, ()> {
    frame
        .get(key)
        .map(|value| {
            let raw = value.as_str().ok_or(())?;
            RawValue::from_string(raw.to_owned()).map_err(|_| ())
        })
        .transpose()
}

fn identity(frame: &Map<String, Value>, key: &str) -> Option<RunIdentity> {
    let id = frame.get(key)?.as_str()?.to_owned();
    let provider = Provider::parse(frame.get("provider")?.as_str()?)?;
    is_wire_id(&id).then_some(RunIdentity {
        run_id: id,
        provider,
    })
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
        let operation = match frame.get("operation") {
            None => None,
            Some(Value::String(value)) if matches!(value.as_str(), "run" | "interactive") => {
                Some(value.clone())
            }
            _ => return Err(()),
        };
        Ok(InventoryFrame {
            operation,
            include_usage,
            deadline_seconds,
            codex,
            claude,
        })
    })();
    parsed.map_or(Inbound::InvalidInventory, Inbound::Inventory)
}

/// Reads a JSON object and keeps only the named members.
///
/// Other members are skipped without being built, so an unknown field
/// with deep nesting or an out-of-range number cannot fail the frame.
struct Members<'a> {
    fields: &'static [Field],
    repeated: Option<&'a mut bool>,
    presence_only: bool,
}

struct Field {
    name: &'static str,
    projection: Projection,
}

enum Projection {
    Value,
    Object(&'static [Field]),
    Payload { unique: bool, format: PayloadFormat },
    Presence,
}

enum PayloadFormat {
    Decoded,
    Raw,
}

const fn plain(name: &'static str) -> Field {
    Field {
        name,
        projection: Projection::Value,
    }
}

const fn payload(name: &'static str) -> Field {
    Field {
        name,
        projection: Projection::Payload {
            unique: false,
            format: PayloadFormat::Decoded,
        },
    }
}

/// A unique exact opt-in object whose bytes reach its own validator.
const fn raw_payload(name: &'static str) -> Field {
    Field {
        name,
        projection: Projection::Payload {
            unique: true,
            format: PayloadFormat::Raw,
        },
    }
}

const fn consent(name: &'static str) -> Field {
    Field {
        name,
        projection: Projection::Payload {
            unique: true,
            format: PayloadFormat::Decoded,
        },
    }
}

impl<'de> DeserializeSeed<'de> for Members<'_> {
    type Value = Map<String, Value>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Members<'_> {
    type Value = Map<String, Value>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut access: A) -> Result<Self::Value, A::Error> {
        let mut members = Map::new();
        while let Some(key) = access.next_key::<String>()? {
            let Some(field) = self.fields.iter().find(|field| field.name == key) else {
                access.next_value::<IgnoredAny>()?;
                continue;
            };
            if let Some(repeated) = self.repeated.as_deref_mut()
                && members.contains_key(&key)
            {
                *repeated = true;
                access.next_value::<IgnoredAny>()?;
                continue;
            }
            if self.presence_only {
                access.next_value::<IgnoredAny>()?;
                members.insert(key, Value::Null);
                continue;
            }
            let value = match field.projection {
                Projection::Value => access.next_value()?,
                Projection::Object(inner) => Value::Object(access.next_value_seed(Members {
                    fields: inner,
                    repeated: None,
                    presence_only: false,
                })?),
                Projection::Payload { unique, ref format } => {
                    // Keep the command attributable when a value cannot be decoded. Null
                    // also prevents ambiguous permission or consent fields from being applied.
                    let raw: &RawValue = access.next_value()?;
                    if unique && members.contains_key(&key) {
                        Value::Null
                    } else {
                        match format {
                            PayloadFormat::Decoded => {
                                serde_json::from_str(raw.get()).unwrap_or(Value::Null)
                            }
                            PayloadFormat::Raw => crate::exact_json::raw_text(raw),
                        }
                    }
                }
                Projection::Presence => {
                    access.next_value::<IgnoredAny>()?;
                    Value::Null
                }
            };
            members.insert(key, value);
        }
        Ok(members)
    }
}

impl Members<'_> {
    fn read(self, text: &str) -> Option<Map<String, Value>> {
        let mut deserializer = serde_json::Deserializer::from_str(text);
        let members = self.deserialize(&mut deserializer).ok()?;
        deserializer.end().ok()?;
        Some(members)
    }
}

fn members(text: &str, fields: &'static [Field]) -> Option<Map<String, Value>> {
    Members {
        fields,
        repeated: None,
        presence_only: false,
    }
    .read(text)
}

const HEADER: &[Field] = &[plain("type"), plain("run_id"), plain("provider")];
const SESSION_IDENTITY: &[Field] = &[plain("session_ref"), plain("provider")];
const OPEN_SESSION: &[Field] = &[
    plain("cwd"),
    plain("permissions"),
    consent("workspace_trusted"),
    consent("approval_mode"),
    consent("acknowledge_unrestricted"),
    plain("model"),
    plain("effort"),
    consent("session"),
    plain("resume_session_id"),
    plain("title"),
    plain("startup_timeout_seconds"),
    plain("turn_deadline_seconds"),
    plain("idle_close_seconds"),
    plain("approval_timeout_seconds"),
    consent("approval_policy"),
    plain("executable"),
    plain("env_passthrough"),
    consent("trust_workspace"),
];
const TYPE_HEADER: &[Field] = &[payload("type")];
const COMMAND_ID: Field = payload("command_id");
const SEND: &[Field] = &[COMMAND_ID, payload("text")];
const SET_MODE: &[Field] = &[
    COMMAND_ID,
    payload("approval_mode"),
    payload("acknowledge_unrestricted"),
];
const SET_TITLE: &[Field] = &[COMMAND_ID, payload("title")];
const APPROVAL_REPLY: &[Field] = &[
    COMMAND_ID,
    payload("request_id"),
    Field {
        name: "review_id",
        projection: Projection::Presence,
    },
    payload("decision"),
    payload("message"),
    payload("answers"),
    payload("next_mode"),
];

fn parse_session_frame(text: &str) -> Inbound {
    // The frame type decides which fields can affect the operation.
    let mut repeated = false;
    let header = Members {
        fields: TYPE_HEADER,
        repeated: Some(&mut repeated),
        presence_only: false,
    };
    let Some(header) = header.read(text) else {
        return Inbound::Invalid;
    };
    let kind = header
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let fields = match kind {
        "cancel" if !repeated => return Inbound::Cancel,
        "send" => SEND,
        "set_mode" => SET_MODE,
        "set_title" => SET_TITLE,
        "approval_reply" => APPROVAL_REPLY,
        "interrupt" | "close" => &[COMMAND_ID],
        _ => return Inbound::Invalid,
    };
    let command = Members {
        fields,
        repeated: Some(&mut repeated),
        presence_only: false,
    };
    let Some(mut frame) = command.read(text) else {
        return Inbound::Invalid;
    };
    let Some(Value::String(id)) = frame.remove("command_id") else {
        return Inbound::Invalid;
    };
    if !is_wire_id(&id) {
        return Inbound::Invalid;
    }
    if repeated {
        frame.clear();
    } else {
        frame.insert("type".to_owned(), json!(kind));
    }
    Inbound::Command(id, frame)
}
const RUN: &[Field] = &[
    plain("type"),
    plain("run_id"),
    plain("provider"),
    plain("cwd"),
    plain("prompt"),
    plain("model"),
    plain("effort"),
    // A numeric decode failure must not discard the feature presence or identity.
    payload("permissions"),
    consent("workspace_trusted"),
    payload("deadline_seconds"),
    plain("executable"),
    payload("session"),
    payload("resume_session_id"),
    raw_payload("output_schema"),
    raw_payload("reports"),
    payload("answer_deltas"),
    payload("approval_policy"),
    payload("approval_timeout_seconds"),
];
/// Reject duplicate recognized keys before decoding can discard an earlier failure.
fn parse_run_frame(text: &str, header: Map<String, Value>) -> Inbound {
    let Some(RunIdentity { run_id, provider }) = identity(&header, "run_id") else {
        return Inbound::Invalid;
    };
    let mut repeated = false;
    let Some(presence) = (Members {
        fields: RUN,
        repeated: Some(&mut repeated),
        presence_only: true,
    })
    .read(text) else {
        return Inbound::Invalid;
    };
    if !repeated && let Some(frame) = members(text, RUN) {
        return parse_run(&frame);
    }
    Inbound::InvalidRun {
        run_id,
        provider,
        scoped: presence.contains_key("workspace_trusted")
            || presence.contains_key("approval_policy")
            || presence.contains_key("approval_timeout_seconds")
            || presence.contains_key("output_schema")
            || presence.contains_key("reports")
            || presence.contains_key("answer_deltas"),
    }
}

const INVENTORY: &[Field] = &[
    plain("type"),
    plain("include_usage"),
    plain("operation"),
    plain("deadline_seconds"),
    Field {
        name: "executables",
        projection: Projection::Object(&[plain("codex"), plain("claude")]),
    },
];

/// Parse one SDK frame. `first` selects which frame types are in order.
///
/// The frame type and run identity are read first, so a malformed request
/// member can still be attributed to its run.
pub fn parse_frame(line: &[u8], first: bool) -> Inbound {
    parse_operation_frame(line, first, false)
}

fn parse_operation_frame(line: &[u8], first: bool, session: bool) -> Inbound {
    let Ok(text) = std::str::from_utf8(line) else {
        return Inbound::Invalid;
    };
    if session {
        return parse_session_frame(text);
    }
    let Some(header) = members(text, HEADER) else {
        return Inbound::Invalid;
    };
    match (header.get("type").and_then(Value::as_str), first) {
        (Some("run"), true) => parse_run_frame(text, header),
        (Some("list_providers"), true) => members(text, INVENTORY)
            .map_or(Inbound::InvalidInventory, |frame| parse_inventory(&frame)),
        (Some("open_session"), true) => members(text, SESSION_IDENTITY)
            .and_then(|header| identity(&header, "session_ref"))
            .map_or(Inbound::Invalid, |id| {
                Inbound::OpenSession(id, members(text, OPEN_SESSION))
            }),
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
pub fn spawn_reader(
    sender: mpsc::Sender<Inbound>,
    close: watch::Sender<Option<String>>,
    stop: StopHandle,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let mut input = stdin.lock();
            read_frames(&mut input, sender, close, stop);
        })
        .map(drop)
}

/// Shared bounded parser for stdin and pipe-based transport tests.
pub(crate) fn read_frames(
    input: &mut impl BufRead,
    sender: mpsc::Sender<Inbound>,
    close: watch::Sender<Option<String>>,
    stop: StopHandle,
) {
    let mut first = true;
    let mut session = false;
    let mut configured = false;
    let mut overflow = false;
    loop {
        let frame = match read_line(input) {
            Ok(Some(line)) if session => parse_operation_frame(&line, false, true),
            Ok(Some(line)) => parse_frame(&line, first),
            Ok(None) => Inbound::Eof,
            Err(()) => Inbound::Invalid,
        };
        if session {
            if configured
                && matches!(&frame, Inbound::Command(_, command) if command.get("type").and_then(Value::as_str) != Some("approval_reply"))
            {
                stop.request(StopReason::Invalid);
                return;
            }
            let reason = match frame {
                Inbound::Cancel => Some(StopReason::Cancel),
                Inbound::Eof => Some(StopReason::Eof),
                Inbound::Invalid => Some(StopReason::Invalid),
                _ => None,
            };
            if let Some(reason) = reason {
                stop.request(reason);
                return;
            }
            if let Inbound::Command(id, command) = &frame
                && command.get("type").and_then(Value::as_str) == Some("close")
                && close.send_if_modified(|first| {
                    if first.is_some() {
                        return false;
                    }
                    *first = Some(id.clone());
                    true
                })
            {
                continue;
            }
            // This is the sole producer. The final slot is reserved
            // for the overflow marker, so neither write can block.
            if !overflow {
                overflow = sender.capacity() == 1;
                let queued = if overflow {
                    Inbound::SessionOverflow
                } else {
                    frame
                };
                if sender.try_send(queued).is_err() {
                    return;
                }
            }
            continue;
        }
        first = false;
        configured = matches!(&frame, Inbound::Run(request) if request.permissions == "user_cli");
        session |= matches!(frame, Inbound::OpenSession(..)) || configured;
        let last = matches!(
            frame,
            Inbound::Eof
                | Inbound::Invalid
                | Inbound::InvalidRun { .. }
                | Inbound::InvalidInventory
        );
        if sender.blocking_send(frame).is_err() || last {
            return;
        }
    }
}

/// A frame waiting for the writer.
enum Pending {
    Hello,
    Session(Value, SessionCapacity),
    Event(RunEvent),
}

pub(crate) enum RunEvent {
    Plain(EventKind, Option<String>),
    Report(TaskReport),
}

struct RunEventFrame<'a> {
    activity: Option<String>,
    kind: &'static str,
    provider: &'static str,
    report: Option<TaskReport>,
    run_id: &'a str,
    sequence: u64,
    text: Option<String>,
}

impl Serialize for RunEventFrame<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut frame = serializer.serialize_map(None)?;
        frame.serialize_entry("activity", &self.activity)?;
        frame.serialize_entry("kind", self.kind)?;
        frame.serialize_entry("provider", self.provider)?;
        if let Some(report) = &self.report {
            frame.serialize_entry("report", report)?;
        }
        frame.serialize_entry("run_id", self.run_id)?;
        frame.serialize_entry("sequence", &self.sequence)?;
        frame.serialize_entry("text", &self.text)?;
        frame.serialize_entry("type", "event")?;
        frame.end()
    }
}

impl RunEvent {
    fn frame(self, run: &RunIdentity, sequence: u64) -> RunEventFrame<'_> {
        let mut frame = RunEventFrame {
            activity: None,
            kind: "started",
            provider: run.provider.name(),
            report: None,
            run_id: &run.run_id,
            sequence,
            text: None,
        };
        match self {
            Self::Plain(kind, value) => {
                frame.kind = kind.name();
                match kind {
                    EventKind::Activity => frame.activity = value,
                    EventKind::AnswerDelta | EventKind::AnswerSnapshot => frame.text = value,
                    EventKind::Started => {}
                }
            }
            Self::Report(report) => {
                frame.kind = "report";
                frame.report = Some(report);
            }
        }
        frame
    }
}

pub(crate) struct RunResult {
    pub(crate) run_id: String,
    pub(crate) provider: &'static str,
    pub(crate) status: &'static str,
    pub(crate) text: Option<String>,
    pub(crate) error: Option<Value>,
    pub(crate) native_session_id: Option<String>,
    pub(crate) actual_model: Option<String>,
    pub(crate) usage: Option<Map<String, Value>>,
    // Keep exact decimals out of serde_json::Value through the final write.
    pub(crate) structured_output: Option<Box<RawValue>>,
}

impl Serialize for RunResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut result = serializer.serialize_map(None)?;
        result.serialize_entry("actual_model", &self.actual_model)?;
        result.serialize_entry("error", &self.error)?;
        result.serialize_entry("native_session_id", &self.native_session_id)?;
        result.serialize_entry("provider", self.provider)?;
        result.serialize_entry("run_id", &self.run_id)?;
        result.serialize_entry("status", self.status)?;
        if let Some(output) = &self.structured_output {
            result.serialize_entry("structured_output", output)?;
        }
        result.serialize_entry("text", &self.text)?;
        result.serialize_entry("usage", &self.usage)?;
        result.end()
    }
}

enum Finished {
    Run {
        result: Box<RunResult>,
        truncated: bool,
    },
    Other(Value),
}

impl Serialize for Finished {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Run { result, truncated } => {
                let mut frame = serializer.serialize_map(None)?;
                frame.serialize_entry("result", result)?;
                if *truncated {
                    frame.serialize_entry("truncated", truncated)?;
                }
                frame.serialize_entry("type", "finished")?;
                frame.end()
            }
            Self::Other(frame) => frame.serialize(serializer),
        }
    }
}

pub(crate) enum SessionCapacity {
    Event,
    Report,
    // At saturation one reserved slot carries the latest provider title.
    TitleUpdate,
    DrainEvent,
    Command(Arc<OwnedSemaphorePermit>),
    // The command's credit covers its confirmation until both frames are written.
    ConfirmedTitle(Arc<OwnedSemaphorePermit>),
    // The turn's terminal permit also covers its one start frame.
    TurnStart,
    TurnEnd(OwnedSemaphorePermit),
    ApprovalEnd(OwnedSemaphorePermit),
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Pending>,
    commands: VecDeque<Pending>,
    discard_at: Option<Instant>,
    counts: [u64; 2],
    notice: Option<Value>,
    session_events: usize,
    /// The newest snapshot that arrived while the queue was full.
    snapshot: Option<Pending>,
    finished: Option<Finished>,
    #[cfg(debug_assertions)]
    session_cleanup_complete: Option<bool>,
    truncated: bool,
    /// No `finished` will come; stop after the queued frames.
    closed: bool,
}

impl Queue {
    /// Frames the queue takes before it parks snapshots: one slot of the
    /// bound stays free for the parked snapshot.
    const OPEN: usize = WRITER_QUEUE - 1;

    fn full(&self) -> bool {
        self.frames.len() >= Self::OPEN || self.snapshot.is_some()
    }

    fn next(&mut self) -> Option<Pending> {
        if let Some(command) = self.commands.pop_front() {
            return Some(command);
        }
        if self.discard_at.is_some_and(|at| Instant::now() >= at) {
            self.discard_at = None;
            self.discard_after_grace();
        }
        let frame = self.frames.pop_front();
        if matches!(frame, Some(Pending::Session(_, SessionCapacity::Event))) {
            self.session_events -= 1;
        }
        if self.frames.len() < Self::OPEN
            && let Some(snapshot) = self.snapshot.take()
        {
            self.frames.push_back(snapshot);
        }
        frame.or_else(|| self.frames.pop_front()).or_else(|| {
            let index = self.counts.iter().position(|&count| count > 0)?;
            let mut frame = self.notice.as_ref()?.clone();
            let reason = ["events_discarded", "updates_dropped"][index];
            frame["data"] =
                json!({"reason": reason, "count": std::mem::take(&mut self.counts[index])});
            Some(Pending::Session(frame, SessionCapacity::Report))
        })
    }

    fn discard_after_grace(&mut self) {
        // A newer provider title may be in an ordinary slot behind the reserved one.
        // Keep its position relative to confirmed renames and other protected frames.
        let latest_title = self.frames.iter().rposition(|pending| {
            matches!(pending, Pending::Session(frame,
                SessionCapacity::Event | SessionCapacity::DrainEvent | SessionCapacity::TitleUpdate)
                if frame["kind"] == "title")
        });
        for (index, pending) in std::mem::take(&mut self.frames).into_iter().enumerate() {
            match pending {
                Pending::Session(frame, _) if Some(index) == latest_title => {
                    self.frames
                        .push_back(Pending::Session(frame, SessionCapacity::TitleUpdate));
                }
                Pending::Session(
                    frame,
                    SessionCapacity::Event
                    | SessionCapacity::Report
                    | SessionCapacity::DrainEvent
                    | SessionCapacity::TitleUpdate,
                ) => self.count(&frame, false),
                pending => self.frames.push_back(pending),
            }
        }
        self.session_events = 0;
    }

    fn count(&mut self, frame: &Value, updates: bool) {
        let index = usize::from(updates);
        self.counts[index] = self.counts[index].saturating_add(1);
        self.notice.get_or_insert_with(|| {
            json!({
                "type": "session_event", "kind": "notice", "turn_id": null,
                "session_ref": frame["session_ref"], "provider": frame["provider"]
            })
        });
    }
}

fn droppable(frame: &Value) -> bool {
    droppable_kind(frame["kind"].as_str().unwrap_or_default(), &frame["data"])
}

pub(crate) fn droppable_kind(kind: &str, data: &Value) -> bool {
    matches!(kind, "answer_delta" | "approval_review_started")
        || (kind == "tool_call" && data["status"] == "updated")
}

/// Run identity echoed in every event frame.
#[derive(Clone, Debug)]
pub struct RunIdentity {
    pub run_id: String,
    pub provider: Provider,
}

/// The bounded stdout writer.
///
/// It holds at most [`WRITER_QUEUE`] live frames. When full it drops further
/// `activity`, `report` and `answer_delta` frames, keeps the newest `answer_snapshot`
/// and always has room for `finished`, which then carries `truncated: true`.
/// Sequence numbers are assigned when a frame is written, so they stay
/// contiguous among the frames the SDK receives.
#[derive(Clone)]
pub struct Writer {
    shared: Arc<(Mutex<Queue>, Condvar)>,
    command_slots: Arc<Semaphore>,
    turn_slots: Arc<Semaphore>,
    approval_slots: Arc<Semaphore>,
    close_slot: Arc<Semaphore>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new((Mutex::new(Queue::default()), Condvar::new())),
            command_slots: Arc::new(Semaphore::new(WRITER_QUEUE)),
            turn_slots: Arc::new(Semaphore::new(1)),
            approval_slots: Arc::new(Semaphore::new(WRITER_QUEUE)),
            close_slot: Arc::new(Semaphore::new(1)),
        }
    }

    /// Reserve available control capacity before submitting an internal command.
    pub(crate) fn reserve_command_slot(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.command_slots).try_acquire_owned().unwrap()
    }

    #[cfg(test)]
    pub(crate) fn take_session_event(&self) -> Option<Value> {
        match self.shared.0.lock().unwrap().next()? {
            Pending::Session(frame, _) => Some(frame),
            _ => panic!("expected session event"),
        }
    }

    #[cfg(test)]
    pub(crate) fn take_event_for_one_turn_test(&self) -> Option<Value> {
        match self.shared.0.lock().unwrap().next()? {
            Pending::Event(RunEvent::Plain(kind, text)) => {
                Some(json!({"kind":kind.name(),"text":text}))
            }
            Pending::Session(frame, _) => Some(frame),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn take_finished_for_test(&self) -> Option<Value> {
        let frame = self.shared.0.lock().unwrap().finished.take()?;
        // Only the queue-inspection tests use this view. The wire can carry
        // exact numbers that this Value representation would round.
        Some(serde_json::from_slice(&serde_json::to_vec(&frame).unwrap()).unwrap())
    }

    /// Start the writer thread. The returned handle finishes when
    /// `finished` was written or stdout failed.
    pub fn start(
        identity: Arc<Mutex<Option<RunIdentity>>>,
    ) -> io::Result<(Self, std::thread::JoinHandle<()>)> {
        Self::start_sink(identity, || io::stdout().lock())
    }

    /// Run the real writer against a sink created on its output thread.
    pub(crate) fn start_sink<W: Write>(
        identity: Arc<Mutex<Option<RunIdentity>>>,
        sink: impl FnOnce() -> W + Send + 'static,
    ) -> io::Result<(Self, std::thread::JoinHandle<()>)> {
        let writer = Self::new();
        let shared = Arc::clone(&writer.shared);
        let command_slots = Arc::clone(&writer.command_slots);
        let thread = std::thread::Builder::new()
            .name("stdout".to_owned())
            .spawn(move || {
                write_frames(&mut sink(), &shared, &identity);
                command_slots.close();
            })?;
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
    pub(crate) fn event(&self, event: RunEvent) {
        self.with_queue(|queue| {
            if !queue.full() || matches!(event, RunEvent::Plain(EventKind::Started, _)) {
                queue.frames.push_back(Pending::Event(event));
            } else if matches!(event, RunEvent::Plain(EventKind::AnswerSnapshot, _)) {
                if queue.snapshot.replace(Pending::Event(event)).is_some() {
                    queue.truncated = true;
                }
            } else {
                queue.truncated = true;
            }
        });
    }

    /// Queue the run's `finished` frame. `truncated` is added on write.
    pub fn finish_run(&self, result: RunResult) {
        #[cfg(test)]
        let _ = crate::run_test_hooks::BEFORE_FINISHED.try_with(|check| check());
        self.with_queue(|queue| {
            queue.finished = Some(Finished::Run {
                result: Box::new(result),
                truncated: false,
            });
        });
    }

    /// Reserve a result slot before reading a command.
    pub(crate) async fn command_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.command_slots).acquire_owned().await.ok()
    }

    pub(crate) fn turn_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.turn_slots).try_acquire_owned().ok()
    }

    pub(crate) fn approval_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.approval_slots).try_acquire_owned().ok()
    }

    pub(crate) fn close_slot(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.close_slot)
            .try_acquire_owned()
            .expect("only the first close uses this slot")
    }

    pub(crate) fn session_event(&self, frame: Value, capacity: SessionCapacity) -> bool {
        let mut delivered = true;
        self.with_queue(|queue| {
            let capacity = match capacity {
                SessionCapacity::TitleUpdate if queue.session_events < WRITER_QUEUE => {
                    SessionCapacity::Event
                }
                capacity => capacity,
            };
            match capacity {
                SessionCapacity::Event if queue.session_events == WRITER_QUEUE => {
                    queue.count(&frame, droppable(&frame));
                    delivered = droppable(&frame);
                    return;
                }
                SessionCapacity::Event => queue.session_events += 1,
                SessionCapacity::Report => queue.frames.retain(|pending| {
                    !matches!(pending, Pending::Session(_, SessionCapacity::Report))
                }),
                SessionCapacity::TitleUpdate => {
                    let reserved = queue.frames.iter().position(|pending| {
                        matches!(pending, Pending::Session(_, SessionCapacity::TitleUpdate))
                    });
                    if let Some(index) = reserved
                        && let Some(Pending::Session(previous, _)) = queue.frames.remove(index)
                    {
                        queue.count(&previous, false);
                    }
                }
                SessionCapacity::Command(_) => {
                    queue.commands.push_back(Pending::Session(frame, capacity));
                    return;
                }
                _ => {}
            }
            queue.frames.push_back(Pending::Session(frame, capacity));
        });
        delivered
    }

    pub(crate) fn discard_session_events_after(&self, deadline: Instant) {
        self.with_queue(|queue| queue.discard_at = Some(deadline));
    }

    pub(crate) fn count_session_discard(&self, frame: &Value) {
        self.with_queue(|queue| queue.count(frame, droppable(frame)));
    }

    pub(crate) fn finish_session(&self, result: Value) {
        self.with_queue(|queue| {
            let frame = json!({ "type": "finished", "session": result });
            #[cfg(debug_assertions)]
            let frame = if let Some(complete) = queue.session_cleanup_complete {
                // Snapshot at publication. The held reader may see the frame
                // only after cleanup has completed.
                let mut frame = frame;
                frame["x_test_cleanup_complete"] = json!(complete);
                frame
            } else {
                frame
            };
            queue.finished = Some(Finished::Other(frame));
        });
    }

    #[cfg(debug_assertions)]
    pub(crate) fn observe_session_cleanup(&self, complete: bool) {
        self.with_queue(|queue| queue.session_cleanup_complete = Some(complete));
    }

    /// Stop after the queued frames without a `finished` frame.
    pub fn close(&self) {
        self.with_queue(|queue| queue.closed = true);
    }

    /// Queue the inventory's `finished` frame.
    pub fn finish_inventory(&self, providers: Vec<Value>) {
        self.with_queue(|queue| {
            queue.finished = Some(Finished::Other(
                json!({ "type": "finished", "providers": providers }),
            ));
        });
    }
}

fn hello() -> Value {
    json!({
        "type": "hello",
        "protocol": PROTOCOL,
        "core_version": env!("CARGO_PKG_VERSION"),
        "features": FEATURES,
    })
}

fn write_frames(
    output: &mut impl Write,
    shared: &(Mutex<Queue>, Condvar),
    identity: &Mutex<Option<RunIdentity>>,
) {
    let (lock, ready) = shared;
    let mut sequence = 0u64;
    #[cfg(debug_assertions)]
    let mut frame_gate = crate::hooks::get(crate::hooks::WRITER_GATE).map(std::path::PathBuf::from);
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
                    if let Finished::Run { truncated, .. } = &mut finished {
                        *truncated = queue.truncated;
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
        let mut reservation = None;
        let mut command_credit = None;
        let value = match (frame, last) {
            (Some(Pending::Hello), _) => hello(),
            (Some(Pending::Session(mut frame, capacity)), _) => {
                match capacity {
                    SessionCapacity::Command(permit) | SessionCapacity::ConfirmedTitle(permit) => {
                        command_credit = Some(permit);
                    }
                    SessionCapacity::TurnEnd(permit) => {
                        // The reader can send its next turn as soon as the
                        // newline reaches the pipe, before this write returns.
                        drop(permit);
                    }
                    SessionCapacity::ApprovalEnd(permit) => {
                        reservation = Some(permit);
                    }
                    _ => {}
                }
                sequence += 1;
                frame["sequence"] = json!(sequence);
                frame
            }
            (Some(Pending::Event(event)), _) => {
                let Some(run) = identity
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                else {
                    continue;
                };
                sequence += 1;
                // Serialize reports directly so exact decimal tokens never
                // pass through the floating-point Value representation.
                let frame = event.frame(&run, sequence);
                if write_line(output, &frame).is_err() {
                    return;
                }
                #[cfg(debug_assertions)]
                if !after_writer_start(frame.kind == "started", &mut frame_gate) {
                    return;
                }
                continue;
            }
            (None, Some(finished)) => {
                let _ = write_line(output, &finished);
                return;
            }
            (None, None) => continue,
        };
        // A closed or failed stdout ends the writer; cleanup never waits on it.
        if write_line(output, &value).is_err() {
            return;
        }
        drop(reservation);
        drop(command_credit);
        #[cfg(debug_assertions)]
        if !after_writer_start(value["kind"] == "turn_started", &mut frame_gate) {
            return;
        }
    }
}

#[cfg(debug_assertions)]
fn after_writer_start(started: bool, gate: &mut Option<std::path::PathBuf>) -> bool {
    !started
        || gate
            .take()
            .is_none_or(|directory| crate::hooks::writer_gate(&directory).is_ok())
}

fn write_line(output: &mut impl Write, frame: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(frame)?;
    line.push(b'\n');
    if line.len() > MAX_CORE_FRAME {
        return Err(io::Error::other("core frame over the cap"));
    }
    output.write_all(&line)?;
    output.flush()
}

/// A failed run result for a request the core rejected or stopped.
pub fn failed_result(run_id: &str, provider: Provider, failure: &Failure) -> RunResult {
    RunResult {
        run_id: run_id.to_owned(),
        provider: provider.name(),
        status: "failed",
        text: None,
        error: Some(failure.to_json()),
        native_session_id: None,
        actual_model: None,
        usage: None,
        structured_output: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exact_json::{Payload, ReadError};

    #[test]
    fn configured_consent_is_explicit_and_duplicate_aware() {
        let prefix = r#"{"type":"run","run_id":"configured","provider":"claude","cwd":"/synthetic","prompt":"Synthetic","permissions":"user_cli","deadline_seconds":5"#;
        for (consent, accepted) in [
            ("", false),
            (",\"workspace_trusted\":false", false),
            (",\"workspace_trusted\":null", false),
            (",\"workspace_trusted\":true", true),
        ] {
            let Inbound::Run(request) =
                parse_frame(format!("{prefix}{consent}}}").as_bytes(), true)
            else {
                panic!("attributable request");
            };
            assert_eq!(request.workspace_trusted, accepted);
            assert_eq!(request.selector_failure.is_none(), accepted);
        }
        assert!(matches!(
            parse_frame(
                format!("{prefix},\"workspace_trusted\":true,\"workspace_trusted\":true}}")
                    .as_bytes(),
                true
            ),
            Inbound::InvalidRun { .. }
        ));
    }

    #[test]
    fn raw_request_projection_retains_attribution_and_rejects_repeated_payloads() {
        const FIELDS: &[Field] = &[
            plain("type"),
            plain("run_id"),
            plain("provider"),
            raw_payload("output_schema"),
        ];
        let project = |body: &str| {
            members(
                &format!(r#"{{"type":"run","run_id":"job","provider":"claude",{body}}}"#),
                FIELDS,
            )
            .unwrap()
        };
        let captured =
            project(r#""output_schema":{"value":9007199254740993.0},"ignored":1e999,"ignored":2"#);
        assert_eq!(captured["output_schema"], r#"{"value":9007199254740993.0}"#);
        assert!(!captured.contains_key("ignored"));
        let nullable = project(r#""output_schema":null"#);
        assert_eq!(nullable["output_schema"], "null");
        let missing = project(r#""ignored":null"#);
        assert!(!missing.contains_key("output_schema"));

        let repeated = project(r#""output_schema":{},"\u006futput_schema":{}"#);
        assert_eq!(repeated["run_id"], "job");
        assert_eq!(repeated["provider"], "claude");
        assert!(repeated["output_schema"].is_null());

        let nested = project(r#""output_schema":{"x":1,"\u0078":2}"#);
        let raw = nested["output_schema"].as_str().unwrap();
        assert_eq!(
            Payload::read(raw.as_bytes(), 1024).err(),
            Some(ReadError::DuplicateMember)
        );
    }

    fn kinds(writer: &Writer) -> (Vec<&'static str>, bool) {
        let (lock, _) = &*writer.shared;
        let mut queue = lock.lock().unwrap();
        let mut kinds = Vec::new();
        while let Some(frame) = queue.next() {
            kinds.push(match frame {
                Pending::Hello => "hello",
                Pending::Event(RunEvent::Plain(kind, _)) => kind.name(),
                Pending::Event(RunEvent::Report(_)) => "report",
                Pending::Session(..) => "session_event",
            });
        }
        (kinds, queue.truncated)
    }

    fn idle_writer() -> Writer {
        Writer::new()
    }

    #[test]
    fn session_queue_policy_matches_the_wire_contract() {
        let runner: Value =
            serde_json::from_str(include_str!("../../../../protocol/conformance/runner.json"))
                .unwrap();
        assert_eq!(
            runner["close_grace_seconds"].as_f64(),
            Some(crate::session::CLOSE_GRACE.as_secs_f64())
        );
        let schema: Value = serde_json::from_str(include_str!(
            "../../../../protocol/schema/session-event.schema.json"
        ))
        .unwrap();
        let statuses = [
            Value::Null,
            json!("updated"),
            json!("started"),
            json!("completed"),
            json!("declined"),
            json!("failed"),
        ];
        for kind in schema["properties"]["kind"]["enum"].as_array().unwrap() {
            for status in &statuses {
                let allowed = schema["x-droppable"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| {
                        &entry["kind"] == kind
                            && (entry["status"].is_null() || &entry["status"] == status)
                    });
                assert_eq!(
                    droppable_kind(kind.as_str().unwrap(), &json!({"status":status})),
                    allowed
                );
            }
        }
    }

    #[test]
    fn provider_titles_use_ordinary_slots_before_replacing_reserved_updates() {
        let writer = idle_writer();
        let title = |name| json!({"kind":"title","data":{"title":name}});
        for name in ["first", "second"] {
            assert!(writer.session_event(title(name), SessionCapacity::TitleUpdate));
        }
        for _ in 2..WRITER_QUEUE {
            assert!(writer.session_event(Value::Null, SessionCapacity::Event));
        }
        for name in ["superseded", "latest"] {
            assert!(writer.session_event(title(name), SessionCapacity::TitleUpdate));
        }
        assert_eq!(writer.take_session_event(), Some(title("first")));
        assert_eq!(writer.take_session_event(), Some(title("second")));
        for _ in 2..WRITER_QUEUE {
            assert_eq!(writer.take_session_event(), Some(Value::Null));
        }
        assert_eq!(writer.take_session_event(), Some(title("latest")));
        let notice = writer.take_session_event().unwrap();
        assert_eq!(
            notice["data"],
            json!({"reason":"events_discarded","count":1})
        );
        assert!(writer.take_session_event().is_none());
    }

    #[test]
    fn close_cutoff_keeps_the_latest_provider_title_in_event_order() {
        let writer = idle_writer();
        let title = |name| json!({"kind":"title","data":{"title":name}});
        for _ in 0..WRITER_QUEUE {
            assert!(writer.session_event(Value::Null, SessionCapacity::Event));
        }
        assert!(writer.session_event(title("older"), SessionCapacity::TitleUpdate));
        assert_eq!(writer.take_session_event(), Some(Value::Null));

        let credit = Arc::new(writer.reserve_command_slot());
        let confirmed = title("confirmed");
        let receipt = json!({"kind":"command_result","data":{"command_id":"rename","outcome":"accepted","error":null}});
        assert!(writer.session_event(
            confirmed.clone(),
            SessionCapacity::ConfirmedTitle(Arc::clone(&credit))
        ));
        assert!(writer.session_event(title("latest"), SessionCapacity::TitleUpdate));
        assert!(writer.session_event(receipt.clone(), SessionCapacity::Command(credit)));

        writer.discard_session_events_after(Instant::now());
        assert_eq!(writer.take_session_event(), Some(receipt));
        assert_eq!(writer.take_session_event(), Some(confirmed));
        assert_eq!(writer.take_session_event(), Some(title("latest")));
        let notice = writer.take_session_event().unwrap();
        assert_eq!(
            notice["data"],
            json!({"reason":"events_discarded","count":WRITER_QUEUE})
        );
        assert!(writer.take_session_event().is_none());
    }

    #[test]
    fn close_counts_protected_and_progress_discards_together() {
        let writer = idle_writer();
        for kind in ["answer_delta", "answer_snapshot", "answer_delta"] {
            writer.session_event(json!({"kind":kind}), SessionCapacity::Event);
        }
        writer.discard_session_events_after(Instant::now());
        let notice = writer.take_session_event().unwrap();
        assert_eq!(
            notice["data"],
            json!({"reason":"events_discarded","count":3})
        );
        assert!(writer.take_session_event().is_none());
    }

    #[test]
    fn writing_turn_finished_allows_an_immediate_follow_up() {
        struct FollowUpOnWrite<'a> {
            writer: &'a Writer,
            next_turn: Option<OwnedSemaphorePermit>,
        }

        impl Write for FollowUpOnWrite<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert!(bytes.ends_with(b"\n"));
                let frame: Value = serde_json::from_slice(bytes).unwrap();
                assert_eq!(frame["kind"], "turn_finished");
                // The reader can submit the next turn before this write returns.
                self.next_turn = self.writer.turn_slot();
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let writer = idle_writer();
        let terminal = writer.turn_slot().unwrap();
        assert!(writer.session_event(
            json!({"kind":"turn_finished"}),
            SessionCapacity::TurnEnd(terminal),
        ));
        assert!(writer.turn_slot().is_none());
        writer.close();
        let mut output = FollowUpOnWrite {
            writer: &writer,
            next_turn: None,
        };
        write_frames(&mut output, &writer.shared, &Mutex::new(None));
        assert!(
            output.next_turn.is_some(),
            "the follow-up could not reserve its turn"
        );
    }

    #[tokio::test]
    async fn protected_session_frames_have_independent_capacity() {
        let writer = idle_writer();
        let terminal = writer.turn_slot().unwrap();
        for _ in 0..WRITER_QUEUE {
            assert!(writer.session_event(Value::Null, SessionCapacity::Event));
            let result = writer.command_slot().await.unwrap();
            assert!(writer.session_event(Value::Null, SessionCapacity::Command(result.into())));
        }
        assert!(!writer.session_event(Value::Null, SessionCapacity::Event));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), writer.command_slot())
                .await
                .is_err()
        );
        assert!(writer.session_event(Value::Null, SessionCapacity::TurnEnd(terminal)));
        assert_eq!(kinds(&writer).0.len(), WRITER_QUEUE * 2 + 2);
        assert!(writer.command_slot().await.is_some());
        assert_eq!(writer.turn_slots.available_permits(), 1);
    }

    #[test]
    fn close_ignores_extensions_owned_by_other_command_variants() {
        let close = br#"{"type":"close","command_id":"c1","text":1e999,"text":0,"approval_mode":1e999,"provider":1e999}"#;
        let Inbound::Command(id, frame) = parse_operation_frame(close, false, true) else {
            panic!("close was refused");
        };
        assert_eq!(id, "c1");
        assert_eq!(Value::Object(frame), json!({"type":"close"}));
    }

    #[test]
    fn repeated_command_members_keep_the_first_id_and_no_dispatchable_kind() {
        for raw in [
            r#"{"type":"interrupt","command_id":"c1","command_id":"c2"}"#,
            r#"{"type":"close","command_id":"c1","\u0074ype":"cancel"}"#,
        ] {
            let Inbound::Command(id, frame) = parse_operation_frame(raw.as_bytes(), false, true)
            else {
                panic!("command was not attributable: {raw}");
            };
            assert_eq!(id, "c1", "{raw}");
            assert!(frame.is_empty(), "{frame:?}");
        }
    }

    #[test]
    fn out_of_order_frame_type_cannot_be_attributed_as_a_command() {
        let raw = br#"{"type":"open_session","command_id":"extension","command_id":"repeated"}"#;
        assert!(matches!(
            parse_operation_frame(raw, false, true),
            Inbound::Invalid
        ));
    }

    #[test]
    fn overflow_drops_live_updates_and_keeps_the_newest_snapshot() {
        let writer = idle_writer();
        for _ in 0..WRITER_QUEUE {
            writer.event(RunEvent::Plain(
                EventKind::Activity,
                Some("turn_started".to_owned()),
            ));
        }
        for (kind, text) in [
            (EventKind::AnswerDelta, "lost"),
            (EventKind::AnswerSnapshot, "old"),
            (EventKind::AnswerSnapshot, "new"),
        ] {
            writer.event(RunEvent::Plain(kind, Some(text.to_owned())));
        }
        {
            let (lock, _) = &*writer.shared;
            let queue = lock.lock().unwrap();
            assert_eq!(
                queue.frames.len() + usize::from(queue.snapshot.is_some()),
                WRITER_QUEUE
            );
        }
        let (kinds, truncated) = kinds(&writer);
        assert!(truncated);
        assert_eq!(kinds.len(), WRITER_QUEUE);
        assert_eq!(kinds.last(), Some(&"answer_snapshot"));
    }

    #[test]
    fn unknown_members_are_skipped_without_parsing_them() {
        let deep = "[".repeat(100_000) + &"]".repeat(100_000);
        let run = format!(
            r#"{{"type":"run","run_id":"r1","provider":"codex","cwd":"/w","prompt":"Hi","permissions":"prompt_only","deadline_seconds":1,"deep":{deep},"huge":1e1000}}"#
        );
        assert!(matches!(parse_frame(run.as_bytes(), true), Inbound::Run(_)));
        let inventory = format!(
            r#"{{"type":"list_providers","include_usage":false,"deadline_seconds":1,"deep":{deep},"huge":-1e1000}}"#
        );
        assert!(matches!(
            parse_frame(inventory.as_bytes(), true),
            Inbound::Inventory(_)
        ));
        let nested = format!(
            r#"{{"type":"list_providers","include_usage":false,"deadline_seconds":1,"executables":{{"codex":["/bin/codex"],"other":1e1000,"deep":{deep}}}}}"#
        );
        match parse_frame(nested.as_bytes(), true) {
            Inbound::Inventory(inventory) => {
                assert_eq!(inventory.codex, Some(vec!["/bin/codex".to_owned()]));
                assert_eq!(inventory.claude, None);
            }
            other => panic!("expected an inventory, got {other:?}"),
        }
        let cancel = format!(r#"{{"type":"cancel","deep":{deep}}}"#);
        assert!(matches!(
            parse_frame(cancel.as_bytes(), false),
            Inbound::Cancel
        ));
        // A malformed known member still names its run.
        let bad = r#"{"type":"run","run_id":"r1","provider":"codex","cwd":"/w","prompt":"Hi","permissions":"prompt_only","deadline_seconds":1e1000}"#;
        assert!(matches!(
            parse_frame(bad.as_bytes(), true),
            Inbound::InvalidRun { .. }
        ));
        let broken = r#"{"type":"run","run_id":"r1","provider":"codex","deep":[}"#;
        assert!(matches!(
            parse_frame(broken.as_bytes(), true),
            Inbound::Invalid
        ));
    }

    #[test]
    fn overflowing_run_selectors_remain_attributable() {
        for (parameter, message) in [
            (
                "deadline_seconds",
                "The deadline must be a finite number of seconds above zero.",
            ),
            (
                "permissions",
                "Invalid permissions. Expected prompt_only, workspace_read or user_cli.",
            ),
            (
                "session",
                "Invalid session. Expected ephemeral or persistent.",
            ),
            (
                "resume_session_id",
                "Invalid resume_session_id. Expected a lowercase UUID.",
            ),
        ] {
            let mut frame = json!({"type":"run", "run_id":"r1", "provider":"claude", "cwd":"/w",
                "prompt":"Synthetic.", "permissions":"prompt_only", "deadline_seconds":1,
                "output_schema":{}, "reports":{}});
            frame[parameter] = json!("overflow-selector");
            let raw = frame.to_string().replace("\"overflow-selector\"", "1e1000");
            let Inbound::Run(request) = parse_frame(raw.as_bytes(), true) else {
                panic!("a selector decode failure lost attribution: {parameter}");
            };
            let failure = request.selector_failure.unwrap();
            assert_eq!(failure.code, "invalid_request");
            assert_eq!(failure.message, message);
        }
    }

    #[test]
    fn repeated_run_fields_precede_selector_and_mode_validation() {
        for (parameter, value) in [
            ("deadline_seconds", "20"),
            ("permissions", "\"prompt_only\""),
            ("session", "\"persistent\""),
            (
                "resume_session_id",
                "\"00000000-0000-0000-0000-000000000000\"",
            ),
            ("cwd", "\"/w\""),
            ("prompt", "\"Synthetic.\""),
            ("model", "\"synthetic\""),
            ("effort", "\"low\""),
            ("executable", "[\"/absent-synthetic-cli\"]"),
            ("output_schema", "{}"),
            ("reports", "{}"),
        ] {
            for (first, last) in [("1e1000", value), (value, "1e1000"), (value, value)] {
                for features_first in [true, false] {
                    let mut frame = json!({"type":"run", "run_id":"r1", "provider":"claude", "cwd":"/w",
                        "prompt":"Synthetic.", "permissions":"prompt_only", "deadline_seconds":20,
                        "output_schema":{}, "reports":{}});
                    frame.as_object_mut().unwrap().remove(parameter);
                    let text = frame.to_string();
                    let body = &text[1..text.len() - 1];
                    let duplicate = format!("\"{parameter}\":{first},\"{parameter}\":{last}");
                    let raw = if features_first {
                        format!("{{{body},{duplicate}}}")
                    } else {
                        format!("{{{duplicate},{body}}}")
                    };
                    assert!(
                        matches!(
                            parse_frame(raw.as_bytes(), true),
                            Inbound::InvalidRun { scoped: true, .. }
                        ),
                        "{raw}"
                    );
                }
            }
        }
        for duplicate in [
            r#""deadline_seconds":1e1000,"deadl\u0069ne_seconds":20"#,
            r#""deadline_seconds":1e1000,"deadline_seconds":20,"deadline_seconds":30"#,
            r#""deadline_seconds":0,"deadline_seconds":20"#,
        ] {
            let raw = format!(
                r#"{{"type":"run","run_id":"r1","provider":"claude","cwd":"/w","prompt":"Synthetic.",{duplicate},"permissions":"prompt_only","output_schema":{{}},"reports":{{}}}}"#
            );
            let Inbound::InvalidRun {
                scoped,
                run_id,
                provider,
            } = parse_frame(raw.as_bytes(), true)
            else {
                panic!("a duplicate field escaped frame validation");
            };
            assert!(scoped);
            let failure = Failure::invalid_frame();
            assert_eq!(failure.code, "invalid_request");
            assert_eq!(failure.message, "The SDK sent an invalid protocol frame.");
            assert_eq!(
                failed_result(&run_id, provider, &failure).error.unwrap()["message"],
                failure.message
            );
        }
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

    #[test]
    fn outbound_frame_cap_counts_the_newline_before_writing() {
        let mut sink = Vec::new();
        let mut text = "x".repeat(MAX_CORE_FRAME - 3);
        write_line(&mut sink, &text).unwrap();
        assert_eq!(sink.len(), MAX_CORE_FRAME);
        assert_eq!(sink.last(), Some(&b'\n'));
        sink.clear();
        text.push('x');
        assert!(write_line(&mut sink, &text).is_err());
        assert!(sink.is_empty());
    }
}
