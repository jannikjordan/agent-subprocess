//! Correlate Claude tool activity without publishing tool inputs or outputs.

use super::{Config, Events, app_name, mismatch};
use crate::base::failure::{Error, Failure, Result};
use crate::providers::claude_session::codec;
use crate::providers::session_events;
use crate::rules::tool_inventory;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

/// Calls Claude can announce in one turn.
const MAX_CALLS: usize = 4096;
/// IDs one process can leave behind for the checks of later turns.
const MAX_IDS: usize = 262_144;
const MAX_ID_BYTES: usize = 16 * 1024 * 1024;
const MAX_ID_LEN: usize = 256;

/// Retain each identifier once. Zero marks an ID that can never open a call.
#[derive(Default)]
struct Ids {
    owners: HashMap<String, u64>,
    bytes: usize,
}

impl Ids {
    fn remember(&mut self, id: &str, turn: u64) -> Result<()> {
        self.remember_with_limits(id, turn, MAX_IDS, MAX_ID_BYTES)
    }

    fn remember_with_limits(
        &mut self,
        id: &str,
        turn: u64,
        count: usize,
        bytes: usize,
    ) -> Result<()> {
        if id.is_empty() || id.len() > MAX_ID_LEN || id.chars().any(char::is_control) {
            return Err(Failure::protocol("Claude sent malformed app_tools call metadata.").into());
        }
        if self.owners.contains_key(id) {
            return Ok(());
        }
        if self.owners.len() >= count || self.bytes + id.len() > bytes {
            return Err(tracking_limit());
        }
        self.owners.insert(id.to_owned(), turn);
        self.bytes += id.len();
        Ok(())
    }
}

