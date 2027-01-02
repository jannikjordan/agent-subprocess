//! `compact()` of a restricted chat: a `run` frame that asks for it instead of
//! a prompt. The core owns every rule and text of it. It writes Claude's
//! command; Codex is asked by a request of its own.

use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::wire::protocol::RunFrame;
use serde_json::{Map, Value};

/// The core takes `compact` in a `run` frame.
pub(crate) const FEATURE: &str = "run_compact";
/// The member of the `run` frame.
pub(crate) const MEMBER: &str = "compact";
/// What the CLI is sent, and nothing else.
pub(crate) const COMMAND: &str = "/compact";

const OTHER_SETTINGS: &str = "compact() takes a persistent prompt_only chat and no other run option.";
const NOT_COMPACTED: &str = "Claude did not compact the chat.";
const CODEX_NOT_COMPACTED: &str = "Codex did not compact the chat.";
const TAKEN_AS_TEXT: &str = "Claude did not compact the chat: it took the command as a prompt, \
    which cost a model request and now stands in the chat.";
const UNPROVEN: &str = "Claude did not prove that only its own compact command can run";

/// The prompt that the core writes for a frame that asks to compact, so that
/// the rules of the settings judge what the CLI is sent.
pub(crate) fn written(frame: &Map<String, Value>) -> Option<Value> {
    (frame.get(MEMBER) == Some(&Value::Bool(true))).then(|| COMMAND.into())
}

/// The prompt of a run frame, or None for a frame that names a prompt beside
/// the request to compact, or none where one is due.
pub(crate) fn prompt(frame: &Map<String, Value>, compact: bool) -> Option<String> {
    match compact {
        true => (!frame.contains_key("prompt")).then(|| COMMAND.to_owned()),
        false => frame.get("prompt").and_then(Value::as_str).map(str::to_owned),
    }
}

/// Refuse what `compact()` cannot be combined with, before anything starts.
pub(crate) fn check(request: &RunFrame) -> Result<(), Failure> {
    let plain = request.permissions == "prompt_only"
        && request.persistent
        && request.resume_session_id.is_some()
        && request.images.is_empty()
        && !request.uses_native_tools()
        && request.app_tools.is_none()
        && request.max_turns.is_none()
        && request.usage_guard.is_none()
        && request.output_schema.is_none()
        && request.reports.is_none()
        && !request.answer_deltas
        && !request.run_usage
        && !request.inventory_events
        && !request.workspace_trusted
        && request.approval_policy.is_none()
        && request.approval_timeout_seconds.is_none()
        && request.auth.is_subscription();
    if plain { Ok(()) } else { Err(Failure::unsupported(OTHER_SETTINGS)) }
}

/// Anything that says more than Claude's own command can run, outside "local
/// calls only", which refuses in its own words.
pub(crate) fn refused(rule: &str) -> Failure {
    Failure::unsupported(&format!("compact() was refused: {rule}."))
}

pub(crate) fn unproven() -> Failure {
    refused(UNPROVEN)
}

/// Nothing proves a compaction of this chat. `as_text` says that the model
/// answered the command, which the app has to know about its chat and budget.
/// Codex is sent no command, so only Claude can do that.
pub(crate) fn not_compacted(provider: Provider, as_text: bool) -> Failure {
    let text = match provider {
        Provider::Claude if as_text => TAKEN_AS_TEXT,
        Provider::Claude => NOT_COMPACTED,
        Provider::Codex => CODEX_NOT_COMPACTED,
    };
    Failure::new("provider_error", text)
}
