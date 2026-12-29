//! Whether a chat is allowed, in the order an application sees the refusals:
//!
//! 1. the launch profile and its consent, raised as setting errors,
//! 2. native tools and the approval policy, raised as session errors,
//! 3. what the request frame can carry and which approval mode the provider
//!    takes, as the failed result of the session.
//!
//! Checks that need the machine or a CLI stay with the session.

use super::setting::Setting;
use super::{Checked, Selection, app_tools, invalid, provider, tools};
use crate::base::failure::Failure;
use crate::providers::{Provider, is_session_id, validate_model_effort};
use crate::rules::evidence;
use crate::rules::refusal::{RaiseAs, Refusal};
use crate::rules::run_rules::{self, table};
use crate::rules::sub_agents::{self, SubAgents};
use crate::screening::user_cli;
use crate::session::approval;
use crate::system::platform::Platform;
use serde_json::{Map, Value};
use std::collections::HashSet;

/// The refusal of a chat with these settings, or None.
pub(crate) fn check_chat(chat: &Selection) -> Option<Refusal> {
    refused(chat).err()
}

/// The refusal of the chat an `open_session` frame asks for. Every one asks
/// here, whatever an SDK checked before.
pub(crate) fn check_open_session(provider: Provider, frame: &Map<String, Value>) -> Option<Refusal> {
    let mut chat = Selection::of_open_session(provider.name(), frame);
    chat.policy_fixture = approval::policy_fixture(frame);
    check_chat(&chat)
}

/// The `sub_agents` setting of an `open_session` frame. None for a value it
/// does not take.
pub(crate) fn sub_agents(provider: Provider, frame: &Map<String, Value>) -> Option<SubAgents> {
    SubAgents::read(Selection::of_open_session(provider.name(), frame).get("sub_agents"))
}

fn refused(chat: &Selection) -> Result<(), Refusal> {
    let raise = |raise_as| move |failure| Refusal { raise_as, failure };
    launch(chat).map_err(raise(RaiseAs::Setting))?;
    let session = raise(RaiseAs::Session);
    native_tools(chat).map_err(session)?;
    policy(chat).map_err(session)?;
    let result = raise(RaiseAs::Result);
    encodable(chat).map_err(result)?;
    mode_offered(chat).map_err(result)?;
    launchable(chat).map_err(result)?;
    context_window(chat).map_err(result)
}

fn app_only(chat: &Selection) -> bool {
    chat.get("permissions").eq_text("app_tools")
}

/// The app profile's shape, or the consent of a `user_cli` chat.
fn launch(chat: &Selection) -> Checked {
    let wanted = chat.get("sub_agents");
    if SubAgents::read(wanted).is_none() {
        return Err(invalid(sub_agents::INVALID));
    }
    if app_only(chat) && !wanted.is_null() {
        return Err(Failure::unsupported(sub_agents::APP_ONLY));
    }
    if !app_only(chat) {
        app_tools::outside_profile(chat)?;
        if chat.get("permissions").eq_text("user_cli")
            && *chat.get("workspace_trusted") != Setting::Bool(true)
        {
            return Err(invalid(table::CHAT_CONSENT));
        }
        return Ok(());
    }
    if !chat.get("provider").eq_text("claude") {
        return Err(Failure::unsupported(table::CHECK_APP_TOOLS_PROVIDER));
    }
    let named = [
        "resume_session_id",
        "title",
        "env_passthrough",
        "trust_workspace",
        "approval_policy",
        "approval_timeout_seconds",
    ]
    .into_iter()
    .any(|name| !chat.get(name).is_null());
    if named
        || !chat.get("session").eq_text("ephemeral")
        || !chat.get("approval_mode").eq_text("ask")
        || *chat.get("workspace_trusted") != Setting::Bool(false)
        || *chat.get("acknowledge_unrestricted") != Setting::Bool(false)
        || *chat.get("native_tools") != Setting::Tuple(Vec::new())
    {
        return Err(Failure::unsupported(table::CHAT_APP_SHAPE));
    }
    app_tools::chat(chat.get("app_tools"))?;
    app_tools::system_prompt(chat.get("system_prompt"))
}

