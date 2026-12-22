//! The checks that every Claude process behind the relay has to pass.
//!
//! A one-shot run and a session feed the guard every stdout frame in order and
//! send what it returns. They keep their own prompt release, events and exit.

use super::calls::Calls;
use super::relay::Relay;
use super::{
    Config, Control, Events, FIRST_MCP_RETRY, INIT_TIMEOUT, POLL, carries_turn, check_mode,
    check_provenance, codec, configured, mismatch, same_names, server, server_error,
    status_matches, unsupported,
};
use crate::failure::{Failure, Result};
use crate::platform;
use crate::protocol::ModelSelection;
use crate::session::CONTROL_TIMEOUT;
use crate::tool_inventory::{self, ToolInventory};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

/// What a frame meant for the caller.
pub(super) enum Step {
    /// The guard settled the frame itself.
    Settled,
    /// The record only informs a user interface. A session accepts any number.
    Notice,
    /// The inventory is attested. A prompt can follow.
    Ready(ToolInventory),
    /// A valid `system/init` opened the turn.
    Opened(ToolInventory),
    /// A checked record of the open turn, or the reply to its interrupt.
    Record,
    /// A turn record that fits no open turn. Its IDs authorize nothing.
    Late,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    Attested,
    /// The prompt is written. Its `system/init` is due.
    Prompted(Instant),
    Open,
    /// Claude reported the result. The next prompt may follow.
    Ended,
}

pub(super) struct Guard<'a> {
    config: &'a Config,
    selection: &'a ModelSelection,
    cwd: &'a Path,
    events: &'a dyn Events,
    relay: Relay<'a>,
    pub(super) calls: Calls,
    phase: Phase,
    /// The turn was interrupted. It accepts no further call.
    revoked: bool,
    startup: Instant,
    deadline: Option<Instant>,
    control: Control,
    interrupt: Option<String>,
    next_status: Option<Instant>,
    retry: Duration,
    /// Claude reads stdin in order. Only a status request sent after the MCP
    /// handshake proves that Claude has read the relay's handshake replies.
    status_follows_handshake: bool,
    initial_model: Option<String>,
    /// The session ID and model of the last valid `system/init`.
    session: Option<(String, String)>,
    prompt: String,
    earlier_prompts: HashSet<String>,
}

impl<'a> Guard<'a> {
    pub(super) fn new(
        config: &'a Config,
        selection: &'a ModelSelection,
        cwd: &'a Path,
        events: &'a dyn Events,
        relay: Relay<'a>,
        startup: Instant,
        deadline: Option<Instant>,
    ) -> Self {
        Self {
            config,
            selection,
            cwd,
            events,
            relay,
            calls: Calls::default(),
            phase: Phase::Starting,
            revoked: false,
            startup,
            deadline,
            control: Control::default(),
            interrupt: None,
            next_status: None,
            retry: FIRST_MCP_RETRY,
            status_follows_handshake: false,
            initial_model: None,
            session: None,
            prompt: String::new(),
            earlier_prompts: HashSet::new(),
        }
    }

    /// The first frame for Claude.
    pub(super) fn begin(&mut self) -> Value {
        self.control.request("initialize", self.startup)
    }

    pub(super) fn prompt_sent(&self) -> bool {
        !matches!(self.phase, Phase::Starting | Phase::Attested)
    }

    pub(super) fn ended(&self) -> bool {
        self.phase == Phase::Ended
    }

    /// Whether the turn is over and Claude owes no control reply.
    pub(super) fn quiet(&self) -> bool {
        self.ended() && self.control.outstanding.is_none()
    }

    pub(super) fn wake(&self) -> Option<Instant> {
        let phase = match self.phase {
            Phase::Starting => Some(self.startup),
            Phase::Prompted(by) if !self.revoked => Some(by),
            _ => None,
        };
        let reply = self.control.outstanding.as_ref().map(|(_, _, by)| *by);
        [phase, reply, self.next_status].into_iter().flatten().min()
    }

