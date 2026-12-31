//! What a session is opened with, checked from its frame.

use crate::system::policy::LocalOnly;
use super::*;
use crate::rules::check::chat;
use crate::rules::run_rules::table;
use crate::rules::sub_agents::SubAgents;

pub(super) fn invalid() -> Failure {
    Failure::invalid_frame()
}

pub(super) fn identifier(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|value| chat::is_identifier(value))
        .ok_or_else(invalid)
}

pub(super) fn mode_request(frame: &Map<String, Value>) -> Result<(&str, bool)> {
    let mode = identifier(frame.get("approval_mode").ok_or_else(invalid)?)?;
    let acknowledged = match frame.get("acknowledge_unrestricted") {
        Some(value) => value.as_bool().ok_or_else(invalid)?,
        None => false,
    };
    Ok((mode, acknowledged))
}

pub(super) fn require_mode_mapping(mode: &str, mapped: &[&str]) -> Result<()> {
    if evidence::permission_mode_feature(mode).is_some() && !mapped.contains(&mode) {
        return Err(Failure::unsupported(
            "The adapter does not implement the requested approval mode.",
        ));
    }
    Ok(())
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

pub(crate) struct OpenSession {
    pub(crate) cwd: String,
    pub(crate) executable: Option<Vec<String>>,
    pub(crate) mode: String,
    pub(crate) selection: ModelSelection,
    /// The Codex short name the connection resolves before the thread opens.
    pub(crate) family: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) resume: Option<String>,
    pub(crate) ephemeral: bool,
    pub(crate) trust_workspace: bool,
    pub(crate) environment: Vec<(OsString, OsString)>,
    pub(super) startup: f64,
    pub(super) turn: Option<f64>,
    pub(super) idle: Option<f64>,
    pub(super) approval_timeout: Option<f64>,
    pub(super) approval_policy: Option<String>,
    /// Approval events name the decision the policy gives.
    pub(super) policy_decision: bool,
    pub(crate) child_requests: authority::ChildRequests,
    /// The SDK accepts turns the CLI starts by itself.
    pub(crate) provider_turns: bool,
    /// The SDK accepts context and compaction events.
    pub(crate) context_events: bool,
    /// The context window, in tokens, the app asked the CLI to work with.
    pub(crate) context_window: Option<u64>,
    pub(crate) sub_agents: SubAgents,
    /// The decision every process of the session starts under.
    pub(crate) local_only: LocalOnly,
    /// The app server of an app-only session.
    pub(super) app_tools: Option<Arc<claude_session::app_tools::Config>>,
}

/// The members a frame has to have, and their types. Which values are allowed
/// is for the check to say.
fn readable(frame: &Map<String, Value>) -> Result<()> {
    let typed = |keys: &[&str], fits: fn(&Value) -> bool| {
        keys.iter().all(|key| frame.get(*key).is_none_or(fits))
    };
    let present = |keys: &[&str]| keys.iter().all(|key| frame.contains_key(*key));
    let app_only = frame.get("permissions").and_then(Value::as_str) == Some("app_tools");
    let readable = present(table::CHAT_REQUIRED)
        && (app_only || present(table::CHAT_USER_REQUIRED))
        && typed(
        &["workspace_trusted", "trust_workspace", "acknowledge_unrestricted"],
        Value::is_boolean,
    ) && typed(
        &["permissions", "approval_mode", "session", "resume_session_id", "title"],
        Value::is_string,
    ) && typed(&["model", "effort"], |value| value.is_string() || value.is_null())
        && typed(
            &[
                "startup_timeout_seconds",
                "turn_deadline_seconds",
                "approval_timeout_seconds",
                "idle_close_seconds",
            ],
            Value::is_number,
        )
        && typed(&["context_window"], Value::is_number)
        && typed(&["env_passthrough"], |value| {
            value
                .as_array()
                .is_some_and(|names| names.iter().all(Value::is_string))
        })
        && protocol::executable(frame.get("executable")).is_ok();
    if readable { Ok(()) } else { Err(invalid()) }
}

/// A run through this session was refused before; a chat takes no key.
fn takes_no_key(provider: Provider, frame: &Map<String, Value>) -> Result<()> {
    if frame.contains_key("auth") {
        crate::rules::api_key::check(crate::rules::api_key::Route {
            provider: Some(provider),
            chat: true,
            permissions: "user_cli",
            app_tools: false,
            images: false,
            usage_guard: false,
            native_tools: false,
        })?;
    }
    Ok(())
}

