//! Recognizes what the model or a hook did, which the mode has none of.

use super::contradicted;
use crate::base::failure::Failure;
use crate::providers::codex_app_server::rpc::Message;

/// A tool the model used, which the mode has none of.
pub(super) fn used_tool() -> Failure {
    contradicted("Codex used a tool").defect()
}

/// What the model or a hook did, in any message about it.
pub(super) fn activity(message: &Message) -> Option<Failure> {
    match message {
        Message::Request { method, .. } => {
            (method.starts_with("item/") || method.starts_with("mcpServer/")).then(used_tool)
        }
        Message::Notification { method, params } => match method.as_str() {
            "hook/started" => Some(contradicted("Codex ran a hook")),
            "item/started" | "item/completed" => {
                match params.as_ref().and_then(|params| params["item"]["type"].as_str()) {
                    Some("userMessage" | "reasoning" | "agentMessage" | "contextCompaction") => None,
                    Some("hookPrompt") => Some(contradicted("Codex ran a hook")),
                    _ => Some(used_tool()),
                }
            }
            method => {
                let answer = method.starts_with("item/agentMessage/") || method.starts_with("item/reasoning/");
                (method.starts_with("item/") && !answer).then(used_tool)
            }
        },
        _ => None,
    }
}