    /// Apply what [`Guard::wake`] waited for and return the next request.
    pub(super) fn tick(&mut self) -> Result<Option<Value>> {
        let now = Instant::now();
        match self.phase {
            Phase::Starting if now >= self.startup => {
                return Err(unsupported(
                    "Claude did not attest app_tools before the startup deadline.",
                )
                .into());
            }
            Phase::Prompted(by) if now >= by && !self.revoked => {
                return Err(Failure::protocol(
                    "Claude did not send app_tools system/init before its deadline.",
                )
                .into());
            }
            _ => {}
        }
        if matches!(&self.control.outstanding, Some((_, _, by)) if now >= *by) {
            return Err(if self.prompt_sent() {
                server_error(true)
            } else {
                unsupported("Claude did not return the required app_tools control reply.")
            }
            .into());
        }
        if self.next_status.is_none_or(|at| now < at) {
            return Ok(None);
        }
        self.next_status = None;
        let by = if self.phase == Phase::Starting {
            self.startup
        } else {
            let by = now + CONTROL_TIMEOUT;
            self.deadline.map_or(by, |deadline| deadline.min(by))
        };
        self.status_follows_handshake = self.relay.ready();
        Ok(Some(self.control.request("mcp_status", by)))
    }

    /// The prompt with this ID reached Claude and starts a turn.
    pub(super) fn prompted(&mut self, id: String) {
        let previous = std::mem::replace(&mut self.prompt, id);
        self.earlier_prompts.insert(previous);
        let now = Instant::now();
        let by = now + INIT_TIMEOUT;
        self.phase = Phase::Prompted(self.deadline.map_or(by, |deadline| deadline.min(by)));
        self.revoked = false;
        self.interrupt = None;
        self.next_status = (self.control.outstanding.is_none()).then_some(now + POLL);
    }

    /// Return the app server's reply for Claude, unless the call is already over.
    pub(super) fn reply(&mut self, reply: server::Reply) -> Option<Value> {
        self.relay.reply(reply, &mut self.calls, self.events)
    }

    /// Withdraw the turn's calls and expect the reply to this interrupt.
    pub(super) fn interrupt(&mut self, request: &str) -> Vec<Value> {
        self.revoked = true;
        self.interrupt = Some(request.to_owned());
        self.relay.end_turn(&mut self.calls, self.events)
    }

    /// End every write to the app.
    pub(super) fn end_writes(&mut self) -> Vec<Value> {
        self.relay.finish(&mut self.calls, self.events)
    }

    /// Stop the checks too. The process gets no further turn.
    pub(super) fn close(&mut self) -> Vec<Value> {
        self.phase = Phase::Ended;
        self.control.outstanding = None;
        self.next_status = None;
        self.end_writes()
    }