impl OpenSession {
    pub(super) fn parse(
        provider: Provider,
        frame: Map<String, Value>,
        one_turn: bool,
        local_only: LocalOnly,
    ) -> Result<Self> {
        if frame.contains_key(crate::wire::protocol::REMOVED_ATTESTATION) {
            return Err(invalid());
        }
        readable(&frame)?;
        takes_no_key(provider, &frame)?;
        let optional = |key| protocol::string_if_present(&frame, key).map_err(|()| invalid());
        // A run that uses this session had its settings asked as a run.
        let app_tools = if one_turn {
            None
        } else {
            claude_session::app_tools::session_config(provider, &frame)?
        };
        let mode = match app_tools {
            Some(_) => "ask",
            None => frame.get("approval_mode").and_then(Value::as_str).ok_or_else(invalid)?,
        };
        let title = optional("title")?;
        let resume = optional("resume_session_id")?;
        let ephemeral = optional("session")?.as_deref() == Some("ephemeral");
        let retention = if resume.is_some() {
            "resume"
        } else if ephemeral {
            "ephemeral"
        } else {
            "persistent"
        };
        // The check of a chat has judged its policy.
        let approval_policy = if one_turn {
            checked_policy(provider, &frame, mode, retention)?
        } else {
            optional("approval_policy")?
        };
        let executable = protocol::executable(frame.get("executable")).map_err(|()| invalid())?;
        let names = match frame.get("env_passthrough") {
            Some(names) => serde_json::from_value(names.clone()).map_err(|_| invalid())?,
            None => Vec::new(),
        };
        let environment = if app_tools.is_some() {
            // The app route builds its own restricted environment.
            Vec::new()
        } else {
            user_cli::launch_environment(&crate::system::platform::environment(), &names)?
        };
        let (selection, family) = protocol::model_choice(&frame, provider).map_err(|()| invalid())?;
        let cwd = frame
            .get("cwd")
            .and_then(Value::as_str)
            .and_then(|path| crate::system::platform::resolve(Path::new(path)).ok())
            .filter(|path| path.is_dir())
            .ok_or_else(Failure::missing_directory)?;
        Ok(Self {
            local_only,
            cwd: cwd.into_os_string().into_string().map_err(|_| invalid())?,
            executable,
            mode: mode.to_owned(),
            selection,
            family,
            title,
            resume,
            ephemeral,
            trust_workspace: frame.get("trust_workspace") == Some(&Value::Bool(true)),
            environment,
            startup: seconds(&frame, "startup_timeout_seconds")?.unwrap_or(120.0),
            turn: seconds(&frame, "turn_deadline_seconds")?,
            idle: seconds(&frame, "idle_close_seconds")?,
            approval_timeout: seconds(&frame, "approval_timeout_seconds")?,
            child_requests: match frame.get("agent_approvals") {
                None | Some(Value::Bool(false)) => authority::ChildRequests::AsBefore,
                Some(Value::Bool(true)) if approval_policy.is_some() => {
                    authority::ChildRequests::Named
                }
                Some(Value::Bool(true)) => authority::ChildRequests::Detached,
                Some(_) => return Err(invalid()),
            },
            approval_policy,
            policy_decision: switch(&frame, approval::POLICY_DECISION)?,
            app_tools: app_tools.map(Arc::new),
            sub_agents: sub_agents(provider, &frame)?,
            provider_turns: switch(&frame, "provider_turns")?,
            context_events: switch(&frame, "context_events")?,
            // A run has no such setting; the chat check has judged the value.
            context_window: frame.get("context_window").filter(|_| !one_turn).and_then(Value::as_u64),
        })
    }
}

/// An opt-in of the SDK; absent is off.
fn switch(frame: &Map<String, Value>, name: &str) -> Result<bool> {
    match frame.get(name) {
        None => Ok(false),
        Some(value) => value.as_bool().ok_or_else(invalid),
    }
}

/// The setting, which the check of the chat has judged. It needs the frames
/// that name a child's approval and the CLI's own turns.
fn sub_agents(provider: Provider, frame: &Map<String, Value>) -> Result<SubAgents> {
    let wanted = chat::sub_agents(provider, frame).ok_or_else(invalid)?;
    let opted = |name| frame.get(name) == Some(&Value::Bool(true));
    if wanted != SubAgents::Native && !(opted("agent_approvals") && opted("provider_turns")) {
        return Err(invalid());
    }
    Ok(wanted)
}

/// The approval policy the request may use on this route.
fn checked_policy(
    provider: Provider,
    frame: &Map<String, Value>,
    mode: &str,
    retention: &str,
) -> std::result::Result<Option<String>, Failure> {
    approval::check_policy_or_fixture(
        crate::system::platform::current(),
        frame.get("approval_policy"),
        "run",
        provider.name(),
        mode,
        retention,
        || approval::policy_fixture(frame),
    )
}