fn tracking_limit() -> Error {
    Failure::protocol("Claude exceeded the app_tools call tracking limit.").into()
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ToolEvent {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    call_id: String,
    phase: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
}

impl ToolEvent {
    pub(super) fn handed_over(server: Option<&str>, app: &str, call_id: &str) -> Self {
        Self {
            name: app.to_owned(),
            server: server.map(str::to_owned),
            call_id: call_id.to_owned(),
            phase: "call",
            is_error: None,
        }
    }

    /// The `tool_call` event of an interactive session, without tool content.
    pub(super) fn session_data(&self) -> Option<Value> {
        codec::id(&self.call_id.as_str().into()).ok()?;
        let status = match (self.phase, self.is_error) {
            ("call", _) => "started",
            ("denied", _) => "declined",
            (_, Some(true)) => "failed",
            _ => "completed",
        };
        let mut data = session_events::tool(&self.call_id, &self.name, "mcp", status);
        if let Some(server) = &self.server {
            data["server"] = server.as_str().into();
        }
        Some(data)
    }
}

struct Call {
    name: String,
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
    ids: Ids,
    turn: u64,
    /// An ordered message_start in this turn owns the subsequent stream blocks.
    stream_open: bool,
}

impl Calls {
    pub(super) fn begin_turn(&mut self) {
        self.turn += 1;
        self.items.clear();
        self.stream_open = false;
    }

    pub(super) fn seen(&self, id: &str) -> bool {
        self.ids.owners.contains_key(id)
    }

    fn earlier(&self, id: &str) -> bool {
        self.ids
            .owners
            .get(id)
            .is_some_and(|&owner| owner == 0 || owner != self.turn)
    }

    pub(super) fn retire(&mut self, id: &str) -> Result<()> {
        self.ids.remember(id, 0)?;
        *self.ids.owners.get_mut(id).expect("recorded ID") = 0;
        Ok(())
    }

    pub(super) fn finish_record(&mut self, frame: &Value) -> Result<()> {
        if let Some(id) = record_id(frame) {
            self.retire(id)?;
        }
        self.stream_open = false;
        Ok(())
    }

    pub(super) fn is_late(&self, frame: &Value, session: bool) -> bool {
        record_id(frame)
            .into_iter()
            .chain(call_ids(frame))
            .chain(heartbeat(frame))
            .any(|id| self.earlier(id))
            || frame["type"] == "stream_event"
                && !self.stream_open
                && frame["event"]["type"]
                    .as_str()
                    .is_some_and(stream_continuation)
                && (session
                    || frame["event"]["type"] == "content_block_start"
                        && frame["event"]["content_block"]["type"] == "tool_use")
    }

    /// Drop a record that fits no open turn. None of its new IDs can authorize
    /// a later call. A tool outside the allowlists still ends the run.
    pub(super) fn expire(&mut self, frame: &Value, config: &Config) -> Result<()> {
        if !matches!(
            frame["type"].as_str(),
            Some(
                "assistant"
                    | "user"
                    | "stream_event"
                    | "result"
                    | "tool_progress"
                    | "tool_use_summary"
            )
        ) {
            return Err(unsupported_activity());
        }
        let used = blocks(frame)
            .filter(|block| block["type"] == "tool_use")
            .map(|block| &block["name"]);
        for name in used.chain(frame.get("tool_name")) {
            Self::tool(name.as_str().unwrap_or_default(), config)?;
        }
        for id in record_id(frame).into_iter().chain(call_ids(frame)) {
            self.ids.remember(id, 0)?;
        }
        if matches!(
            frame["event"]["type"].as_str(),
            Some("message_start" | "message_stop")
        ) {
            self.stream_open = false;
        }
        Ok(())
    }

    /// Spend an announced ID on one request for the same tool in this turn.
    pub(super) fn claim(&mut self, id: &str, app: &str) -> bool {
        if self.earlier(id) {
            return false;
        }
        let Some(call) = self.items.get_mut(id).filter(|call| {
            call.name == app && !call.spent && !call.denied && call.result.is_none()
        }) else {
            return false;
        };
        call.spent = true;
        true
    }

    /// Record how the relay answered a call that reached the app.
    pub(super) fn answered(
        &mut self,
        id: &str,
        app: &str,
        is_error: bool,
        config: &Config,
        writer: &dyn Events,
    ) {
        if let Some(call) = self.items.get_mut(id) {
            call.completed = !is_error;
        }
        Self::emit(writer, config.resolve(app), id, "result", Some(is_error));
    }

    pub(super) fn refuse_request(
        &mut self,
        id: &str,
        app: &str,
        config: &Config,
        writer: &dyn Events,
    ) -> Result<()> {
        self.refused(id, app, config, writer);
        if !self.items.contains_key(id) {
            self.retire(id)?;
        }
        Ok(())
    }

    /// Report a request the relay kept from the app server. It spends the ID
    /// only for the tool that owns it. A call of an earlier turn is no event of
    /// this one.
    pub(super) fn refused(&mut self, id: &str, app: &str, config: &Config, writer: &dyn Events) {
        if self.earlier(id) {
            return;
        }
        if let Some(call) = self.items.get_mut(id)
            && call.name == app
        {
            call.spent = true;
            if std::mem::replace(&mut call.refused, true) {
                return;
            }
        }
        Self::emit(writer, config.resolve(app), id, "denied", None);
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
        writer: &dyn Events,
    ) -> Result<()> {
        let kind = frame["type"].as_str().unwrap_or_default();
        let bad = || Failure::protocol("Claude sent malformed app_tools call metadata.");
        if let Some(id) = record_id(frame) {
            self.ids.remember(id, self.turn)?;
        }
        // A heartbeat authorizes nothing and can cross the end of its call, so
        // the call only has to belong to this turn.
        let beating = heartbeat(frame).filter(|call| self.items.contains_key(*call));
        if beating.is_none()
            && frame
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
                        self.stream_open = true;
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
                    Some("message_stop") => self.stream_open = false,
                    // Other types, such as `ping`, are informational.
                    Some(_) => {}
                    None => return Err(bad().into()),
                }
            }
            "tool_progress" | "tool_use_summary" => {
                if kind == "tool_progress" {
                    let name = frame["tool_name"].as_str().ok_or_else(bad)?;
                    Self::tool(name, config)?;
                    let id = tool_inventory::label(&frame["tool_use_id"]).ok_or_else(bad)?;
                    let id = beating.unwrap_or(id);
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
                        if self.earlier(id) {
                            continue;
                        }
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
            // Informational records never get here.
            _ => return Err(unsupported_activity()),
        }
        Ok(())
    }

    /// The relay decides about app tools. Any other unlisted tool ends the run.
    fn tool<'a>(name: &'a str, config: &'a Config) -> Result<Option<(Option<&'a str>, &'a str)>> {
        if let Some(app) = config.resolve(name) {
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
        writer: &dyn Events,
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
                if !error && config.resolve(&call.name).is_some() && !call.completed {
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
        writer: &dyn Events,
        denied: bool,
    ) -> Result<&mut Call> {
        if name.len() > MAX_ID_LEN {
            return Err(Failure::protocol("Claude sent malformed app_tools call metadata.").into());
        }
        let app = Self::tool(name, config)?;
        if !self.items.contains_key(id) {
            if self.items.len() >= MAX_CALLS {
                return Err(tracking_limit());
            }
            self.ids.remember(id, self.turn)?;
        }
        let call = self.items.entry(id.to_owned()).or_insert_with(|| Call {
            name: name.to_owned(),
            input: None,
            result: None,
            denied: false,
            spent: false,
            refused: false,
            completed: false,
        });
        if call.name != name {
            return Err(Failure::protocol(
                "Claude reused an app_tools call ID for a different tool.",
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
        writer: &dyn Events,
        app: Option<(Option<&str>, &str)>,
        id: &str,
        phase: &'static str,
        is_error: Option<bool>,
    ) {
        // Claude can name any app tool. The event contract covers valid names.
        if let Some((server, app)) = app.filter(|(_, app)| app_name(app)) {
            writer.app_tool(ToolEvent {
                name: app.to_owned(),
                server: server.map(str::to_owned),
                call_id: id.to_owned(),
                phase,
                is_error,
            });
        }
    }
}

pub(super) fn stream_continuation(kind: &str) -> bool {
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
fn record_id(frame: &Value) -> Option<&str> {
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
fn heartbeat(frame: &Value) -> Option<&str> {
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

fn blocks(frame: &Value) -> impl Iterator<Item = &Value> {
    [&frame["message"], &frame["event"]["message"]]
        .into_iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .chain(frame["event"].get("content_block"))
}

/// Every call a record names. A result's denials are not among them: they can
/// repeat calls of earlier turns.
fn call_ids(frame: &Value) -> impl Iterator<Item = &str> {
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

fn unsupported_activity() -> Error {
    mismatch("Claude reported unsupported app_tools control or system activity.").into()
}

fn fingerprint(value: &Value) -> Result<String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| Failure::protocol("Claude sent unserializable app_tools call data."))?;
    Ok(crate::system::claims::sha256::hex(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_ids_check_length_count_and_bytes_before_insertion() {
        let mut ids = Ids::default();
        for bad in [
            String::new(),
            "a".repeat(MAX_ID_LEN + 1),
            "line\nbreak".into(),
        ] {
            assert!(ids.remember_with_limits(&bad, 1, 2, MAX_ID_BYTES).is_err());
        }
        assert!(ids.owners.is_empty());

        ids.remember_with_limits("aaa", 1, 2, 4).unwrap();
        assert!(ids.remember_with_limits("bb", 2, 2, 4).is_err());
        ids.remember_with_limits("d", 2, 2, 4).unwrap();
        ids.remember_with_limits("aaa", 3, 2, 4).unwrap();
        assert_eq!(ids.owners["aaa"], 1);
        assert!(ids.remember_with_limits("e", 3, 2, 5).is_err());
        assert_eq!(ids.bytes, 4);
    }
}