    /// Answer app MCP traffic. Return whether the frame was part of it.
    pub(super) fn relay(&mut self, frame: &Value, replies: &mut Vec<Value>) -> Result<bool> {
        match frame["type"].as_str() {
            Some("control_cancel_request") => {
                self.relay.withdraw(frame, &mut self.calls, self.events)?;
            }
            Some("control_request") if frame["request"]["subtype"] == "mcp_message" => {
                replies.extend(self.relay.request(frame, &mut self.calls, self.events)?);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Check the next stdout frame and collect the frames to send back.
    pub(super) fn receive(&mut self, frame: &Value, replies: &mut Vec<Value>) -> Result<Step> {
        let kind = frame["type"].as_str().ok_or_else(codec::invalid)?;
        if self.relay(frame, replies)? {
            return Ok(Step::Settled);
        }
        if kind == "control_response" {
            if self.interrupt.is_some()
                && frame["response"]["request_id"].as_str() == self.interrupt.as_deref()
            {
                self.interrupt = None;
                return Ok(Step::Record);
            }
            return self.control_reply(frame);
        }
        check_mode(frame)?;
        if !carries_turn(kind, frame) {
            return Ok(Step::Notice);
        }
        if !self.prompt_sent() {
            return Err(Failure::protocol(
                "Claude sent turn data before the app_tools prompt was released.",
            )
            .into());
        }
        if kind == "system" && frame["subtype"] == "init" {
            return self.open_turn(frame);
        }
        self.record(kind, frame, replies)
    }

    fn control_reply(&mut self, frame: &Value) -> Result<Step> {
        let (subtype, body) = self.control.reply(frame)?;
        check_mode(body)?;
        if subtype == "initialize" {
            self.initial_model = match body.get("model") {
                Some(model) => Some(
                    tool_inventory::label(model)
                        .ok_or_else(codec::invalid)?
                        .to_owned(),
                ),
                None => None,
            };
            self.next_status = Some(Instant::now());
            return Ok(Step::Settled);
        }
        let inventory = ToolInventory::from_status(body)
            .ok_or_else(|| Failure::protocol("Claude sent malformed MCP inventory."))?;
        let starting = self.phase == Phase::Starting;
        let connected = status_matches(&inventory, self.config, !starting)?;
        if connected {
            check_provenance(&body["mcpServers"][0])?;
        }
        // Claude's own report does not replace the observed handshake.
        if starting && !(connected && self.status_follows_handshake) {
            self.next_status = Some(Instant::now() + self.retry);
            self.retry = (self.retry * 2).min(POLL);
        } else if starting {
            self.phase = Phase::Attested;
            return Ok(Step::Ready(inventory));
        } else if matches!(self.phase, Phase::Prompted(_) | Phase::Open) {
            self.next_status = Some(Instant::now() + POLL);
        }
        Ok(Step::Settled)
    }

    fn open_turn(&mut self, frame: &Value) -> Result<Step> {
        if !matches!(self.phase, Phase::Prompted(by) if self.revoked || Instant::now() < by) {
            return Err(
                Failure::protocol("Claude sent a repeated or late app_tools system/init.").into(),
            );
        }
        let inventory = self.attest_init(frame)?;
        self.phase = Phase::Open;
        if self.revoked {
            self.calls.begin_turn();
        } else {
            self.relay.open_turn(&mut self.calls);
        }
        Ok(Step::Opened(inventory))
    }

    fn record(&mut self, kind: &str, frame: &Value, replies: &mut Vec<Value>) -> Result<Step> {
        let awaiting = matches!(self.phase, Phase::Prompted(_));
        if awaiting && self.revoked && kind == "result" && !self.is_late(frame) {
            // An interrupt can end the turn before Claude opened it.
            self.phase = Phase::Ended;
            self.next_status = None;
            return Ok(Step::Record);
        }
        let Some((session, model)) = &self.session else {
            return Err(Failure::protocol(
                "Claude sent turn data before valid app_tools system/init.",
            )
            .into());
        };
        if (kind == "result" || frame.get("session_id").is_some())
            && frame["session_id"] != **session
        {
            return Err(mismatch("Claude reported a contradictory app_tools session ID.").into());
        }
        let late = self.is_late(frame);
        if !late {
            if codec::prompt_match(frame, &self.prompt) == Some(false) {
                return Err(
                    mismatch("Claude reported a contradictory app_tools prompt ID.").into(),
                );
            }
            self.check_selection(frame, model)?;
            if awaiting && kind == "result" {
                return Err(Failure::protocol(
                    "Claude ended a turn without valid app_tools system/init.",
                )
                .into());
            }
        }
        if late || self.phase != Phase::Open {
            self.calls.expire(frame, self.config)?;
            return Ok(Step::Late);
        }
        if kind == "result" {
            replies.extend(self.relay.end_turn(&mut self.calls, self.events));
        }
        self.calls.observe(frame, self.config, self.events)?;
        replies.extend(self.relay.reconcile(&mut self.calls, self.events));
        if kind == "result" {
            self.phase = Phase::Ended;
            self.next_status = None;
        }
        Ok(Step::Record)
    }

    /// Whether a record names an earlier prompt, message, result or call. Once
    /// the next turn is open, only such a name proves that a record is delayed.
    /// A delayed record without one, for example a partial content block with a
    /// new call ID, looks like a record of the open turn. Its call can then
    /// reach the app, but only for an allowlisted tool and once.
    fn is_late(&self, frame: &Value) -> bool {
        let earlier = |id: &Value| {
            id.as_str()
                .is_some_and(|id| id != self.prompt && self.earlier_prompts.contains(id))
        };
        earlier(&frame["user_message_uuid"])
            || frame["user_message_uuids"].as_array().is_some_and(|ids| {
                ids.iter().any(earlier) && !ids.iter().any(|id| *id == *self.prompt)
            })
            || self.calls.is_late(frame)
    }

    fn check_selection(&self, frame: &Value, model: &str) -> Result<()> {
        let models = [
            frame.get("model"),
            frame["message"].get("model"),
            frame["event"]["message"].get("model"),
        ];
        if models.into_iter().flatten().any(|reported| {
            // The CLI writes its own error messages without asking a model.
            reported != "<synthetic>"
                && !reported
                    .as_str()
                    .is_some_and(|reported| configured::model_matches(model, reported))
        }) || frame
            .get("effort")
            .zip(self.selection.effort.as_deref())
            .is_some_and(|(reported, expected)| reported != expected)
        {
            return Err(
                mismatch("Claude reported a contradictory app_tools model or effort.").into(),
            );
        }
        Ok(())
    }

    fn attest_init(&mut self, frame: &Value) -> Result<ToolInventory> {
        let inventory = ToolInventory::from_init(frame).ok_or_else(|| {
            Failure::protocol("Claude sent malformed app_tools system/init inventory.")
        })?;
        if !status_matches(&inventory, self.config, true)?
            || !same_names(
                inventory.native_tools.as_deref().unwrap(),
                &self.config.native_tools,
            )
            || ["skills", "slash_commands"].into_iter().any(|extra| {
                frame
                    .get(extra)
                    .is_some_and(|names| !names.as_array().is_some_and(Vec::is_empty))
            })
            || frame["permissionMode"] != "dontAsk"
            || frame["cwd"]
                .as_str()
                .is_none_or(|cwd| platform::simplify(cwd.into()) != self.cwd)
        {
            return Err(mismatch(
                "Claude app_tools system/init contradicts the selected tools, mode or workspace.",
            )
            .into());
        }
        if frame["apiKeySource"] != "none" {
            return Err(Failure::new(
                "subscription_required",
                "Claude app_tools requires subscription authentication.",
            )
            .into());
        }
        let model = frame["model"]
            .as_str()
            .filter(|model| {
                crate::providers::is_model_token(crate::providers::Provider::Claude, model)
            })
            .ok_or_else(codec::invalid)?;
        let previous = self.session.as_ref();
        for expected in [
            self.initial_model.as_deref(),
            self.selection.model.as_deref(),
            previous.map(|(_, model)| model.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if !configured::model_matches(expected, model) {
                return Err(mismatch("Claude reported a different model for app_tools.").into());
            }
        }
        if let (Some(expected), Some(effort)) = (&self.selection.effort, frame.get("effort"))
            && effort != expected
        {
            return Err(mismatch("Claude reported a different effort for app_tools.").into());
        }
        let id = frame["session_id"]
            .as_str()
            .filter(|id| crate::providers::is_session_id(id))
            .ok_or_else(|| codec::invalid_field("system/init.session_id"))?;
        if previous.is_some_and(|(previous, _)| previous != id) {
            return Err(mismatch("Claude reported a different app_tools session ID.").into());
        }
        self.session = Some((id.to_owned(), model.to_owned()));
        Ok(inventory)
    }
}
