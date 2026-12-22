//! Correlate Claude tool activity without publishing tool inputs or outputs.

use super::{APP_PREFIX, Config, app_name, mismatch};
use crate::failure::{Failure, Result};
use crate::protocol::{RunEvent, Writer};
use crate::tool_inventory;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

const MAX_CALLS: usize = 4096;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ToolEvent {
    name: String,
    call_id: String,
    phase: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
}

impl ToolEvent {
    pub(super) fn handed_over(app: &str, call_id: &str) -> Self {
        Self {
            name: app.to_owned(),
            call_id: call_id.to_owned(),
            phase: "call",
            is_error: None,
        }
    }
}

struct Call {
    name: String,
    /// The turn whose records announced this call.
    turn: u64,
    input: Option<String>,
    result: Option<(String, bool)>,
    denied: bool,
    /// The relay decided about this call. An ID authorizes one request.
    spent: bool,
    refused: bool,
    /// The app answered through the relay without an error.
    completed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Assistant,
    PartialAssistant,
    User,
}

/// Tool-use IDs in the order Claude's stdout announced them.
#[derive(Default)]
pub(super) struct Calls {
    items: HashMap<String, Call>,
    turn: u64,
}

impl Calls {
    /// IDs announced so far authorize nothing in the new turn.
    pub(super) fn begin_turn(&mut self) {
        self.turn += 1;
    }

    /// Spend an announced ID on one request for the same tool in this turn.
    pub(super) fn claim(&mut self, id: &str, app: &str) -> bool {
        let turn = self.turn;
        let Some(call) = self.items.get_mut(id).filter(|call| {
            call.turn == turn
                && call.name.strip_prefix(APP_PREFIX) == Some(app)
                && !call.spent
                && !call.denied
                && call.result.is_none()
        }) else {
            return false;
        };
        call.spent = true;
        true
    }

    /// Record how the relay answered a call that reached the app.
    pub(super) fn answered(&mut self, id: &str, app: &str, is_error: bool, writer: &Writer) {
        if let Some(call) = self.items.get_mut(id) {
            call.completed = !is_error;
        }
        Self::emit(writer, Some(app), id, "result", Some(is_error));
    }

    /// Report a request the relay kept from the app server. It spends the ID
    /// only for the tool that owns it.
    pub(super) fn refused(&mut self, id: &str, app: &str, writer: &Writer) {
        if let Some(call) = self.items.get_mut(id)
            && call.name.strip_prefix(APP_PREFIX) == Some(app)
        {
            call.spent = true;
            if std::mem::replace(&mut call.refused, true) {
                return;
            }
        }
        Self::emit(writer, Some(app), id, "denied", None);
    }

    /// Whether Claude already reported a result for the call.
    pub(super) fn settled(&self, id: &str) -> bool {
        self.items.get(id).is_some_and(|call| call.result.is_some())
    }

    pub(super) fn any(&self) -> bool {
        !self.items.is_empty()
    }

    pub(super) fn pending(&self) -> bool {
        self.items
            .values()
            .any(|call| call.result.is_none() && !call.denied)
    }

    pub(super) fn observe(
        &mut self,
        frame: &Value,
        config: &Config,
        writer: &Writer,
    ) -> Result<()> {
        let kind = frame["type"].as_str().unwrap_or_default();
        let bad = || Failure::protocol("Claude sent malformed app_tools call metadata.");
        if frame
            .get("parent_tool_use_id")
            .is_some_and(|id| !id.is_null())
        {
            return Err(mismatch("Claude reported an unexpected nested app_tools record.").into());
        }
        match kind {
            "assistant" | "user" => {
                if frame["message"]
                    .get("role")
                    .is_some_and(|role| role != kind)
                {
                    return Err(bad().into());
                }
                let origin = if kind == "assistant" {
                    Origin::Assistant
                } else {
                    Origin::User
                };
                if let Some(blocks) = frame["message"]["content"].as_array() {
                    for block in blocks {
                        self.block(block, config, writer, origin)?;
                    }
                } else if kind == "assistant" || !frame["message"]["content"].is_string() {
                    return Err(bad().into());
                }
            }
            "stream_event" => {
                let event = &frame["event"];
                match event["type"].as_str() {
                    Some("content_block_start") => self.block(
                        &event["content_block"],
                        config,
                        writer,
                        Origin::PartialAssistant,
                    )?,
                    Some("message_start") => {
                        if event["message"]
                            .get("role")
                            .is_some_and(|role| role != "assistant")
                        {
                            return Err(bad().into());
                        }
                        for block in event["message"]["content"].as_array().ok_or_else(bad)? {
                            self.block(block, config, writer, Origin::PartialAssistant)?;
                        }
                    }
                    Some(
                        "message_stop"
                        | "message_delta"
                        | "content_block_delta"
                        | "content_block_stop",
                    ) => {}
                    _ => return Err(bad().into()),
                }
            }
            "tool_progress" | "tool_use_summary" => {
                if kind == "tool_progress" {
                    let name = frame["tool_name"].as_str().ok_or_else(bad)?;
                    Self::tool(name, config)?;
                    let id = tool_inventory::label(&frame["tool_use_id"]).ok_or_else(bad)?;
                    if self.items.get(id).is_none_or(|call| call.name != name) {
                        return Err(bad().into());
                    }
                } else {
                    for id in frame["preceding_tool_use_ids"].as_array().ok_or_else(bad)? {
                        if !id.as_str().is_some_and(|id| self.items.contains_key(id)) {
                            return Err(bad().into());
                        }
                    }
                }
            }
            "result" => {
                if let Some(denials) = frame.get("permission_denials") {
                    for denied in denials.as_array().ok_or_else(bad)? {
                        let name = denied["tool_name"].as_str().ok_or_else(bad)?;
                        let id = tool_inventory::label(&denied["tool_use_id"]).ok_or_else(bad)?;
                        self.call(id, name, config, writer, true)?;
                    }
                }
                let timeout = frame["subtype"] == "error_mcp_timeout"
                    || frame["errors"]
                        .as_array()
                        .is_some_and(|errors| errors.iter().any(|error| error == "MCP_TIMEOUT"));
                if timeout {
                    return Err(Failure::new(
                        "provider_error",
                        "Claude reported an app MCP timeout.",
                    )
                    .with_reason("app_mcp_timeout")
                    .into());
                }
            }
            "system"
                if matches!(
                    frame["subtype"].as_str(),
                    Some("status" | "compact_boundary")
                ) => {}
            "control_request" | "system" => {
                return Err(mismatch(
                    "Claude reported unsupported app_tools control or system activity.",
                )
                .into());
            }
            _ => {
                return Err(
                    Failure::protocol("Claude sent an unknown app_tools turn record.").into(),
                );
            }
        }
        Ok(())
    }

