//! What one stream record of the CLI says about calls.

use super::*;

pub(in super::super) fn stream_continuation(kind: &str) -> bool {
    matches!(
        kind,
        "content_block_start"
            | "content_block_delta"
            | "content_block_stop"
            | "message_delta"
            | "message_stop"
    )
}

/// The message a record belongs to, or a result's own ID.
pub(super) fn record_id(frame: &Value) -> Option<&str> {
    match frame["type"].as_str()? {
        "system" | "result" => frame["uuid"].as_str(),
        "stream_event" if frame["event"]["type"] == "message_start" => {
            frame["event"]["message"]["id"].as_str()
        }
        "assistant" | "user" => frame["message"]["id"].as_str(),
        _ => None,
    }
}

/// The call that a heartbeat belongs to. Claude sends them while a call stays
/// open for long, with the call as parent and an ID derived from it.
pub(super) fn heartbeat(frame: &Value) -> Option<&str> {
    if frame["type"] != "tool_progress" || frame["heartbeat"] != true {
        return None;
    }
    let call = frame["parent_tool_use_id"].as_str()?;
    let number = frame["tool_use_id"]
        .as_str()?
        .strip_prefix(call)?
        .strip_prefix("-heartbeat-")?;
    (!number.is_empty() && number.bytes().all(|digit| digit.is_ascii_digit())).then_some(call)
}

pub(super) fn blocks(frame: &Value) -> impl Iterator<Item = &Value> {
    [&frame["message"], &frame["event"]["message"]]
        .into_iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .chain(frame["event"].get("content_block"))
}

/// Every call a record names. A result's denials are not among them: they can
/// repeat calls of earlier turns.
pub(super) fn call_ids(frame: &Value) -> impl Iterator<Item = &str> {
    blocks(frame)
        .flat_map(|block| {
            let key = match block["type"].as_str() {
                Some("tool_use") => "id",
                _ => "tool_use_id",
            };
            block.get(key)
        })
        .chain(frame.get("tool_use_id"))
        .chain(
            frame["preceding_tool_use_ids"]
                .as_array()
                .into_iter()
                .flatten(),
        )
        .filter_map(Value::as_str)
}