/// A chat takes no native tool: its route is the configured one.
fn native_tools(chat: &Selection) -> Checked {
    let tools = tools(chat)?;
    let provider = chat.get("provider").text().unwrap_or_default();
    run_rules::tool_failure(&tools, provider, "user_cli", "ephemeral", false, chat.platform)
        .map_or(Ok(()), Err)
}

fn policy(chat: &Selection) -> Checked {
    let retention = if chat.get("resume_session_id").truthy() {
        "resume"
    } else {
        chat.get("session").text().unwrap_or_default()
    };
    let mode = chat.get("approval_mode").text().unwrap_or_default();
    approval::check_policy_or_fixture(
        chat.platform,
        approval::policy_value(chat.get("approval_policy")).as_ref(),
        "interactive",
        chat.get("provider").text().unwrap_or_default(),
        mode,
        retention,
        || chat.policy_fixture,
    )
    .map(drop)
}

/// What stops the request frame from being written, in the order an SDK
/// builds it.
fn encodable(chat: &Selection) -> Checked {
    let null = |name| chat.get(name).is_null();
    let permissions = chat.get("permissions");
    if !permissions.eq_text("user_cli") && !app_only(chat) {
        return Err(invalid(table::CHAT_PERMISSIONS));
    }
    if !matches!(chat.get("trust_workspace"), Setting::Null | Setting::Bool(_)) {
        return Err(invalid(table::CHAT_WORKSPACE_TRUST));
    }
    if !chat.get("approval_mode").text().is_some_and(is_identifier) {
        return Err(invalid(table::CHAT_MODE_IDENTIFIER));
    }
    if !null("resume_session_id") && !chat.get("resume_session_id").text().is_some_and(is_session_id)
    {
        return Err(invalid(table::CHAT_NATIVE_ID));
    }
    let title = chat.get("title");
    if !title.is_null() && (!title.is_text() || title.text() == Some("")) {
        return Err(invalid(table::CHAT_TITLE));
    }
    retention(chat)?;
    if provider(chat).is_none() {
        return Err(Failure::unsupported(table::CHECK_PROVIDER_LAUNCH));
    }
    if chat.get("cwd").path().is_none() {
        return Err(invalid(table::CHECK_WORKING_DIRECTORY));
    }
    for (name, message) in [
        ("model", table::CHECK_MODEL_TEXT),
        ("effort", table::CHECK_EFFORT_TEXT),
    ] {
        if !null(name) && !chat.get(name).is_text() {
            return Err(invalid(message));
        }
    }
    if !matches!(chat.get("model_literal"), Setting::Bool(_)) {
        return Err(invalid(table::CHECK_MODEL_LITERAL));
    }
    deadlines(chat)?;
    env_names(chat.get("env_passthrough"))?;
    if !app_only(chat) && !matches!(chat.get("acknowledge_unrestricted"), Setting::Bool(_)) {
        return Err(invalid(table::CHAT_ACKNOWLEDGEMENT));
    }
    let unencodable = ["cwd", "title", "model", "effort"]
        .iter()
        .any(|name| matches!(chat.get(name), Setting::Invalid { unencodable: true, .. }));
    if unencodable {
        return Err(invalid(table::CHECK_UNENCODABLE));
    }
    Ok(())
}

fn retention(chat: &Selection) -> Checked {
    let session = chat.get("session");
    if !session.eq_text("persistent") && !session.eq_text("ephemeral") {
        return Err(invalid(table::CHAT_RETENTION));
    }
    if session.eq_text("ephemeral")
        && !(chat.get("resume_session_id").is_null() && chat.get("title").is_null())
    {
        return Err(invalid(table::CHAT_RESUME_RETENTION));
    }
    Ok(())
}