    /// The relay decides about app tools. Any other unlisted tool ends the run.
    fn tool<'a>(name: &'a str, config: &Config) -> Result<Option<&'a str>> {
        if let Some(app) = name.strip_prefix(APP_PREFIX) {
            return Ok(Some(app));
        }
        if config.native_tools.iter().any(|allowed| allowed == name) {
            return Ok(None);
        }
        Err(mismatch("Claude attempted a tool outside the app_tools allowlists.").into())
    }

    fn block(
        &mut self,
        block: &Value,
        config: &Config,
        writer: &Writer,
        origin: Origin,
    ) -> Result<()> {
        let bad = || Failure::protocol("Claude sent malformed app_tools content or call metadata.");
        match block["type"].as_str() {
            Some("tool_use") if origin != Origin::User => {
                let name = block["name"].as_str().ok_or_else(bad)?;
                let id = tool_inventory::label(&block["id"]).ok_or_else(bad)?;
                let input = if origin == Origin::Assistant {
                    Some(fingerprint(
                        block
                            .get("input")
                            .filter(|input| input.is_object())
                            .ok_or_else(bad)?,
                    )?)
                } else {
                    None
                };
                let call = self.call(id, name, config, writer, false)?;
                if let Some(input) = input {
                    if call.input.as_ref().is_some_and(|prior| *prior != input) {
                        return Err(bad().into());
                    }
                    call.input = Some(input);
                }
            }
            Some("tool_result") if origin == Origin::User => {
                let id = tool_inventory::label(&block["tool_use_id"]).ok_or_else(bad)?;
                let call = self.items.get_mut(id).ok_or_else(bad)?;
                let error = match block.get("is_error") {
                    Some(error) => error.as_bool().ok_or_else(bad)?,
                    None => false,
                };
                let result = (fingerprint(block)?, error);
                if call.denied || call.result.as_ref().is_some_and(|prior| *prior != result) {
                    return Err(bad().into());
                }
                if !error && call.name.starts_with(APP_PREFIX) && !call.completed {
                    return Err(Failure::protocol(
                        "Claude reported success for an app call the app did not complete.",
                    )
                    .into());
                }
                call.result = Some(result);
            }
            Some("tool_use" | "tool_result") => return Err(bad().into()),
            Some("text" | "thinking" | "redacted_thinking") => {}
            Some(_) => {
                return Err(
                    mismatch("Claude reported an unsupported app_tools content block.").into(),
                );
            }
            None => return Err(bad().into()),
        }
        Ok(())
    }

    fn call(
        &mut self,
        id: &str,
        name: &str,
        config: &Config,
        writer: &Writer,
        denied: bool,
    ) -> Result<&mut Call> {
        let app = Self::tool(name, config)?;
        let new = !self.items.contains_key(id);
        if new && self.items.len() >= MAX_CALLS {
            return Err(
                Failure::protocol("Claude exceeded the app_tools call tracking limit.").into(),
            );
        }
        let turn = self.turn;
        let call = self.items.entry(id.to_owned()).or_insert_with(|| Call {
            name: name.to_owned(),
            turn,
            input: None,
            result: None,
            denied: false,
            spent: false,
            refused: false,
            completed: false,
        });
        if call.name != name || call.turn != turn {
            return Err(Failure::protocol(
                "Claude reused an app_tools call ID for a different tool or turn.",
            )
            .into());
        }
        if denied && call.result.as_ref().is_some_and(|(_, error)| !error) {
            return Err(Failure::protocol(
                "Claude denied a tool call after reporting its success.",
            )
            .into());
        }
        if denied {
            call.denied = true;
            if !std::mem::replace(&mut call.refused, true) {
                Self::emit(writer, app, id, "denied", None);
            }
        }
        Ok(call)
    }

    fn emit(
        writer: &Writer,
        app: Option<&str>,
        id: &str,
        phase: &'static str,
        is_error: Option<bool>,
    ) {
        // Claude can name any app tool. The event contract covers valid names.
        if let Some(app) = app.filter(|app| app_name(app)) {
            writer.event(RunEvent::AppTool(ToolEvent {
                name: app.to_owned(),
                call_id: id.to_owned(),
                phase,
                is_error,
            }));
        }
    }
}

fn fingerprint(value: &Value) -> Result<String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| Failure::protocol("Claude sent unserializable app_tools call data."))?;
    Ok(crate::claims::sha256::hex(bytes))
}
