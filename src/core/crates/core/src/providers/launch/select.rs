//! Checks request settings and picks the command line they ask for.

use super::Launch;
use super::claude::claude_launch;
use super::codex::{codex_run_launch, config_path, workspace_has_codex_config};
use crate::base::failure::Failure;
use crate::providers::{Permission, Provider, Session};
use crate::rules::evidence;
use crate::system::platform::{self, Platform};
use std::path::Path;

/// Request settings that select the provider command line.
pub struct Settings<'a> {
    pub provider: Provider,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub permissions: &'a str,
    pub persistent: bool,
    pub resume_session_id: Option<&'a str>,
}

/// Whether `value` is a UUID in canonical lowercase form, the only session
/// reference a run accepts: names and paths never reach the CLI.
pub fn is_session_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

/// True for a plain model, effort or native identifier.
pub fn is_token(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && rest.len() <= 199
        && rest
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:/+-".contains(byte))
}

/// The longest suffix of a model ID that names a variant of the model.
const VARIANT: usize = 16;

/// Split a model ID from its variant suffix, such as the `1m` of `[1m]`: a few
/// letters and digits in brackets. No variant is known here by name.
pub(crate) fn split_variant(value: &str) -> (&str, Option<&str>) {
    value
        .strip_suffix(']')
        .and_then(|value| value.rsplit_once('['))
        .filter(|(_, variant)| {
            (1..=VARIANT).contains(&variant.len())
                && variant.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        .map_or((value, None), |(base, variant)| (base, Some(variant)))
}

pub(crate) fn is_model_token(provider: Provider, value: &str) -> bool {
    let base = match provider {
        Provider::Claude => split_variant(value).0,
        Provider::Codex => value,
    };
    value.len() <= 200 && is_token(base)
}

pub(crate) fn validate_model_effort(
    provider: Provider,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(), Failure> {
    if model.is_some_and(|model| !is_model_token(provider, model))
        || effort.is_some_and(|effort| !is_token(effort))
    {
        return Err(Failure::invalid_request("Model or effort is not a valid identifier."));
    }
    Ok(())
}

/// Validate run selectors without inspecting the workspace or starting a CLI.
pub(crate) fn select_run<'a>(
    settings: &Settings<'a>,
    schema: bool,
) -> Result<(Permission, Session<'a>), Failure> {
    if !schema {
        validate_model_effort(settings.provider, settings.model, settings.effort)?;
    }
    let permissions = match settings.permissions {
        "prompt_only" => Permission::PromptOnly,
        "workspace_read" => Permission::WorkspaceRead,
        _ => {
            return Err(Failure::new(
                if schema {
                    "invalid_request"
                } else {
                    "unsupported_setting"
                },
                "Unknown permission profile.",
            ));
        }
    };
    if !schema
        && permissions == Permission::WorkspaceRead
        && platform::current() != Some(Platform::Darwin)
    {
        return Err(Failure::unsupported("Workspace-only reads are supported on macOS."));
    }
    Ok((permissions, run_session(settings)?))
}

/// Apply workspace policy and build the provider command from validated selectors.
pub(crate) fn run_launch(
    settings: &Settings<'_>,
    cwd: &Path,
    (permissions, session): (Permission, Session<'_>),
) -> Result<Launch, Failure> {
    if session != Session::Ephemeral && !evidence::supports(settings.provider, evidence::SESSION) {
        return Err(Failure::unsupported("This provider does not support persistent sessions."));
    }
    let model = settings.model.filter(|model| !model.is_empty());
    let effort = settings.effort.filter(|effort| !effort.is_empty());
    match settings.provider {
        Provider::Codex => {
            if workspace_has_codex_config(cwd) {
                return Err(Failure::new(
                    "permission_denied",
                    "Choose a workspace without project Codex configuration.",
                ));
            }
            Ok(codex_run_launch(
                permissions,
                model,
                effort,
                config_path(cwd)?,
                session,
            ))
        }
        Provider::Claude => Ok(claude_launch(permissions, model, effort, "text", session)),
    }
}

/// Parse retention and resume selectors before checking provider evidence.
fn run_session<'a>(settings: &Settings<'a>) -> Result<Session<'a>, Failure> {
    let session = match (settings.persistent, settings.resume_session_id) {
        (false, None) => return Ok(Session::Ephemeral),
        (false, Some(_)) => {
            return Err(Failure::invalid_request("Resuming a session needs a persistent session."));
        }
        (true, None) => Session::Persistent,
        (true, Some(id)) if is_session_id(id) => Session::Resume(id),
        (true, Some(_)) => {
            return Err(Failure::invalid_request("A session ID must be a lowercase UUID."));
        }
    };
    Ok(session)
}

/// Exhaustive launch policy for the private one-turn fixture. Restricted permissions stay closed.
pub(crate) enum RunLaunch<'a> {
    Restricted(Permission, Session<'a>),
    Configured,
}

impl<'a> RunLaunch<'a> {
    pub(crate) fn select(
        request: &'a crate::wire::protocol::RunFrame,
        consent: bool,
    ) -> Result<Self, crate::base::failure::Failure> {
        if request.permissions != "user_cli" {
            return select_run(
                &Settings {
                    provider: request.provider,
                    model: request.selection.model.as_deref(),
                    effort: request.selection.effort.as_deref(),
                    permissions: &request.permissions,
                    persistent: request.persistent,
                    resume_session_id: request.resume_session_id.as_deref(),
                },
                false,
            )
            .map(|(permission, session)| Self::Restricted(permission, session));
        }
        if request
            .event_window
            .as_ref()
            .is_some_and(|window| crate::wire::protocol::validate_event_window(window).is_err())
        {
            return Err(crate::base::failure::Failure::invalid_frame());
        }
        if !consent {
            return Err(crate::base::failure::Failure::invalid_frame());
        }
        if let Some(failure) = crate::run::operation::configured_feature_refusal(request) {
            return Err(failure);
        }
        if request.persistent || request.resume_session_id.is_some() {
            return Err(crate::base::failure::Failure::unsupported(
                crate::rules::run_rules::CONFIGURED_SHAPE,
            ));
        }
        validate_model_effort(
            request.provider,
            request.selection.model.as_deref(),
            request.selection.effort.as_deref(),
        )?;
        Ok(Self::Configured)
    }
}