fn deadlines(chat: &Selection) -> Checked {
    let unusable = [
        "startup_timeout_seconds",
        "turn_deadline_seconds",
        "approval_timeout_seconds",
        "idle_close_seconds",
    ]
    .iter()
    .any(|name| {
        let value = chat.get(name);
        !value.is_null() && value.seconds().is_none()
    });
    if unusable {
        return Err(run_rules::validation_failure("deadline"));
    }
    Ok(())
}

/// Distinct variable names, in a list or tuple.
fn env_names(value: &Setting) -> Checked {
    let names = match value {
        Setting::Null => return Ok(()),
        Setting::List(names) | Setting::Tuple(names) if names.len() <= table::MAX_ENV_NAMES => names,
        _ => return Err(invalid(table::CHAT_ENV_NAMES)),
    };
    let mut seen = HashSet::new();
    if names.iter().all(|name| {
        name.text()
            .is_some_and(|name| user_cli::is_env_name(name) && seen.insert(name))
    }) {
        Ok(())
    } else {
        Err(invalid(table::CHAT_ENV_NAMES))
    }
}

/// The approval mode the request names, for a chat of the `user_cli` profile.
fn mode_offered(chat: &Selection) -> Checked {
    match (app_only(chat), provider(chat), chat.get("approval_mode").text()) {
        (false, Some(provider), Some(mode)) => validate_mode(
            provider,
            mode,
            *chat.get("acknowledge_unrestricted") == Setting::Bool(true),
        ),
        _ => Ok(()),
    }
}

/// What the launch refuses without a look at the machine or a CLI: reserved
/// variables, and the model and effort names.
fn launchable(chat: &Selection) -> Checked {
    if !app_only(chat)
        && let Setting::List(names) | Setting::Tuple(names) = chat.get("env_passthrough")
    {
        let names: Vec<String> = names
            .iter()
            .filter_map(|name| name.text().map(str::to_owned))
            .collect();
        user_cli::passthrough_names(&names, chat.platform == Some(Platform::Win32))?;
    }
    // A name sent as its length is too long to be one.
    let name = |setting| match chat.get(setting) {
        Setting::Long { .. } => Some(""),
        other => other.text(),
    };
    provider(chat).map_or(Ok(()), |provider| {
        validate_model_effort(provider, name("model"), name("effort"))
    })
}

/// The window the CLI is told to work with, judged before it starts.
fn context_window(chat: &Selection) -> Checked {
    match chat.get("context_window") {
        Setting::Null => Ok(()),
        &Setting::Integer(tokens) if tokens > 0 => {
            if provider(chat) == Some(Provider::Claude) && tokens < table::CLAUDE_CONTEXT_WINDOW_MINIMUM {
                Err(Failure::unsupported(table::CHAT_CONTEXT_WINDOW_SMALL))
            } else {
                Ok(())
            }
        }
        _ => Err(invalid(table::CHAT_CONTEXT_WINDOW)),
    }
}

/// A name of the wire's open identifiers, such as an approval mode.
pub(crate) fn is_identifier(value: &str) -> bool {
    let name = value
        .strip_prefix("--")
        .or_else(|| value.strip_prefix('-'))
        .unwrap_or(value);
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

/// A mode the provider offers, with the consent full access needs. The session
/// asks it again when the mode is switched.
pub(crate) fn validate_mode(
    provider: Provider,
    mode: &str,
    acknowledged: bool,
) -> Result<(), Failure> {
    if matches!(mode, "ask" | "accept_edits" | "plan") {
        return Ok(());
    }
    if !evidence::permission_mode_feature(mode)
        .is_some_and(|feature| evidence::supports(provider, feature))
    {
        return Err(Failure::unsupported(table::CHAT_MODE_UNOFFERED));
    }
    if mode == "full_access" && !acknowledged {
        return Err(
            Failure::new("permission_denied", table::CHAT_ACKNOWLEDGEMENT_REQUIRED)
                .with_reason("unrestricted_ack_required"),
        );
    }
    Ok(())
}
