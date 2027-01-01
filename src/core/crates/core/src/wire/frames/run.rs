//! The `run` request.

use super::{Inbound, RunIdentity, WINDOW, identity};
use crate::account::auth::api_key::RunAuth;
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::rules::check::{Selection, check};
use crate::rules::run_rules::table;
use crate::run::run_usage::RUN_USAGE;
use crate::session::approval::POLICY_DECISION;
use crate::wire::fields::{Fields, ModelSelection, deadline, executable, string_if_present};
use crate::wire::members::{Field, Members, Projection, consent, members, payload, plain, raw_payload};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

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
    /// Approval events name the decision the policy gives.
    pub(crate) policy_decision: bool,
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
    pub(crate) auth: RunAuth,
    /// `compact()`: `prompt` then holds the core's own command.
    pub(crate) compact: bool,
}

impl RunFrame {
    pub(crate) fn uses_native_tools(&self) -> bool {
        self.native_web_search || self.artifact_dir.is_some()
    }
}

/// Older SDKs request a supervised app tools run with this member. Unknown
/// members are ignored, so it has to stay known to be refused.
pub(crate) const REMOVED_ATTESTATION: &str = "host_policy_attested";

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
    plain("model_literal"),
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
    raw_payload("auth"),
    payload(crate::rules::compact::MEMBER),
    payload(REMOVED_ATTESTATION),
    payload("approval_mode"),
    payload("acknowledge_unrestricted"),
    payload("env_passthrough"),
    payload("trust_workspace"),
    payload("artifact_dir"),
    payload("approval_policy"),
    consent(POLICY_DECISION),
    payload("approval_timeout_seconds"),
];

/// A run that names one of these keeps its identity when it is refused.
const SCOPED_MEMBERS: [&str; 11] = [
    crate::rules::compact::MEMBER,
    "app_tools",
    "auth",
    "system_prompt",
    REMOVED_ATTESTATION,
    crate::rules::turn_limit::FEATURE,
    "artifact_dir",
    "approval_policy",
    "approval_timeout_seconds",
    "output_schema",
    "reports",
];

/// Reject duplicate recognized keys before decoding can discard an earlier failure.
pub(super) fn parse_run_frame(text: &str, header: Map<String, Value>) -> Inbound {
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
    // Values are unread here, so presence alone counts for these three too.
    let scoped = SCOPED_MEMBERS
        .iter()
        .chain(&["workspace_trusted", "native_tools", "answer_deltas"])
        .any(|&key| presence.contains_key(key));
    Inbound::InvalidRun {
        run_id,
        provider,
        scoped,
    }
}

/// Whether a run names an opt-in, so that a refusal keeps its own text.
fn is_scoped(fields: Fields<'_>) -> bool {
    matches!(fields.str("permissions"), Some("user_cli" | "app_tools"))
        || SCOPED_MEMBERS.iter().any(|&key| fields.has(key))
        || fields
            .get("native_tools")
            .is_some_and(|tools| !tools.as_array().is_some_and(Vec::is_empty))
        || fields
            .get("answer_deltas")
            .is_some_and(|value| value != &Value::Bool(false))
}

/// Why the settings of a run are refused before any opt-in payload is
/// compiled. The rules are those of a `check` frame.
pub(in crate::wire) fn run_selector_failure(frame: &Map<String, Value>) -> Option<Failure> {
    let fields = Fields(frame);
    if deadline(frame).is_err() {
        return Some(crate::rules::run_rules::validation_failure("deadline"));
    }
    if fields.has(REMOVED_ATTESTATION) {
        return Some(Failure::unsupported(
            "This core no longer runs app tools under an attested supervisor. Update the SDK.",
        ));
    }
    let named = fields.has("app_tools")
        || fields.has("system_prompt")
        || fields.str("permissions") == Some("app_tools");
    // A run without any opt-in has its unknown profile refused further on, with
    // the text it always had.
    if !named
        && is_scoped(fields)
        && !matches!(fields.str("permissions"), Some("prompt_only" | "workspace_read" | "user_cli"))
    {
        return Some(crate::rules::run_rules::invalid_selector("permissions"));
    }
    // Test evidence depends on the launcher; an unreadable one fails the frame.
    let executable = executable(fields.get("executable")).ok().flatten();
    check(&Selection::of_run(frame, executable))
        .map(|refusal| refusal.failure)
        // The config parser also refuses what only a frame can get wrong:
        // repeated and unknown members.
        .or_else(|| {
            named
                .then(|| crate::providers::claude_session::app_tools::config(frame).err())
                .flatten()
        })
        .or_else(|| fraction_spelling(frame))
}

