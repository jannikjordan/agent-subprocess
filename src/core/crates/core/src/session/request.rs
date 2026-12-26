//! What a session is opened with, checked from its frame.

use super::*;

pub(super) fn invalid() -> Failure {
    Failure::invalid_frame()
}

pub(super) fn identifier(value: &Value) -> Result<&str> {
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

pub(super) fn mode_request(frame: &Map<String, Value>) -> Result<(&str, bool)> {
    let mode = identifier(frame.get("approval_mode").ok_or_else(invalid)?)?;
    let acknowledged = match frame.get("acknowledge_unrestricted") {
        Some(value) => value.as_bool().ok_or_else(invalid)?,
        None => false,
    };
    Ok((mode, acknowledged))
}

pub(super) fn validate_mode(provider: Provider, mode: &str, acknowledged: bool) -> Result<()> {
    if matches!(mode, "ask" | "accept_edits" | "plan") {
        return Ok(());
    }
    if !evidence::permission_mode_feature(mode)
        .is_some_and(|feature| evidence::supports(provider, feature))
    {
        return Err(Failure::unsupported(
            "The provider does not offer the requested approval mode.",
        ));
    }
    if mode == "full_access" && !acknowledged {
        return Err(Failure::new(
            "permission_denied",
            "Full access requires an explicit acknowledgement on this request.",
        )
        .with_reason("unrestricted_ack_required"));
    }
    Ok(())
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
    pub(crate) child_requests: authority::ChildRequests,
    /// The app server of an app-only session.
    pub(super) app_tools: Option<Arc<claude_session::app_tools::Config>>,
}

impl OpenSession {
    /// Check the consent settings of a `user_cli` session and return its mode.
    fn configured_mode(provider: Provider, frame: &Map<String, Value>) -> Result<&str> {
        if let Some(failure) = crate::rules::run_rules::native_tool_failure(
            frame.get("native_tools"),
            None,
            provider.name(),
            "user_cli",
            "ephemeral",
            false,
        ) {
            return Err(failure);
        }
        if frame.get("permissions").and_then(Value::as_str) != Some("user_cli")
            || frame.get("workspace_trusted").and_then(Value::as_bool) != Some(true)
            || frame
                .get("trust_workspace")
                .is_some_and(|value| !value.is_boolean())
        {
            return Err(invalid());
        }
        let (mode, acknowledged) = mode_request(frame)?;
        validate_mode(provider, mode, acknowledged)?;
        Ok(mode)
    }

    pub(super) fn parse(provider: Provider, frame: Map<String, Value>, one_turn: bool) -> Result<Self> {
        if frame.contains_key(crate::wire::protocol::REMOVED_ATTESTATION) {
            return Err(invalid());
        }
        let app_tools = claude_session::app_tools::session_config(provider, &frame)?;
        let mode = if app_tools.is_some() {
            "ask"
        } else {
            Self::configured_mode(provider, &frame)?
        };
        let optional = |key| protocol::string_if_present(&frame, key).map_err(|()| invalid());
        let title = optional("title")?;
        let resume = optional("resume_session_id")?;
        let ephemeral = match optional("session")?.as_deref() {
            None | Some("persistent") => false,
            Some("ephemeral") if title.is_none() && resume.is_none() => true,
            _ => return Err(invalid()),
        };
        if title.as_ref().is_some_and(String::is_empty)
            || resume.as_deref().is_some_and(|id| !is_session_id(id))
        {
            return Err(invalid());
        }
        let retention = if resume.is_some() {
            "resume"
        } else if ephemeral {
            "ephemeral"
        } else {
            "persistent"
        };
        let approval_policy = checked_policy(provider, &frame, mode, one_turn, retention)?;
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
        let selection = ModelSelection::parse(&frame).map_err(|()| invalid())?;
        validate_model_effort(provider, selection.model.as_deref(), selection.effort.as_deref())?;
        let cwd = frame
            .get("cwd")
            .and_then(Value::as_str)
            .and_then(|path| crate::system::platform::resolve(Path::new(path)).ok())
            .filter(|path| path.is_dir())
            .ok_or_else(Failure::missing_directory)?;
        Ok(Self {
            cwd: cwd.into_os_string().into_string().map_err(|_| invalid())?,
            executable,
            mode: mode.to_owned(),
            selection,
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
            app_tools: app_tools.map(Arc::new),
        })
    }
}

/// The approval policy the request may use on this route.
fn checked_policy(
    provider: Provider,
    frame: &Map<String, Value>,
    mode: &str,
    one_turn: bool,
    retention: &str,
) -> std::result::Result<Option<String>, Failure> {
    let policy_operation = if one_turn {
        "run"
    } else {
        "interactive"
    };
    approval::check_policy(
        frame.get("approval_policy"),
        policy_operation,
        provider.name(),
        mode,
        retention,
    )
    .or_else(|failure| {
        if failure.message
            == crate::rules::run_rules::policy_unavailable(
                policy_operation,
                provider.name(),
                crate::system::platform::current()
                    .map(|os| os.name())
                    .unwrap_or("unknown"),
                mode,
                retention,
                frame["approval_policy"].as_str().unwrap_or(""),
            )
            && (approval::policy_fixture(frame) || one_turn::fixture_enabled())
        {
            Ok(frame["approval_policy"].as_str().map(str::to_owned))
        } else {
            Err(failure)
        }
    })
}
