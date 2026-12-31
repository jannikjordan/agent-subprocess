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

mod deadlines;
mod init;
mod records;
mod replies;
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
}
