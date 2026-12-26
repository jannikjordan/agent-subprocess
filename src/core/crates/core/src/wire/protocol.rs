//! Wire protocol v1: frame reading and validation, and the bounded writer.
//!
//! The stdin reader and the stdout writer run on their own threads, so
//! cancellation, deadlines and cleanup never wait on a stalled pipe.

use crate::base::failure::Failure;
use crate::system::process::{StopHandle, StopReason};
use crate::providers::{EventKind, Provider};
use crate::run::reports::TaskReport;
use crate::rules::tool_inventory::ToolInventory;
use crate::rules::run_rules::{EVENT_WINDOW_BYTES, EVENT_WINDOW_FRAMES, RECEIPT_BYTES, TITLE_PERMITS};
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::time::Instant;

use crate::run::run_usage::{RUN_USAGE, RunUsage};

pub const PROTOCOL: u32 = 1;
/// The opt-in request features this core implements on the wire, sent in
/// `hello`. An SDK sends an opt-in field only when its feature is listed.
pub const FEATURES: &[&str] = &[
    "auth",
    "claude_gui_auth",
    "operation_facts_v1",
    "install_cli",
    "cli_update",
    "windows_install",
    "run_user_cli",
    RUN_USAGE,
    crate::run::run_usage::TURN_USAGE,
    crate::rules::turn_limit::FEATURE,
    crate::rules::usage_headroom::FEATURE,
    crate::run::image_input::FEATURE,
    "session",
    "interactive",
    "interactive_event_credit",
    "interactive_permission_modes",
    "interactive_ephemeral",
    "interactive_app_tools",
    "agent_approvals",
    crate::providers::claude_session::app_tools::MULTI_SERVER,
    crate::providers::claude_session::app_tools::SYSTEM_PROMPT,
    crate::rules::evidence::OUTPUT_SCHEMA,
    crate::rules::evidence::REPORTS,
    crate::rules::evidence::ANSWER_DELTAS,
    "workspace_trust",
    "approval_policy",
    "native_tools",
    "image_generation",
    "tool_inventory",
    "app_tools",
    crate::account::auth::AUTH_SOURCE,
    crate::rules::model_catalog::FEATURE,
    crate::rules::model_catalog::ALIASES,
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
    pub(crate) model_family: Option<String>,
    pub permissions: String,
    pub(crate) event_window: Option<Value>,
    pub(crate) workspace_trusted: bool,
    pub(crate) approval_timeout_seconds: Option<f64>,
    pub(crate) approval_policy: Option<String>,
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
    pub(crate) run_usage: bool,
    pub(crate) max_turns: Option<i32>,
    pub(crate) usage_guard: Option<crate::rules::usage_headroom::Guard>,
    pub(crate) images: Vec<crate::run::image_input::Image>,
    pub(crate) inventory_events: bool,
    pub(crate) app_tools: Option<crate::providers::claude_session::app_tools::Config>,
    pub(crate) native_web_search: bool,
    /// Where an image generation run publishes its files.
    pub(crate) artifact_dir: Option<String>,
}

impl RunFrame {
    pub(crate) fn uses_native_tools(&self) -> bool {
        self.native_web_search || self.artifact_dir.is_some()
    }
}

/// A validated `list_providers` frame.
#[derive(Debug)]
pub struct InventoryFrame {
    pub operation_facts_v1: bool,
    pub windows_install: bool,
    pub operation: Option<String>,
    pub include_usage: bool,
    pub include_models: bool,
    pub deadline_seconds: f64,
    pub codex: Option<Vec<String>>,
    pub claude: Option<Vec<String>>,
}