/// `check` refuses `3.0` as it refuses any fraction, so a route that would
/// take the limit refuses that spelling too. Refused routes answer as before.
fn fraction_spelling(frame: &Map<String, Value>) -> Option<Failure> {
    let spelled = frame.get(crate::rules::turn_limit::FEATURE)?.as_str()?;
    spelled
        .contains(['.', 'e', 'E'])
        .then(|| Failure::invalid_request(table::CHECK_MAX_TURNS))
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

/// The model a run names: an ID, or a family. An SDK that sends
/// `model_literal` leaves the difference to the core.
pub(crate) fn model_choice(
    frame: &Map<String, Value>,
    provider: Provider,
) -> Result<(ModelSelection, Option<String>), ()> {
    let mut selection = ModelSelection::parse(frame)?;
    let family = family_selection(frame, provider)?;
    let literal = match frame.get("model_literal") {
        None => true,
        Some(value) => value.as_bool().ok_or(())?,
    };
    let named = selection.model.take_if(|model| {
        crate::rules::model_catalog::names_family(provider, literal, model)
    });
    match named {
        Some(model) if crate::rules::model_catalog::family_token(&model) => {
            Ok((selection, Some(model)))
        }
        Some(_) => Err(()),
        None => Ok((selection, family)),
    }
}

fn parse_run(frame: &Map<String, Value>) -> Inbound {
    let Some(RunIdentity { run_id, provider }) = identity(frame, "run_id") else {
        return Inbound::Invalid;
    };
    let fields = Fields(frame);
    let permissions = fields.str("permissions");
    let scoped = is_scoped(fields);
    // Keep selector errors attributable until the operation applies stop precedence.
    // Placeholder selector values cannot reach launch when selector_failure is set.
    let parsed = (|| {
        let (selection, model_family) = model_choice(frame, provider)?;
        let compact = fields.bool_flag(crate::rules::compact::MEMBER)?;
        Ok::<_, ()>(RunFrame {
            run_id: run_id.clone(),
            provider,
            cwd: fields.string("cwd").ok_or(())?,
            prompt: crate::rules::compact::prompt(frame, compact).ok_or(())?,
            compact,
            selection,
            model_family,
            permissions: if scoped {
                permissions.unwrap_or_default().to_owned()
            } else {
                permissions.ok_or(())?.to_owned()
            },
            event_window: fields.get("event_window").cloned(),
            workspace_trusted: fields.is_true("workspace_trusted"),
            approval_policy: fields.string("approval_policy"),
            policy_decision: fields.switch(POLICY_DECISION)?,
            approval_timeout_seconds: fields
                .get("approval_timeout_seconds")
                .and_then(Value::as_f64),
            // Every run asks again, whatever an SDK checked before.
            selector_failure: run_selector_failure(frame).map(Box::new),
            deadline_seconds: if scoped {
                deadline(frame).unwrap_or(120.0)
            } else {
                deadline(frame)?
            },
            executable: executable(fields.get("executable"))?,
            persistent: if scoped {
                fields.persistent().unwrap_or(false)
            } else {
                fields.persistent()?
            },
            resume_session_id: if scoped {
                fields.string("resume_session_id")
            } else {
                string_if_present(frame, "resume_session_id")?
            },
            output_schema: raw_object(frame, "output_schema")?,
            reports: raw_object(frame, "reports")?,
            inventory_events: fields.bool_flag("tool_inventory")?,
            app_tools: crate::providers::claude_session::app_tools::config(frame).ok().flatten(),
            run_usage: fields.bool_flag(RUN_USAGE)?,
            max_turns: fields.get(crate::rules::turn_limit::FEATURE).map(|value| {
                value.as_str().and_then(crate::base::exact_json::Decimal::read)
                    .and_then(crate::base::exact_json::Decimal::as_i64)
                    .and_then(|turns| i32::try_from(turns).ok())
                    .filter(|&turns| turns > 0).ok_or(())
            }).transpose()?,
            usage_guard: crate::rules::usage_headroom::Guard::parse(fields.get("max_used_percent"), fields.get("on_unavailable"))?,
            images: crate::run::image_input::parse(fields.get("images"))?,
            native_web_search: fields
                .get("native_tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| tools.iter().any(|tool| tool == "web_search")),
            artifact_dir: fields.string("artifact_dir"),
            auth: RunAuth::read(fields.get("auth")),
            answer_deltas: fields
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
