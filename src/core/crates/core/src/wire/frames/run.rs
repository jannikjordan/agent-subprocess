//! The `run` request.

use super::{Inbound, RunIdentity, WINDOW, identity};
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::run::run_usage::RUN_USAGE;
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

/// Validate only the selection, before any opt-in payload is compiled.
pub(in crate::wire) fn run_selector_failure(frame: &Map<String, Value>) -> Option<Failure> {
    let invalid = crate::rules::run_rules::invalid_selector;
    let fields = Fields(frame);
    let permissions = fields.str("permissions");
    let provider = fields.str("provider").unwrap_or_default();
    let retention = fields.retention();
    if deadline(frame).is_err() {
        return Some(crate::rules::run_rules::validation_failure("deadline"));
    }
    if fields.has(REMOVED_ATTESTATION) {
        return Some(Failure::new(
            "unsupported_setting",
            "This core no longer runs app tools under an attested supervisor. Update the SDK.",
        ));
    }
    if permissions == Some("app_tools") || fields.has("app_tools") || fields.has("system_prompt")
    {
        return crate::providers::claude_session::app_tools::config(frame).err();
    }
    if !matches!(permissions, Some("prompt_only" | "workspace_read" | "user_cli")) {
        return Some(invalid("permissions"));
    }
    if fields.has(crate::rules::turn_limit::FEATURE)
        && fields.get("workspace_trusted").is_some_and(|value| !value.is_boolean())
    {
        return Some(Failure::new("invalid_request", "Invalid workspace_trusted. Expected a boolean."));
    }
    let native_tool_failure = crate::rules::run_rules::native_tool_failure(
        fields.get("native_tools"),
        fields.get("artifact_dir"),
        provider,
        permissions.unwrap_or_default(),
        retention,
        fields.has("output_schema") || fields.has("reports") || fields.is_true("answer_deltas"),
    );
    if native_tool_failure.as_ref().is_some_and(|failure| failure.code == "invalid_request") {
        return native_tool_failure;
    }
    if permissions == Some("user_cli") {
        if !fields.is_true("workspace_trusted") {
            return Some(Failure::new(
                "invalid_request",
                crate::rules::run_rules::CONFIGURED_CONSENT,
            ));
        }
        if fields.has("approval_timeout_seconds")
            && !fields
                .seconds("approval_timeout_seconds")
                .is_ok_and(|seconds| seconds <= 315360000.0)
        {
            return Some(Failure::new(
                "invalid_request",
                crate::rules::run_rules::CONFIGURED_TIMEOUT,
            ));
        }
    }
    if fields.persistent().is_err() {
        return Some(invalid("session"));
    }
    if fields
        .get("resume_session_id")
        .is_some_and(|value| !value.as_str().is_some_and(crate::providers::is_session_id))
    {
        return Some(invalid("resume_session_id"));
    }
    if fields
        .get("answer_deltas")
        .is_some_and(|value| !value.is_boolean())
    {
        return Some(invalid("answer_deltas"));
    }
    let approval_failure = if let Some(policy) = fields.get("approval_policy") {
        crate::session::approval::check_policy(Some(policy), "run", provider, "ask", retention)
            .err()
            .or_else(|| {
                (permissions != Some("user_cli")).then(|| {
                    Failure::new("unsupported_setting", crate::rules::run_rules::CONFIGURED_POLICY_ROUTE)
                })
            })
    } else {
        None
    };
    if approval_failure.as_ref().is_some_and(|failure| failure.code == "invalid_request") {
        return approval_failure;
    }
    let bounds_failure = if fields.has("approval_timeout_seconds") && permissions != Some("user_cli") {
        if fields.seconds("approval_timeout_seconds").is_err() {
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
    if fields.has("resume_session_id") && fields.persistent() == Ok(false) {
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
    let fields = Fields(frame);
    let permissions = fields.str("permissions");
    let scoped = matches!(permissions, Some("user_cli" | "app_tools"))
        || fields.has("app_tools")
        || fields.has("system_prompt")
        || fields.has(REMOVED_ATTESTATION)
        || fields.has(crate::rules::turn_limit::FEATURE)
        || fields
            .get("native_tools")
            .is_some_and(|tools| !tools.as_array().is_some_and(Vec::is_empty))
        || fields.has("artifact_dir")
        || fields.has("approval_policy")
        || fields.has("approval_timeout_seconds")
        || fields.has("output_schema")
        || fields.has("reports")
        || fields
            .get("answer_deltas")
            .is_some_and(|value| value != &Value::Bool(false));
    // Keep selector errors attributable until the operation applies stop precedence.
    // Placeholder selector values cannot reach launch when selector_failure is set.
    let parsed = (|| {
        Ok::<_, ()>(RunFrame {
            run_id: run_id.clone(),
            provider,
            cwd: fields.string("cwd").ok_or(())?,
            prompt: fields.string("prompt").ok_or(())?,
            selection: ModelSelection::parse(frame)?,
            model_family: family_selection(frame, provider)?,
            permissions: if scoped {
                permissions.unwrap_or_default().to_owned()
            } else {
                permissions.ok_or(())?.to_owned()
            },
            event_window: fields.get("event_window").cloned(),
            workspace_trusted: fields.is_true("workspace_trusted"),
            approval_policy: fields.string("approval_policy"),
            approval_timeout_seconds: fields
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