/// What the stdin reader saw.
#[derive(Debug)]
pub enum Inbound {
    Run(RunFrame),
    Inventory(InventoryFrame),
    Auth(
        crate::account::host_auth::Identity,
        Option<crate::account::host_auth::Request>,
    ),
    WorkspaceTrust(RunIdentity, Option<crate::account::trust::Request>),
    InstallCli(RunIdentity, Option<crate::install::host_install::Request>),
    CliUpdate(RunIdentity, Option<crate::install::host_install::update::Request>),
    OpenSession(RunIdentity, Option<Map<String, Value>>),
    /// An empty map carries a rejected frame with a usable command ID.
    Command(String, Map<String, Value>),
    SessionOverflow,
    EventCredit(String, u64),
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

pub(crate) fn deadline(frame: &Map<String, Value>) -> Result<f64, ()> {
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

/// Older SDKs request a supervised app tools run with this member. Unknown
/// members are ignored, so it has to stay known to be refused.
pub(crate) const REMOVED_ATTESTATION: &str = "host_policy_attested";

/// Validate only the selection, before any opt-in payload is compiled.
fn run_selector_failure(frame: &Map<String, Value>) -> Option<Failure> {
    let invalid = crate::rules::run_rules::invalid_selector;
    if deadline(frame).is_err() {
        return Some(crate::rules::run_rules::validation_failure("deadline"));
    }
    if frame.contains_key(REMOVED_ATTESTATION) {
        return Some(Failure::new(
            "unsupported_setting",
            "This core no longer runs app tools under an attested supervisor. Update the SDK.",
        ));
    }
    if frame.get("permissions").and_then(Value::as_str) == Some("app_tools")
        || frame.contains_key("app_tools")
        || frame.contains_key("system_prompt")
    {
        return crate::providers::claude_session::app_tools::config(frame).err();
    }
    if !matches!(
        frame.get("permissions").and_then(Value::as_str),
        Some("prompt_only" | "workspace_read" | "user_cli")
    ) {
        return Some(invalid("permissions"));
    }
    if frame.contains_key(crate::rules::turn_limit::FEATURE)
        && frame.get("workspace_trusted").is_some_and(|value| !value.is_boolean())
    {
        return Some(Failure::new("invalid_request", "Invalid workspace_trusted. Expected a boolean."));
    }
    let native_tool_failure = crate::rules::run_rules::native_tool_failure(
        frame.get("native_tools"),
        frame.get("artifact_dir"),
        frame
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        frame
            .get("permissions")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        if frame.contains_key("resume_session_id") {
            "resume"
        } else {
            frame
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or("ephemeral")
        },
        frame.contains_key("output_schema")
            || frame.contains_key("reports")
            || frame.get("answer_deltas") == Some(&Value::Bool(true)),
    );
    if native_tool_failure.as_ref().is_some_and(|failure| failure.code == "invalid_request") {
        return native_tool_failure;
    }
    if frame.get("permissions").and_then(Value::as_str) == Some("user_cli") {
        if frame.get("workspace_trusted") != Some(&Value::Bool(true)) {
            return Some(Failure::new(
                "invalid_request",
                crate::rules::run_rules::CONFIGURED_CONSENT,
            ));
        }
        if frame.get("approval_timeout_seconds").is_some_and(|x| {
            !x.as_f64()
                .is_some_and(|n| n.is_finite() && n > 0.0 && n <= 315360000.0)
        }) {
            return Some(Failure::new(
                "invalid_request",
                crate::rules::run_rules::CONFIGURED_TIMEOUT,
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
    let approval_failure = if let Some(policy) = frame.get("approval_policy") {
        let provider = frame
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let retention = if frame.contains_key("resume_session_id") {
            "resume"
        } else if persistent(frame) == Ok(true) {
            "persistent"
        } else {
            "ephemeral"
        };
        crate::session::approval::check_policy(Some(policy), "run", provider, "ask", retention)
            .err()
            .or_else(|| {
                (frame.get("permissions").and_then(Value::as_str) != Some("user_cli")).then(|| {
                    Failure::new("unsupported_setting", crate::rules::run_rules::CONFIGURED_POLICY_ROUTE)
                })
            })
    } else {
        None
    };
    if approval_failure.as_ref().is_some_and(|failure| failure.code == "invalid_request") {
        return approval_failure;
    }
    let bounds_failure = if let Some(timeout) = frame.get("approval_timeout_seconds")
        && frame.get("permissions").and_then(Value::as_str) != Some("user_cli")
    {
        if !timeout.as_f64().is_some_and(|x| x.is_finite() && x > 0.0) {
            return Some(Failure::new(
                "invalid_request",
                "Invalid approval_timeout_seconds. Expected a finite number of seconds above zero.",
            ));
        }
        Some(Failure::new(
            "unsupported_setting",
            "Run approval bounds require a configured manual route. Omit approval_timeout_seconds.",
        ))
    } else {
        None
    };
    if frame.contains_key("resume_session_id") && persistent(frame) == Ok(false) {
        return Some(crate::rules::run_rules::validation_failure("retention_pair"));
    }
    native_tool_failure.or(approval_failure).or(bounds_failure)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FamilySelector {
    family: String,
}

fn family_selection(frame: &Map<String, Value>, provider: Provider) -> Result<Option<String>, ()> {
    let Some(value) = raw_object(frame, "model_selector")? else {
        return Ok(None);
    };
    if provider != Provider::Codex || frame.contains_key("model") {
        return Err(());
    }
    let selector: FamilySelector = serde_json::from_str(value.get()).map_err(|_| ())?;
    crate::rules::model_catalog::family_token(&selector.family).then_some(Some(selector.family)).ok_or(())
}

fn parse_run(frame: &Map<String, Value>) -> Inbound {
    let Some(RunIdentity { run_id, provider }) = identity(frame, "run_id") else {
        return Inbound::Invalid;
    };
    let scoped = matches!(frame.get("permissions").and_then(Value::as_str), Some("user_cli" | "app_tools"))
        || frame.contains_key("app_tools")
        || frame.contains_key("system_prompt")
        || frame.contains_key(REMOVED_ATTESTATION)
        || frame.contains_key(crate::rules::turn_limit::FEATURE)
        || frame
            .get("native_tools")
            .is_some_and(|tools| !tools.as_array().is_some_and(Vec::is_empty))
        || frame.contains_key("artifact_dir")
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
            model_family: family_selection(frame, provider)?,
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
            event_window: frame.get("event_window").cloned(),
            workspace_trusted: frame.get("workspace_trusted") == Some(&Value::Bool(true)),
            approval_policy: frame
                .get("approval_policy")
                .and_then(Value::as_str)
                .map(str::to_owned),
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
            inventory_events: match frame.get("tool_inventory") {
                None => false,
                Some(Value::Bool(true)) => true,
                _ => return Err(()),
            },
            app_tools: crate::providers::claude_session::app_tools::config(frame).ok().flatten(),
            run_usage: match frame.get(RUN_USAGE) {
                None => false,
                Some(Value::Bool(true)) => true,
                _ => return Err(()),
            },
            max_turns: frame.get(crate::rules::turn_limit::FEATURE).map(|value| {
                value.as_str().and_then(crate::base::exact_json::Decimal::read)
                    .and_then(crate::base::exact_json::Decimal::as_i64)
                    .and_then(|turns| i32::try_from(turns).ok())
                    .filter(|&turns| turns > 0).ok_or(())
            }).transpose()?,
            usage_guard: crate::rules::usage_headroom::Guard::parse(frame.get("max_used_percent"), frame.get("on_unavailable"))?,
            images: crate::run::image_input::parse(frame.get("images"))?,
            native_web_search: frame
                .get("native_tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| tools.iter().any(|tool| tool == "web_search")),
            artifact_dir: frame
                .get("artifact_dir")
                .and_then(Value::as_str)
                .map(str::to_owned),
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
            Some(Value::String(value))
                if matches!(value.as_str(), "run" | "interactive" | "auth") =>
            {
                Some(value.clone())
            }
            _ => return Err(()),
        };
        let include_models = match frame.get("include_models") {
            None => false,
            Some(value) => value.as_bool().ok_or(())? && matches!(operation.as_deref(), None | Some("run")),
        };
        let operation = if include_models && operation.is_none() { Some("run".into()) } else { operation };
        let auth_opt_in = |name| match frame.get(name) {
            None | Some(Value::Bool(false)) => Ok(false),
            Some(Value::Bool(true)) if operation.as_deref() == Some("auth") => Ok(true),
            _ => Err(()),
        };
        let operation_facts_v1 = auth_opt_in("operation_facts_v1")?;
        let windows_install = auth_opt_in("windows_install")?;
        Ok(InventoryFrame {
            operation_facts_v1,
            windows_install,
            operation,
            include_usage,
            include_models,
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
    StrictObject(&'static [Field]),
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
            if matches!(field.projection, Projection::StrictObject(_)) && members.contains_key(&key)
            {
                return Err(serde::de::Error::custom("repeated event window"));
            }
            let value = match field.projection {
                Projection::StrictObject(inner) => {
                    let mut repeated = false;
                    let object = access.next_value_seed(Members {
                        fields: inner,
                        repeated: Some(&mut repeated),
                        presence_only: false,
                    })?;
                    if repeated {
                        return Err(serde::de::Error::custom("repeated window member"));
                    }
                    Value::Object(object)
                }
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
                            PayloadFormat::Raw => crate::base::exact_json::raw_text(raw),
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

const AUTH_IDENTITY: &[Field] = &[
    plain("type"),
    plain("auth_id"),
    plain("provider"),
    plain("action"),
];
const HEADER: &[Field] = &[plain("type"), plain("run_id"), plain("provider")];
const TRUST_IDENTITY: &[Field] = &[plain("operation_id"), plain("provider")];
const SESSION_IDENTITY: &[Field] = &[plain("session_ref"), plain("provider")];
const WINDOW: &[Field] = &[plain("frames"), plain("bytes")];
const OPEN_SESSION: &[Field] = &[
    Field {
        name: "event_window",
        projection: Projection::StrictObject(WINDOW),
    },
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
    consent("agent_approvals"),
    payload("native_tools"),
    raw_payload("app_tools"),
    consent("system_prompt"),
    payload(REMOVED_ATTESTATION),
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
    if kind == "event_credit" {
        const FIELDS: &[Field] = &[plain("type"), plain("session_ref"), plain("through")];
        let mut repeated = false;
        return (Members {
            fields: FIELDS,
            repeated: Some(&mut repeated),
            presence_only: false,
        })
        .read(text)
        .filter(|_| !repeated)
        .and_then(|frame| {
            let id = frame.get("session_ref")?.as_str()?;
            let through = frame.get("through")?.as_u64()?;
            (is_wire_id(id) && through > 0).then(|| Inbound::EventCredit(id.to_owned(), through))
        })
        .unwrap_or(Inbound::Invalid);
    }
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
    Field {
        name: "event_window",
        projection: Projection::StrictObject(WINDOW),
    },
    plain("type"),
    plain("run_id"),
    plain("provider"),
    plain("cwd"),
    plain("prompt"),
    plain("model"),
    raw_payload("model_selector"),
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
    payload(RUN_USAGE),
    raw_payload(crate::rules::turn_limit::FEATURE),
    raw_payload("max_used_percent"),
    consent("on_unavailable"),
    raw_payload("images"),
    payload("native_tools"),
    payload("tool_inventory"),
    raw_payload("app_tools"),
    consent("system_prompt"),
    payload(REMOVED_ATTESTATION),
    payload("approval_mode"),
    payload("acknowledge_unrestricted"),
    payload("env_passthrough"),
    payload("trust_workspace"),
    payload("artifact_dir"),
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
        scoped: presence.contains_key("app_tools")
            || presence.contains_key("system_prompt")
            || presence.contains_key(REMOVED_ATTESTATION)
            || presence.contains_key("workspace_trusted")
            || presence.contains_key(crate::rules::turn_limit::FEATURE)
            || presence.contains_key("native_tools")
            || presence.contains_key("artifact_dir")
            || presence.contains_key("approval_policy")
            || presence.contains_key("approval_timeout_seconds")
            || presence.contains_key("output_schema")
            || presence.contains_key("reports")
            || presence.contains_key("answer_deltas"),
    }
}

const INVENTORY: &[Field] = &[
    plain("operation_facts_v1"),
    plain("windows_install"),
    plain("type"),
    plain("include_usage"),
    plain("include_models"),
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
        (Some("auth"), true) => {
            let mut repeated = false;
            let header = Members {
                fields: AUTH_IDENTITY,
                repeated: Some(&mut repeated),
                presence_only: false,
            }
            .read(text);
            if repeated {
                return Inbound::Invalid;
            }
            header
                .and_then(crate::account::host_auth::Identity::parse)
                .map_or(Inbound::Invalid, |id| {
                    let request =
                        crate::providers::parse_object(text, &crate::providers::Shape::Unique)
                            .and_then(|frame| crate::account::host_auth::Request::parse(&id, frame));
                    Inbound::Auth(id, request)
                })
        }
        (Some("run"), true) => parse_run_frame(text, header),
        (Some("list_providers"), true) => members(text, INVENTORY)
            .map_or(Inbound::InvalidInventory, |frame| parse_inventory(&frame)),
        (Some("install_cli"), true) => members(text, TRUST_IDENTITY)
            .and_then(|header| identity(&header, "operation_id"))
            .map_or(Inbound::Invalid, |id| {
                Inbound::InstallCli(id, serde_json::from_str(text).ok())
            }),
        (Some("cli_update"), true) => members(text, TRUST_IDENTITY)
            .and_then(|header| identity(&header, "operation_id"))
            .map_or(Inbound::Invalid, |id| {
                Inbound::CliUpdate(id, serde_json::from_str(text).ok())
            }),
        (Some("workspace_trust"), true) => members(text, TRUST_IDENTITY)
            .and_then(|header| identity(&header, "operation_id"))
            .map_or(Inbound::Invalid, |id| {
                Inbound::WorkspaceTrust(id, serde_json::from_str(text).ok())
            }),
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

/// Validate the same negotiated bounds for activation and request admission.
pub(crate) fn validate_event_window(window: &Value) -> Result<(usize, usize), ()> {
    let frames = window
        .get("frames")
        .and_then(Value::as_u64)
        .filter(|n| (1..=EVENT_WINDOW_FRAMES as u64).contains(n))
        .ok_or(())?;
    let bytes = window
        .get("bytes")
        .and_then(Value::as_u64)
        .filter(|n| (MAX_CORE_FRAME as u64..=EVENT_WINDOW_BYTES as u64).contains(n))
        .ok_or(())?;
    Ok((frames as usize, bytes as usize))
}

/// Read SDK frames on a dedicated thread and forward them in order.
///
/// After the first invalid frame or EOF the reader stops: later bytes have
/// no effect on the operation.
pub fn spawn_reader(
    sender: mpsc::Sender<Inbound>,
    close: watch::Sender<Option<String>>,
    stop: StopHandle,
    writer: Writer,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let mut input = stdin.lock();
            read_frames(&mut input, sender, close, stop, writer);
        })
        .map(drop)
}

/// Shared bounded parser for stdin and pipe-based transport tests.
pub(crate) fn read_frames(
    input: &mut impl BufRead,
    sender: mpsc::Sender<Inbound>,
    close: watch::Sender<Option<String>>,
    stop: StopHandle,
    writer: Writer,
) {
    let mut first = true;
    let mut session = false;
    let mut configured = false;
    let mut auth = false;
    let mut trust = false;
    let mut overflow = false;
    loop {
        let mut frame = match read_line(input) {
            Ok(Some(line)) if session => parse_operation_frame(&line, false, true),
            Ok(Some(line)) if auth => {
                if std::str::from_utf8(&line)
                    .ok()
                    .and_then(|text| {
                        crate::providers::parse_object(text, &crate::providers::Shape::Unique)
                    })
                    .is_some_and(|frame| {
                        frame.len() == 1
                            && frame.get("type").and_then(Value::as_str) == Some("cancel")
                    })
                {
                    stop.request(StopReason::Cancel);
                    Inbound::Cancel
                } else {
                    stop.request(StopReason::Invalid);
                    Inbound::Invalid
                }
            }
            Ok(Some(line)) => parse_frame(&line, first),
            Ok(None) => Inbound::Eof,
            Err(()) => Inbound::Invalid,
        };
        if first {
            let selection = match &frame {
                Inbound::OpenSession(id, Some(request)) => {
                    Some((&id.run_id, request.get("event_window")))
                }
                Inbound::Run(request) if request.permissions == "user_cli" => {
                    Some((&request.run_id, request.event_window.as_ref()))
                }
                _ => None,
            };
            if let Some((id, Some(window))) = selection {
                let request = json!({"event_window":window});
                if writer
                    .configure_event_window(id, request.as_object().unwrap())
                    .is_err()
                    && let Inbound::Run(request) = &mut frame
                {
                    request.selector_failure = Some(Box::new(Failure::invalid_frame()));
                }
            }
        }
        if trust {
            stop.request(match frame {
                Inbound::Cancel | Inbound::Eof => StopReason::Cancel,
                _ => StopReason::Invalid,
            });
            return;
        }
        if session {
            if let Inbound::EventCredit(id, through) = &frame {
                if writer.acknowledge(id, *through).is_err() {
                    stop.request(StopReason::Invalid);
                    return;
                }
                continue;
            }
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
        trust = matches!(
            frame,
            Inbound::WorkspaceTrust(..) | Inbound::InstallCli(..) | Inbound::CliUpdate(..)
        );
        first = false;
        auth |= matches!(&frame, Inbound::Auth(..));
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
    Barrier(Value),
    Session(Value, SessionCapacity),
    Auth(
        Value,
        crate::account::host_auth::Progress,
        crate::system::process::Stop,
        Instant,
    ),
    Event(RunEvent),
}

pub(crate) enum RunEvent {
    Plain(EventKind, Option<String>),
    Report(TaskReport),
    Usage(RunUsage),
    ToolInventory(ToolInventory),
    AppTool(crate::providers::claude_session::app_tools::ToolEvent),
}

struct RunEventFrame<'a> {
    activity: Option<String>,
    kind: &'static str,
    provider: &'static str,
    report: Option<TaskReport>,
    usage_summary: Option<RunUsage>,
    tool_inventory: Option<ToolInventory>,
    app_tool: Option<crate::providers::claude_session::app_tools::ToolEvent>,
    run_id: &'a str,
    sequence: u64,
    text: Option<String>,
}

impl Serialize for RunEventFrame<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut frame = serializer.serialize_map(None)?;
        let plain = self.usage_summary.is_none() && self.tool_inventory.is_none() && self.app_tool.is_none();
        if plain {
            frame.serialize_entry("activity", &self.activity)?;
        }
        frame.serialize_entry("kind", self.kind)?;
        frame.serialize_entry("provider", self.provider)?;
        if let Some(report) = &self.report {
            frame.serialize_entry("report", report)?;
        }
        frame.serialize_entry("run_id", self.run_id)?;
        frame.serialize_entry("sequence", &self.sequence)?;
        if let Some(summary) = self.usage_summary {
            frame.serialize_entry("usage_summary", &summary)?;
        } else if let Some(inventory) = &self.tool_inventory {
            frame.serialize_entry("tool_inventory", inventory)?;
        } else if let Some(tool) = &self.app_tool {
            frame.serialize_entry("app_tool", tool)?;
        } else {
            frame.serialize_entry("text", &self.text)?;
        }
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
            usage_summary: None,
            tool_inventory: None,
            app_tool: None,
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
            Self::Usage(summary) => {
                frame.kind = "usage";
                frame.usage_summary = Some(summary);
            }
            Self::ToolInventory(inventory) => {
                frame.kind = "tool_inventory";
                frame.tool_inventory = Some(inventory);
            }
            Self::AppTool(tool) => {
                frame.kind = "app_tool";
                frame.app_tool = Some(tool);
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
    pub(crate) resolved_model: Option<String>,
    pub(crate) usage: Option<Map<String, Value>>,
    pub(crate) usage_summary: Option<RunUsage>,
    pub(crate) auth_source: Option<crate::account::auth::AuthSource>,
    pub(crate) partial_text: Option<String>,
    pub(crate) usage_readings: Vec<crate::account::auth::Window>,
    pub(crate) image_cleanup_error: Option<&'static str>,
    pub(crate) tool_inventory: Option<ToolInventory>,
    // Keep exact decimals out of serde_json::Value through the final write.
    pub(crate) structured_output: Option<Box<RawValue>>,
    pub(crate) artifacts: Vec<crate::run::artifacts::Artifact>,
}

impl Serialize for RunResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut result = serializer.serialize_map(None)?;
        result.serialize_entry("actual_model", &self.actual_model)?;
        if !self.artifacts.is_empty() {
            result.serialize_entry("artifacts", &self.artifacts)?;
        }
        let error_code = self.error.as_ref().and_then(|error| error["code"].as_str());
        if let Some(source) = crate::account::auth::result_source(self.auth_source, error_code) {
            result.serialize_entry(crate::account::auth::AUTH_SOURCE, &source)?;
        }
        if let Some(model) = &self.resolved_model {
            result.serialize_entry("resolved_model", model)?;
        }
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
        if let Some(summary) = self.usage_summary {
            result.serialize_entry("usage_summary", &summary)?;
        }
        if let Some(partial_text) = &self.partial_text {
            result.serialize_entry("limits_hit", &[crate::rules::turn_limit::FEATURE])?;
            result.serialize_entry("partial_text", partial_text)?;
        }
        if !self.usage_readings.is_empty() {
            let readings: Vec<_> = self.usage_readings.iter().map(crate::account::auth::Window::to_json).collect();
            result.serialize_entry("usage_readings", &readings)?;
        }
        if let Some(reason) = self.image_cleanup_error {
            result.serialize_entry("image_cleanup_error", &json!({
                "code": "image_cleanup_failed",
                "reason": reason,
            }))?;
        }
        if let Some(inventory) = &self.tool_inventory {
            result.serialize_entry("tool_inventory", inventory)?;
        }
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
    // Confirmed titles have independent permits, released after their writes.
    ConfirmedTitle(Arc<OwnedSemaphorePermit>),
    // The turn's terminal permit also covers its one start frame.
    TurnStart,
    TurnEnd(OwnedSemaphorePermit),
    ApprovalEnd(OwnedSemaphorePermit),
}

struct EventCredit {
    session_ref: String,
    frames: usize,
    bytes: usize,
    used: usize,
    ledger: VecDeque<(u64, usize)>,
    draining: bool,
    blocked_since: Option<Instant>,
}

#[derive(Default)]
struct Queue {
    credit: Option<EventCredit>,
    ordinary_count: usize,
    close_id: Option<String>,
    sealed: bool,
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
    auth_output: Option<StopHandle>,
    output_closed: bool,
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

    fn next_write(&mut self, sequence: u64) -> Option<Pending> {
        if self.commands.is_empty()
            && self.finished.is_some()
            && self.credit.as_ref().is_some_and(|credit| !credit.draining)
        {
            self.credit.as_mut().unwrap().draining = true;
            let result = match self.finished.as_ref().unwrap() {
                Finished::Other(finished) => finished["session"].clone(),
                Finished::Run { result, .. } => {
                    json!({"session_ref":result.run_id,"provider":result.provider,"status":if result.status == "succeeded" { "closed" } else { result.status },"error":result.error})
                }
            };
            return Some(Pending::Barrier(json!({
                "type":"commands_done", "session_ref":result["session_ref"],
                "provider":result["provider"], "last_sequence":sequence,
                "ordinary_count":self.ordinary_count, "close_id":self.close_id,
                "status":result["status"], "error_code":result["error"]["code"],
            })));
        }
        let pending = self.next()?;
        if let Pending::Session(frame, capacity) = &pending
            && frame["kind"] != "command_result"
            && !droppable(frame)
            && let Some(credit) = &mut self.credit
            && !credit.draining
        {
            let mut encoded = frame.clone();
            let Some(next_sequence) = sequence.checked_add(1) else {
                self.closed = true;
                return None;
            };
            encoded["sequence"] = json!(next_sequence);
            let size = serde_json::to_vec(&encoded).ok()?.len() + 1;
            if size > MAX_CORE_FRAME {
                self.closed = true;
                return None;
            }
            if credit.ledger.len() >= credit.frames || size > credit.bytes - credit.used {
                credit.blocked_since.get_or_insert_with(Instant::now);
                if matches!(capacity, SessionCapacity::Event) {
                    self.session_events += 1;
                }
                self.frames.push_front(pending);
                return None;
            }
            credit.used += size;
            credit.ledger.push_back((sequence + 1, size));
            credit.blocked_since = None;
        }
        Some(pending)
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
                "session_ref": frame.get("session_ref").or_else(|| frame.get("run_id")), "provider": frame["provider"]
            })
        });
    }
}

fn droppable(frame: &Value) -> bool {
    frame["type"] != "event"
        && droppable_kind(frame["kind"].as_str().unwrap_or_default(), &frame["data"])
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
    title_slots: Arc<Semaphore>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new((Mutex::new(Queue::default()), Condvar::new())),
            command_slots: Arc::new(Semaphore::new(WRITER_QUEUE)),
            turn_slots: Arc::new(Semaphore::new(1)),
            approval_slots: Arc::new(Semaphore::new(WRITER_QUEUE)),
            close_slot: Arc::new(Semaphore::new(1)),
            title_slots: Arc::new(Semaphore::new(TITLE_PERMITS)),
        }
    }

    /// Activate credit before publishing any session output.
    pub(crate) fn configure_event_window(
        &self,
        id: &str,
        request: &Map<String, Value>,
    ) -> Result<(), ()> {
        let Some(window) = request.get("event_window") else {
            return Ok(());
        };
        let (frames, bytes) = validate_event_window(window)?;
        self.with_queue(|queue| {
            if queue.credit.is_none() {
                queue.credit = Some(EventCredit {
                    session_ref: id.to_owned(),
                    frames,
                    bytes,
                    used: 0,
                    ledger: VecDeque::new(),
                    draining: false,
                    blocked_since: None,
                });
            }
        });
        Ok(())
    }

    /// Retire exactly the acknowledged FIFO prefix, independently of command admission.
    fn acknowledge(&self, id: &str, through: u64) -> Result<(), ()> {
        let mut result = Err(());
        self.with_queue(|queue| {
            let Some(credit) = &mut queue.credit else {
                return;
            };
            if credit.session_ref != id {
                return;
            }
            let Some(index) = credit.ledger.iter().position(|(seq, _)| *seq == through) else {
                return;
            };
            for _ in 0..=index {
                credit.used -= credit.ledger.pop_front().unwrap().1;
            }
            credit.blocked_since = None;
            result = Ok(());
        });
        result
    }

    #[cfg(test)]
    pub(crate) fn select_credit_for_test(&self, sequence: u64) -> bool {
        self.next_credit_frame_for_test(sequence).is_some()
    }

    #[cfg(test)]
    pub(crate) fn next_credit_frame_for_test(&self, sequence: u64) -> Option<Value> {
        match self.shared.0.lock().unwrap().next_write(sequence)? {
            Pending::Session(mut frame, _) => {
                frame["sequence"] = json!(sequence + 1);
                Some(frame)
            }
            Pending::Barrier(frame) => Some(frame),
            _ => panic!("expected a session frame"),
        }
    }

    pub(crate) fn credit_deadline(&self) -> Option<Instant> {
        self.shared
            .0
            .lock()
            .unwrap()
            .credit
            .as_ref()?
            .blocked_since
            .map(|at| at + std::time::Duration::from_secs(30))
    }

    pub(crate) fn admit_command(&self, id: &str, priority: bool) {
        self.with_queue(|queue| {
            if priority {
                queue.close_id = Some(id.to_owned());
            } else {
                queue.ordinary_count += 1;
            }
        });
    }

    pub(crate) fn event_credit_enabled(&self) -> bool {
        self.shared.0.lock().unwrap().credit.is_some()
    }

    pub(crate) fn title_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.title_slots).try_acquire_owned().ok()
    }

    /// Reserve capacity for the internal one-turn prompt.
    pub(crate) fn reserve_command_slot(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.command_slots).try_acquire_owned().unwrap()
    }

    #[cfg(test)]
    pub(crate) fn command_slots_for_test(&self) -> OwnedSemaphorePermit {
        self.reserve_command_slot()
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
            Pending::Event(RunEvent::Usage(summary)) => {
                Some(json!({"kind":"usage","usage_summary":summary}))
            }
            Pending::Event(RunEvent::ToolInventory(inventory)) => {
                Some(json!({"kind":"tool_inventory","tool_inventory":inventory}))
            }
            Pending::Event(RunEvent::AppTool(tool)) => {
                Some(json!({"kind":"app_tool","app_tool":tool}))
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
                let auth = {
                    let mut queue = shared
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    queue.output_closed = true;
                    queue.auth_output.take()
                };
                if let Some(stop) = auth {
                    stop.request(StopReason::Cancel);
                }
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
            if queue.sealed && matches!(capacity, SessionCapacity::Command(_)) {
                delivered = false;
                return;
            }
            let capacity = match capacity {
                SessionCapacity::TitleUpdate if queue.session_events < WRITER_QUEUE => {
                    SessionCapacity::Event
                }
                capacity => capacity,
            };
            match capacity {
                SessionCapacity::Event if queue.session_events == WRITER_QUEUE => {
                    if frame["type"] != "event" {
                        queue.count(&frame, droppable(&frame));
                    }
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
            queue.sealed = true;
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

    pub(crate) fn monitor_auth_output(&self, stop: StopHandle) {
        self.with_queue(|queue| {
            if queue.output_closed {
                stop.request(StopReason::Cancel);
            } else {
                queue.auth_output = Some(stop);
            }
        });
    }

    pub(crate) fn auth_event(
        &self,
        identity: Value,
        progress: crate::account::host_auth::Progress,
        stop: crate::system::process::Stop,
        deadline: Instant,
    ) -> bool {
        let mut delivered = false;
        self.with_queue(|queue| {
            if !queue.full()
                && !queue.output_closed
                && (matches!(progress, crate::account::host_auth::Progress::Gui)
                    || !stop.is_set() && Instant::now() < deadline)
            {
                queue
                    .frames
                    .push_back(Pending::Auth(identity, progress, stop, deadline));
                delivered = true;
            }
        });
        delivered
    }

    pub(crate) fn finish_auth(&self, result: Value) {
        self.with_queue(|queue| {
            queue.auth_output = None;
            if result["outcome"] == "timed_out" {
                queue.frames.retain(|frame| !matches!(frame, Pending::Auth(_, progress, ..) if progress.is_challenge()));
            }
            queue.finished = Some(Finished::Other(json!({"type":"finished", "auth":result})));
        });
    }

    pub(crate) fn finish_trust(&self, result: Value) {
        self.with_queue(|queue| {
            queue.finished = Some(Finished::Other(
                json!({ "type": "finished", "workspace_trust": result }),
            ));
        });
    }

    pub(crate) fn finish_update(&self, result: Value) {
        self.with_queue(|queue| {
            queue.finished = Some(Finished::Other(
                json!({"type": "finished", "cli_update": result}),
            ));
        });
    }

    pub(crate) fn finish_install(&self, result: Value) {
        self.with_queue(|queue| {
            queue.finished = Some(Finished::Other(
                json!({"type": "finished", "install_cli": result}),
            ));
        });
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
    let mut undelivered_auth = None;
    #[cfg(debug_assertions)]
    let mut frame_gate = crate::base::hooks::get(crate::base::hooks::WRITER_GATE).map(std::path::PathBuf::from);
    loop {
        let (frame, last) = {
            let mut queue = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if let Some(pending) = queue.next_write(sequence) {
                    break (Some(pending), None);
                }
                if queue.frames.is_empty()
                    && queue.commands.is_empty()
                    && let Some(mut finished) = queue.finished.take()
                {
                    if let Finished::Run { truncated, .. } = &mut finished {
                        *truncated = queue.truncated;
                    }
                    break (None, Some(finished));
                }
                if queue.closed {
                    return;
                }
                if queue.auth_output.is_some() {
                    let (guard, waited) = ready
                        .wait_timeout(queue, std::time::Duration::from_millis(250))
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    queue = guard;
                    if waited.timed_out() && queue.auth_output.is_some() && queue.frames.is_empty()
                    {
                        break (None, None);
                    }
                    continue;
                }
                queue = if let Some(deadline) = queue.discard_at {
                    ready
                        .wait_timeout(queue, deadline.saturating_duration_since(Instant::now()))
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0
                } else {
                    ready
                        .wait(queue)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                };
            }
        };
        let mut reservation = None;
        let mut command_credit = None;
        let value = match (frame, last) {
            (Some(Pending::Hello), _) => hello(),
            (Some(Pending::Auth(identity, progress, stop, deadline)), _) => {
                if progress.is_challenge() {
                    undelivered_auth = if stop.is_set() {
                        Some(crate::account::host_auth::interruption(&stop))
                    } else if Instant::now() >= deadline {
                        Some(progress.timeout_failure())
                    } else {
                        None
                    };
                    if undelivered_auth.is_some() {
                        continue;
                    }
                }
                sequence += 1;
                progress.encode(identity, sequence)
            }
            (Some(Pending::Barrier(frame)), _) => frame,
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
                let Some(next_sequence) = sequence.checked_add(1) else {
                    return;
                };
                sequence = next_sequence;
                frame["sequence"] = json!(sequence);
                if frame["kind"] == "command_result" {
                    let negotiated = shared.0.lock().unwrap().credit.is_some();
                    if negotiated
                        && serde_json::to_vec(&frame).map_or(true, |v| v.len() + 1 > RECEIPT_BYTES)
                    {
                        if frame["data"]["outcome"] == "rejected" {
                            frame["data"]["error"]["message"] = json!("The command was rejected.");
                        }
                        if serde_json::to_vec(&frame).map_or(true, |v| v.len() + 1 > RECEIPT_BYTES)
                        {
                            return;
                        }
                    }
                }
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
                let Some(next_sequence) = sequence.checked_add(1) else {
                    return;
                };
                sequence = next_sequence;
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
            (None, Some(mut finished)) => {
                if let (Some(error), Finished::Other(frame)) = (undelivered_auth, &mut finished)
                    && frame["auth"]["outcome"] == "succeeded"
                {
                    crate::account::host_auth::set_outcome(&mut frame["auth"], Some(error));
                }
                let _ = write_line(output, &finished);
                return;
            }
            (None, None) => json!({"type":"auth_keepalive"}),
        };
        // A closed or failed stdout ends the writer; cleanup never waits on it.
        if write_line(output, &value).is_err() {
            return;
        }
        drop(reservation);
        drop(command_credit);
        #[cfg(debug_assertions)]
        if !after_writer_start(
            value["kind"] == "turn_started"
                || (value["type"] == "auth_event" && value["kind"] == "started"),
            &mut frame_gate,
        ) {
            return;
        }
    }
}

#[cfg(debug_assertions)]
fn after_writer_start(started: bool, gate: &mut Option<std::path::PathBuf>) -> bool {
    !started
        || gate
            .take()
            .is_none_or(|directory| crate::base::hooks::writer_gate(&directory).is_ok())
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
        resolved_model: None,
        usage: None,
        usage_summary: None,
        auth_source: None,
        partial_text: None,
        tool_inventory: None,
        structured_output: None,
        artifacts: Vec::new(),
        usage_readings: Vec::new(),
        image_cleanup_error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_family_wire_keeps_literal_values_and_rejects_ambiguous_frames() {
        let run = |selection| {
            let frame = format!(r#"{{"type":"run","run_id":"run","provider":"codex","cwd":".","prompt":"test","permissions":"prompt_only","deadline_seconds":1,{selection}}}"#);
            parse_frame(frame.as_bytes(), true)
        };
        let Inbound::Run(literal) = run(r#""model":"luna""#) else {
            panic!("literal model must parse");
        };
        assert_eq!(literal.selection.model.as_deref(), Some("luna"));
        assert!(literal.model_family.is_none());
        let Inbound::Run(alias) = run(r#""model_selector":{"family":"luna"}"#) else {
            panic!("family selector must parse");
        };
        assert_eq!(alias.model_family.as_deref(), Some("luna"));
        assert!(alias.selection.model.is_none());
        for selection in [
            r#""model":"luna","model_selector":{"family":"luna"}"#,
            r#""model_selector":{"family":"luna","family":"astra"}"#,
            r#""model_selector":{"family":"o3"}"#,
        ] {
            assert!(matches!(run(selection), Inbound::InvalidRun { .. }));
        }
    }

    use crate::base::exact_json::{Payload, ReadError};

    #[test]
    fn native_tools_refuse_configured_runs_and_resume_in_the_wire_selector() {
        for (fields, reason) in [
            (
                json!({"permissions":"user_cli","workspace_trusted":true}),
                "configured",
            ),
            (
                json!({"permissions":"prompt_only","session":"persistent","resume_session_id":"00000000-0000-0000-0000-000000000001"}),
                "resume",
            ),
        ] {
            let mut frame = fields.as_object().unwrap().clone();
            frame.insert("deadline_seconds".to_owned(), json!(5));
            frame.insert("provider".to_owned(), json!("codex"));
            frame.insert("native_tools".to_owned(), json!(["image_generation"]));
            let failure = run_selector_failure(&frame).unwrap().to_json();
            assert_eq!(failure["code"], "unsupported_setting");
            assert_eq!(failure["tool"], "image_generation");
            assert_eq!(failure["reason"], reason);
        }
    }

    #[test]
    fn removed_attestation_is_refused_on_every_operation() {
        for (permissions, fields) in [
            ("app_tools", r#","app_tools":{"command":"/synthetic/server","allowed_tools":["ping"]}"#),
            ("prompt_only", ""),
        ] {
            for value in ["true", "false", "null"] {
                let frame = format!(
                    r#"{{"type":"run","run_id":"old","provider":"claude","cwd":"/synthetic","prompt":"Synthetic","deadline_seconds":5,"permissions":"{permissions}"{fields},"host_policy_attested":{value}}}"#
                );
                let Inbound::Run(request) = parse_frame(frame.as_bytes(), true) else {
                    panic!("attributable request");
                };
                let failure = request.selector_failure.expect("refused");
                assert_eq!(failure.code, "unsupported_setting", "{frame}");
                assert!(failure.message.contains("supervisor"));
            }
        }
    }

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

    #[test]
    fn credit_reserves_exact_bytes_and_cumulative_prefix() {
        let writer = Writer::new();
        writer
            .configure_event_window(
                "s1",
                json!({"event_window":{"frames":2,"bytes":33554432}})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        for _ in 0..3 {
            writer.session_event(
                json!({"kind":"answer_snapshot", "data":{"text":"x"}}),
                SessionCapacity::Event,
            );
        }
        {
            let mut queue = writer.shared.0.lock().unwrap();
            assert!(queue.next_write(8).is_some());
            assert!(queue.next_write(9).is_some());
            assert!(queue.next_write(10).is_none());
            let credit = queue.credit.as_ref().unwrap();
            assert_eq!(
                credit.ledger.iter().map(|(_, size)| size).sum::<usize>(),
                credit.used
            );
            let mut encoded = json!({"kind":"answer_snapshot", "data":{"text":"x"}, "sequence":9});
            assert_eq!(
                credit.ledger[0].1,
                serde_json::to_vec(&encoded).unwrap().len() + 1
            );
            encoded["sequence"] = json!(10);
            assert_eq!(
                credit.ledger[1].1,
                serde_json::to_vec(&encoded).unwrap().len() + 1
            );
        }
        assert!(writer.acknowledge("wrong", 10).is_err());
        assert!(writer.acknowledge("s1", 11).is_err());
        writer.acknowledge("s1", 10).unwrap();
        assert!(writer.acknowledge("s1", 9).is_err());
        let mut queue = writer.shared.0.lock().unwrap();
        assert_eq!(queue.credit.as_ref().unwrap().used, 0);
        assert!(queue.next_write(10).is_some());
    }

    #[test]
    fn byte_credit_barrier_and_title_reservations_are_independent() {
        let writer = Writer::new();
        writer
            .configure_event_window(
                "s1",
                json!({"event_window":{"frames":512,"bytes":33554432}})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        // A maximum-sized outstanding frame independently exhausts bytes.
        {
            let mut queue = writer.shared.0.lock().unwrap();
            let credit = queue.credit.as_mut().unwrap();
            credit.used = 33554432;
            credit.ledger.push_back((1, 33554432));
        }
        writer.session_event(json!({"kind":"turn_finished"}), SessionCapacity::Report);
        assert!(writer.shared.0.lock().unwrap().next_write(1).is_none());
        writer.admit_command("ordinary", false);
        writer.admit_command("close", true);
        writer.session_event(
            json!({"kind":"command_result", "data":{"command_id":"ordinary"}}),
            SessionCapacity::Command(Arc::new(writer.command_slots_for_test())),
        );
        assert!(writer.shared.0.lock().unwrap().next_write(1).is_some());
        writer.finish_session(
            json!({"session_ref":"s1","provider":"codex","status":"closed","error":null}),
        );
        {
            let mut queue = writer.shared.0.lock().unwrap();
            let Some(Pending::Barrier(barrier)) = queue.next_write(2) else {
                panic!("barrier missing")
            };
            assert_eq!(barrier["last_sequence"], 2);
            assert_eq!(barrier["ordinary_count"], 1);
            assert_eq!(barrier["close_id"], "close");
            assert!(queue.next_write(2).is_some());
        }
        let permits: Vec<_> = (0..256).map(|_| writer.title_slot().unwrap()).collect();
        assert!(writer.title_slot().is_none());
        drop(permits);
        assert!(writer.title_slot().is_some());
    }

    #[test]
    fn maximum_legal_frame_waits_for_byte_credit_and_oversize_fails() {
        let writer = Writer::new();
        writer
            .configure_event_window(
                "s1",
                json!({"event_window":{"frames":512,"bytes":33554432}})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        writer.session_event(
            json!({"kind":"answer_snapshot","data":{"text":"small"}}),
            SessionCapacity::Event,
        );
        let mut frame = json!({"kind":"answer_snapshot","data":{"text":""},"sequence":2});
        let overhead = serde_json::to_vec(&frame).unwrap().len() + 1;
        frame["data"]["text"] = json!("x".repeat(MAX_CORE_FRAME - overhead));
        writer.session_event(frame.clone(), SessionCapacity::Event);
        {
            let mut queue = writer.shared.0.lock().unwrap();
            assert!(queue.next_write(0).is_some());
            assert!(queue.next_write(1).is_none());
        }
        writer.acknowledge("s1", 1).unwrap();
        assert!(writer.shared.0.lock().unwrap().next_write(1).is_some());
        assert_eq!(
            writer
                .shared
                .0
                .lock()
                .unwrap()
                .credit
                .as_ref()
                .unwrap()
                .used,
            MAX_CORE_FRAME
        );
        writer.acknowledge("s1", 2).unwrap();
        frame["data"]["text"].as_str().unwrap();
        frame["data"]["text"] = json!("x".repeat(MAX_CORE_FRAME - overhead + 1));
        writer.session_event(frame, SessionCapacity::Event);
        let mut queue = writer.shared.0.lock().unwrap();
        assert!(queue.next_write(2).is_none());
        assert!(queue.closed);
    }

    #[test]
    fn credit_and_window_require_strict_unsigned_unique_members() {
        for text in [
            r#"{"type":"event_credit","session_ref":"s1","through":1.0}"#,
            r#"{"type":"event_credit","session_ref":"s1","through":1e0}"#,
            r#"{"type":"event_credit","session_ref":"s1","through":1,"through":2}"#,
            r#"{"type":"event_credit","session_ref":"s1","through":18446744073709551616}"#,
            r#"{"type":"event_credit","session_ref":"s1","through":0}"#,
        ] {
            assert!(
                matches!(parse_session_frame(text), Inbound::Invalid),
                "{text}"
            );
        }
        assert!(matches!(
            parse_session_frame(
                r#"{"type":"event_credit","session_ref":"s1","through":18446744073709551615,"unknown":0}"#
            ),
            Inbound::EventCredit(_, u64::MAX)
        ));
        let writer = Writer::new();
        assert!(writer.acknowledge("s1", 1).is_err());
        for window in [
            json!({"frames":0,"bytes":33554432}),
            json!({"frames":1,"bytes":33554431}),
            json!({"frames":1}),
            json!({"frames":1.0,"bytes":33554432}),
        ] {
            assert!(
                writer
                    .configure_event_window(
                        "s1",
                        json!({"event_window":window}).as_object().unwrap()
                    )
                    .is_err()
            );
        }
        assert!(
            members(
                r#"{"event_window":{"frames":1,"frames":2,"bytes":33554432}}"#,
                OPEN_SESSION
            )
            .is_none()
        );
    }

    #[test]
    fn partial_pipe_writes_publish_credit_and_receipts_precede_terminal_drain() {
        struct Pipe {
            bytes: Vec<u8>,
            lines: std::sync::mpsc::Sender<Value>,
            resume: std::sync::mpsc::Receiver<()>,
        }
        impl Write for Pipe {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                let size = data.len().min(7);
                self.bytes.extend_from_slice(&data[..size]);
                if self.bytes.last() == Some(&b'\n') {
                    self.lines
                        .send(serde_json::from_slice(&self.bytes).unwrap())
                        .unwrap();
                    self.bytes.clear();
                    self.resume
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                }
                Ok(size)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let writer = Writer::new();
        writer
            .configure_event_window(
                "s1",
                json!({"event_window":{"frames":1,"bytes":33554432}})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        writer.session_event(
            json!({"kind":"answer_snapshot","data":{"text":"first"}}),
            SessionCapacity::Event,
        );
        writer.session_event(
            json!({"kind":"turn_finished","data":{"outcome":"completed"}}),
            SessionCapacity::Report,
        );
        let (lines, receive) = std::sync::mpsc::channel();
        let (resume, next) = std::sync::mpsc::channel();
        let shared = writer.shared.clone();
        let thread = std::thread::spawn(move || {
            write_frames(
                &mut Pipe {
                    bytes: Vec::new(),
                    lines,
                    resume: next,
                },
                &shared,
                &Mutex::new(None),
            )
        });
        let read = || {
            receive
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
        };
        let first = read();
        assert_eq!(first["sequence"], 1);
        // Acknowledgement can arrive before write_all returns from its final partial write.
        writer.acknowledge("s1", 1).unwrap();
        resume.send(()).unwrap();
        let terminal = read();
        assert_eq!(terminal["kind"], "turn_finished");
        writer.admit_command("c1", false);
        writer.session_event(json!({"kind":"command_result","data":{"command_id":"c1","outcome":"rejected","error":{"code":"invalid_request","message":"x".repeat(4096)}}}), SessionCapacity::Command(Arc::new(writer.command_slots_for_test())));
        writer.session_event(
            json!({"kind":"title"}),
            SessionCapacity::ConfirmedTitle(Arc::new(writer.title_slot().unwrap())),
        );
        writer.session_event(json!({"kind":"approval_resolved"}), SessionCapacity::Event);
        resume.send(()).unwrap();
        let receipt = read();
        assert_eq!(receipt["kind"], "command_result");
        assert_eq!(receipt["sequence"], 3);
        assert_eq!(
            receipt["data"]["error"]["message"],
            "The command was rejected."
        );
        assert_eq!(receipt["data"]["error"]["code"], "invalid_request");
        assert_eq!(writer.command_slots.available_permits(), WRITER_QUEUE - 1);
        writer.finish_session(
            json!({"session_ref":"s1","provider":"codex","status":"closed","error":null}),
        );
        resume.send(()).unwrap();
        let barrier = read();
        assert_eq!(barrier["type"], "commands_done");
        assert_eq!(writer.command_slots.available_permits(), WRITER_QUEUE);
        assert_eq!(barrier["last_sequence"], 3);
        resume.send(()).unwrap();
        assert_eq!(read()["kind"], "title");
        assert_eq!(writer.title_slots.available_permits(), TITLE_PERMITS - 1);
        resume.send(()).unwrap();
        assert_eq!(read()["kind"], "approval_resolved");
        assert_eq!(writer.title_slots.available_permits(), TITLE_PERMITS);
        resume.send(()).unwrap();
        assert_eq!(read()["type"], "finished");
        resume.send(()).unwrap();
        thread.join().unwrap();
    }

    fn kinds(writer: &Writer) -> (Vec<&'static str>, bool) {
        let (lock, _) = &*writer.shared;
        let mut queue = lock.lock().unwrap();
        let mut kinds = Vec::new();
        while let Some(frame) = queue.next() {
            kinds.push(match frame {
                Pending::Hello => "hello",
                Pending::Auth(..) => "auth",
                Pending::Barrier(_) => "commands_done",
                Pending::Event(RunEvent::Plain(kind, _)) => kind.name(),
                Pending::Event(RunEvent::Report(_)) => "report",
                Pending::Event(RunEvent::Usage(_)) => "usage",
                Pending::Event(RunEvent::ToolInventory(_)) => "tool_inventory",
                Pending::Event(RunEvent::AppTool(_)) => "app_tool",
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
            serde_json::from_str(include_str!("../../../../../../tests/conformance/runner.json"))
                .unwrap();
        assert_eq!(
            runner["close_grace_seconds"].as_f64(),
            Some(crate::session::CLOSE_GRACE.as_secs_f64())
        );
        let schema: Value = serde_json::from_str(include_str!(
            "../../../../../protocol/schema/session-event.schema.json"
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
    async fn negotiated_command_saturation_does_not_block_credit_or_barrier() {
        use std::future::Future;
        let writer = Writer::new();
        writer
            .configure_event_window(
                "s1",
                json!({"event_window":{"frames":1,"bytes":33554432}})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        writer.session_event(json!({"kind":"answer_snapshot"}), SessionCapacity::Event);
        assert!(writer.select_credit_for_test(0));
        writer.session_event(json!({"kind":"approval_resolved"}), SessionCapacity::Event);
        assert!(!writer.select_credit_for_test(1));
        for number in 0..WRITER_QUEUE {
            writer.admit_command(&format!("c{number}"), false);
            let permit = writer.command_slot().await.unwrap();
            writer.session_event(
                json!({"kind":"command_result","data":{"command_id":format!("c{number}")}}),
                SessionCapacity::Command(permit.into()),
            );
        }
        assert_eq!(writer.command_slots.available_permits(), 0);
        let waiting = writer.command_slot();
        tokio::pin!(waiting);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        writer.acknowledge("s1", 1).unwrap();
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(writer.select_credit_for_test(1));
        drop(waiting.await.unwrap());
        writer.finish_session(
            json!({"session_ref":"s1","provider":"codex","status":"closed","error":null}),
        );
        let mut queue = writer.shared.0.lock().unwrap();
        for sequence in 2..=WRITER_QUEUE as u64 {
            let Some(Pending::Session(frame, _)) = queue.next_write(sequence) else {
                panic!("missing receipt")
            };
            assert_eq!(frame["kind"], "command_result");
        }
        let Some(Pending::Barrier(done)) = queue.next_write(257) else {
            panic!("missing barrier")
        };
        assert_eq!(done["ordinary_count"], WRITER_QUEUE);
        let Some(Pending::Session(frame, _)) = queue.next_write(257) else {
            panic!("lost protected event")
        };
        assert_eq!(frame["kind"], "approval_resolved");
        assert!(queue.commands.is_empty());
        assert!(queue.frames.is_empty());
        assert_eq!(queue.counts, [0, 0]);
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

    #[tokio::test(start_paused = true)]
    async fn configured_delta_grace_notice_keeps_identity_and_cancelled_result() {
        let writer = idle_writer();
        for _ in 0..2 {
            assert!(writer.session_event(
                json!({"type":"event","run_id":"configured",
                "provider":"codex","kind":"answer_delta","text":"partial"}),
                SessionCapacity::Event
            ));
        }
        writer.discard_session_events_after(Instant::now() + std::time::Duration::from_secs(5));
        writer.finish_run(RunResult {
            run_id: "configured".into(),
            provider: "codex",
            status: "cancelled",
            text: None,
            error: Some(json!({"code":"cancelled","message":"Cancelled."})),
            native_session_id: None,
            actual_model: None,
        resolved_model: None,
            usage: None,
            usage_summary: None,
            auth_source: None,
            partial_text: None,
            tool_inventory: None,
            structured_output: None,
            artifacts: Vec::new(),
            usage_readings: Vec::new(),
            image_cleanup_error: None,
        });
        tokio::time::advance(std::time::Duration::from_secs(6)).await;
        let mut queue = writer.shared.0.lock().unwrap();
        let Some(Pending::Session(notice, _)) = queue.next() else {
            panic!("discard notice");
        };
        assert_eq!(notice["session_ref"], "configured");
        assert_eq!(notice["provider"], "codex");
        assert_eq!(notice["kind"], "notice");
        assert_eq!(
            notice["data"],
            json!({"reason":"events_discarded","count":2})
        );
        assert!(queue.next().is_none());
        let terminal = serde_json::to_value(queue.finished.as_ref().unwrap()).unwrap();
        assert_eq!(terminal["result"]["status"], "cancelled");
        assert_eq!(terminal["result"]["run_id"], "configured");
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
