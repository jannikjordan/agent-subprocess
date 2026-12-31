//! The checks that every Claude process behind the relay has to pass.
//!
//! A one-shot run and a session feed the guard every stdout frame in order and
//! send what it returns. They keep their own prompt release, events and exit.

use crate::providers::decode::starts_background_work;
use super::calls::Calls;
use super::relay::Relay;
use stops::Stops;
use super::{
    Config, Control, Events, FIRST_MCP_RETRY, INIT_TIMEOUT, POLL, app_failure, carries_turn,
    check_mode, check_provenance, codec, complete_provenance, configured, mismatch, same_names, server, server_error,
    startup_unattested, status_limit, status_matches,
    turn::{continues, is_stream_ping},
};
use crate::base::failure::{Error, Failure, Result};
use crate::providers::claude_session::proof::Proof;
use crate::system::platform;
use crate::wire::protocol::ModelSelection;
use crate::rules::tool_inventory::{self, ToolInventory};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

mod stops;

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
    /// What "local calls only" asks Claude to show before the inventory.
    pub(super) proof: Option<Proof>,
    /// The settings reply that the proof still waits for has arrived.
    proven: bool,
    /// The turn was interrupted. It accepts no further call.
    revoked: bool,
    startup: Instant,
    deadline: Option<Instant>,
    control: Control,
    stops: Stops,
    next_status: Option<Instant>,
    retry: Duration,
    /// Claude reads stdin in order. Only a status request sent after the MCP
    /// handshake proves that Claude has read the relay's handshake replies.
    status_follows_handshake: bool,
    initial_model: Option<String>,
    /// The session ID and model of the last valid `system/init`.
    session: Option<(String, String)>,
    prompt: String,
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
            proof: None,
            proven: false,
            revoked: false,
            startup,
            deadline,
            control: Control::default(),
            stops: Stops::default(),
            next_status: None,
            retry: FIRST_MCP_RETRY,
            status_follows_handshake: false,
            initial_model: None,
            session: None,
            prompt: String::new(),
        }
    }

    /// Ask Claude for this proof before the prompt is released.
    pub(super) fn proving(mut self, proof: Option<Proof>) -> Self {
        self.proof = proof;
        self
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
    /// `lost` tells whether an app server has stopped.
    pub(super) fn tick(&mut self, lost: bool) -> Result<Option<Value>> {
        let now = Instant::now();
        match self.phase {
            Phase::Starting if now >= self.startup => {
                self.proven_or_refused()?;
                return Err(startup_unattested().into());
            }
            Phase::Prompted(by) if now >= by && !self.revoked => {
                return Err(Failure::protocol(
                    "Claude did not send app_tools system/init before its deadline.",
                )
                .into());
            }
            _ => {}
        }
        if self.control.overdue() {
            self.proven_or_refused()?;
        }
        self.check_overdue(lost)?;
        if self.next_status.is_none_or(|at| now < at) {
            return Ok(None);
        }
        self.next_status = None;
        let by = if self.phase == Phase::Starting {
            self.startup
        } else {
            let by = now + status_limit();
            self.deadline.map_or(by, |deadline| deadline.min(by))
        };
        if self.proof.is_some() && !self.proven {
            return Ok(Some(self.control.request("get_settings", by)));
        }
        self.status_follows_handshake = self.relay.ready();
        Ok(Some(self.control.request("mcp_status", by)))
    }

    /// While the proof is open, what is missing or wrong is its refusal.
    pub(super) fn proven_or_refused(&self) -> Result<()> {
        match &self.proof {
            Some(proof) if !self.proven => Err(proof.unproven().into()),
            _ => Ok(()),
        }
    }

    /// A missing reply alone says nothing about the app servers. The core
    /// watches those itself, and their loss is the better explanation.
    fn check_overdue(&self, lost: bool) -> Result<()> {
        if !self.control.overdue() {
            return Ok(());
        }
        Err(if !self.prompt_sent() {
            Failure::unsupported("Claude did not return the required app_tools control reply.")
        } else if self.deadline.is_some_and(|by| Instant::now() >= by) {
            Failure::timeout()
        } else if lost {
            server_error(true)
        } else {
            app_failure(
                "app_mcp_timeout",
                "Claude did not report its MCP servers in time.",
            )
        }
        .into())
    }

    /// The prompt with this ID reached Claude and starts a turn.
    pub(super) fn prompted(&mut self, id: String) -> Result<()> {
        let previous = std::mem::replace(&mut self.prompt, id);
        if !previous.is_empty() {
            self.calls.retire(&previous)?;
        }
        let now = Instant::now();
        let by = now + INIT_TIMEOUT;
        self.phase = Phase::Prompted(self.deadline.map_or(by, |deadline| deadline.min(by)));
        self.revoked = false;
        self.stops.turn_ended();
        self.next_status = (self.control.outstanding.is_none()).then_some(now + POLL);
        Ok(())
    }

    /// The request made last is queued; `written` answers once Claude has it.
    pub(super) fn sent(&mut self, written: tokio::sync::oneshot::Receiver<()>) {
        self.control.written = Some(written);
    }

    /// Return the app server's reply for Claude, unless the call is already over.
    pub(super) fn reply(&mut self, reply: (usize, server::Reply)) -> Option<Value> {
        self.relay.reply(reply, &mut self.calls, self.events)
    }

    /// Withdraw the turn's calls and expect the reply to this interrupt.
    pub(super) fn interrupt(&mut self, request: &str) -> Vec<Value> {
        self.revoked = true;
        self.stops.sent(request);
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
    pub(super) fn receive(
        &mut self,
        frame: &Value,
        replies: &mut Vec<Value>,
        lost: bool,
    ) -> Result<Step> {
        let kind = frame["type"].as_str().ok_or_else(codec::invalid)?;
        if let Some(proof) = &self.proof
            && self.ended()
            && continues(frame)
        {
            return Err(proof.refuse("Claude continued after its result").into());
        }
        let relayed = self.relay(frame, replies);
        if self.reported(relayed)? {
            return Ok(Step::Settled);
        }
        if kind == "control_response" {
            return match self.stops.answer(frame) {
                Some(step) => Ok(step),
                None => self.control_reply(frame, lost),
            };
        }
        self.reported(check_mode(frame))?;
        if let Some(proof) = &self.proof
            && frame.as_object().is_some_and(starts_background_work)
        {
            return Err(proof.refuse("Claude started background work").into());
        }
        if is_stream_ping(kind, frame) {
            // Stream pings and extensions do not contribute to the record cap.
            return Ok(Step::Settled);
        }
        if !carries_turn(kind, frame) {
            return Ok(Step::Notice);
        }
        if !self.prompt_sent() {
            return Err(Failure::protocol(
                "Claude sent turn data before the app_tools prompt was released.",
            )
            .into());
        }
        let judged = if kind == "system" && frame["subtype"] == "init" {
            self.open_turn(frame)
        } else {
            self.record(kind, frame, replies)
        };
        self.reported(judged)
    }

    /// In a proven run, what Claude reports otherwise than asked contradicts the proof.
    fn reported<T>(&self, checked: Result<T>) -> Result<T> {
        checked.map_err(|error| match error {
            // A failure with a reason names the app server, not what Claude did.
            Error::Fail(failure) if self.proof.is_some() && failure.reason().is_none() => {
                failure.contradicting().into()
            }
            error => error,
        })
    }

    fn control_reply(&mut self, frame: &Value, lost: bool) -> Result<Step> {
        if self.control.overdue() {
            self.proven_or_refused()?;
        }
        self.check_overdue(lost)?;
        if let Some(proof) = &self.proof
            && !self.control.delivered()
        {
            return Err(proof.refuse("Claude answered before it had the request").into());
        }
        let reply = self.control.reply(frame);
        if reply.is_err() {
            self.proven_or_refused()?;
        }
        let (subtype, body) = reply?;
        self.reported(check_mode(body))?;
        if subtype == "initialize" {
            self.initial_model = match body.get("model") {
                Some(model) => Some(
                    tool_inventory::label(model)
                        .ok_or_else(codec::invalid)?
                        .to_owned(),
                ),
                None => None,
            };
            if let Some(proof) = &self.proof {
                proof.initialized(body)?;
            }
            self.next_status = Some(Instant::now());
            return Ok(Step::Settled);
        }
        if subtype == "get_settings" {
            self.proof.as_ref().ok_or_else(codec::invalid)?.settings(body)?;
            self.proven = true;
            self.next_status = Some(Instant::now());
            return Ok(Step::Settled);
        }
        let inventory = ToolInventory::from_status(body)
            .ok_or_else(|| Failure::protocol("Claude sent malformed MCP inventory."))?;
        let starting = self.phase == Phase::Starting;
        let connected = self.reported(status_matches(&inventory, self.config, !starting))?;
        // Claude can still omit or null the launch metadata of a pending server.
        if connected {
            let records = body["mcpServers"].as_array().into_iter().flatten();
            for (record, server) in records.zip(&inventory.mcp_servers) {
                self.reported(check_provenance(record, &server.name))?;
                self.whole_origin(complete_provenance(record))?;
            }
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
        if self.is_late(frame) {
            return Ok(Step::Late);
        }
        self.check_prompt(frame)?;
        if let Some(proof) = &self.proof {
            proof.own_setup(frame)?;
        }
        let attested = self.attest_init(frame);
        let inventory = self.reported(attested)?;
        let sourced = inventory.mcp_servers.iter().all(|server| server.source.is_some());
        self.whole_origin(sourced)?;
        self.calls.finish_record(frame)?;
        self.phase = Phase::Open;
        if self.revoked {
            self.calls.begin_turn();
        } else {
            self.relay.open_turn(&mut self.calls);
        }
        Ok(Step::Opened(inventory))
    }

    fn record(&mut self, kind: &str, frame: &Value, replies: &mut Vec<Value>) -> Result<Step> {
        let result = kind == "result";
        let before_init = matches!(self.phase, Phase::Prompted(_));
        let failed_before_init = before_init && self.revoked && result && frame["is_error"] == true;
        if result && self.deadline.is_none() {
            codec::id(&frame["uuid"]).map_err(|_| codec::invalid_field("result.uuid"))?;
        }
        if (result || frame.get("session_id").is_some())
            && self
                .session
                .as_ref()
                .is_some_and(|(session, _)| frame["session_id"] != **session)
        {
            return Err(mismatch("Claude reported a contradictory app_tools session ID.").into());
        }
        let late = self.is_late(frame);
        if !late {
            self.check_prompt(frame)?;
            if let Some((_, model)) = &self.session {
                self.check_selection(frame, model)?;
            }
        }
        if late || self.phase == Phase::Ended || before_init && !result {
            self.calls.expire(frame, self.config)?;
            return Ok(Step::Late);
        }
        if self.phase != Phase::Open && !failed_before_init {
            return Err(Failure::protocol(
                "Claude sent turn data before valid app_tools system/init.",
            )
            .into());
        }
        if result {
            if !frame["session_id"]
                .as_str()
                .is_some_and(crate::providers::is_session_id)
            {
                return Err(codec::invalid_field("result.session_id").into());
            }
            replies.extend(self.relay.end_turn(&mut self.calls, self.events));
        }
        self.calls.observe(frame, self.config, self.events)?;
        replies.extend(self.relay.reconcile(&mut self.calls, self.events));
        if result {
            self.calls.finish_record(frame)?;
            self.phase = Phase::Ended;
            self.next_status = None;
        }
        Ok(Step::Record)
    }

    fn whole_origin(&self, complete: bool) -> Result<()> {
        match &self.proof {
            Some(proof) if !complete => Err(proof
                .refuse("Claude did not report the whole origin of an app server")
                .into()),
            _ => Ok(()),
        }
    }

    fn check_prompt(&self, frame: &Value) -> Result<()> {
        if codec::prompt_match(frame, &self.prompt) == Some(false) {
            return Err(mismatch("Claude reported a contradictory app_tools prompt ID.").into());
        }
        Ok(())
    }

    /// Explicit attribution must agree with the open turn. A streamed message continuation
    /// also needs a message start in this turn. An otherwise valid record with
    /// no reference to an earlier turn cannot be distinguished from fresh output.
    fn is_late(&self, frame: &Value) -> bool {
        let earlier = |id: &Value| {
            id.as_str()
                .is_some_and(|id| id != self.prompt && self.calls.seen(id))
        };
        earlier(&frame["user_message_uuid"])
            || frame["user_message_uuids"].as_array().is_some_and(|ids| {
                ids.iter().any(earlier) && !ids.iter().any(|id| *id == *self.prompt)
            })
            || self.calls.is_late(frame, self.deadline.is_none())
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
