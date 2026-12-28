//! The check every frame passes before it may change anything. Only this module
//! creates a `Checked`, so attribution, spawn registration, approvals, the
//! configured run's terminal result and the result IDs cannot read a raw frame.

use super::*;
use crate::run::run_usage::{claude_invocation, claude_top_level};
use std::ops::Deref;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Result,
    /// A result already consumed. It can only contradict a configured run's.
    Repeat,
    /// An assistant, stream or user record of the main agent.
    Reply,
    /// A sub-agent's record carries its own ID and is never held.
    Child,
    /// A question to the host; `child` when a sub-agent asks.
    Question { child: bool },
    /// Control and system records.
    Other,
}

pub(super) struct Checked {
    frame: Value,
    kind: Kind,
    /// It names the session of this connection.
    own: bool,
    /// A question whose ID was reused after an answer was written.
    delivered: bool,
}

impl Deref for Checked {
    type Target = Value;

    fn deref(&self) -> &Value {
        &self.frame
    }
}

impl Checked {
    /// None for a frame that may change nothing: a replay of any kind, a
    /// sub-agent's result, or a record or request of another session. A foreign
    /// result is kept without `own`, for it fails the turn or run it would end,
    /// as does a foreign `init`. A `relayed`
    /// session checks the invocation of a result itself.
    pub(super) fn of(
        frame: Value,
        native: Option<&str>,
        seen: &HashSet<String>,
        relayed: bool,
    ) -> Option<Self> {
        let session = frame["session_id"].as_str();
        let own = native.is_some() && session == native;
        let record = frame.as_object();
        let top_level = record.is_none_or(claude_top_level);
        // A request without a session mark counts, as the CLI sends it.
        let foreign = native.is_some() && !frame["session_id"].is_null() && !own;
        if frame["isReplay"] == true {
            return None;
        }
        let kind = match frame["type"].as_str() {
            Some("control_request" | "control_cancel_request") if foreign => return None,
            Some("control_request") if frame["request"]["subtype"] == "can_use_tool" => {
                Kind::Question { child: !frame["request"]["agent_id"].is_null() }
            }
            Some("result") => {
                if !relayed && !record.is_none_or(claude_invocation) {
                    return None;
                }
                let repeat = own && codec::id(&frame["uuid"]).is_ok_and(|id| seen.contains(id));
                if repeat && !relayed { Kind::Repeat } else { Kind::Result }
            }
            Some("assistant" | "stream_event" | "user") => {
                if native.is_some() && !own {
                    return None;
                }
                if top_level { Kind::Reply } else { Kind::Child }
            }
            _ => Kind::Other,
        };
        Some(Self { frame, kind, own, delivered: false })
    }

    pub(super) fn kind(&self) -> Kind {
        self.kind
    }

    /// A record of a sub-agent: it never answers for the main agent.
    pub(super) fn child(&self) -> bool {
        self.kind == Kind::Child
    }

    pub(super) fn own(&self) -> bool {
        self.own
    }

    pub(super) fn delivered(&self) -> bool {
        self.delivered
    }

    pub(super) fn into_frame(self) -> Value {
        self.frame
    }
}

impl Connection<'_> {
    /// The checked form of a received frame. A replay, a frame of a retired
    /// session generation, or one that waits for the next one never becomes one.
    /// A request replaces the earlier one of its ID here, before anything decides
    /// whose it is.
    pub(super) async fn admit(&mut self, mut frame: Value, closing: bool) -> Result<Option<Checked>> {
        // Before anything holds or counts it: a replay may change nothing.
        if frame["isReplay"] == true {
            return Ok(None);
        }
        let relayed = self.app.is_some();
        // The app relay follows no reset: its guard checks the session itself.
        if !relayed && self.observe_clear(&mut frame, closing).await? {
            return Ok(None);
        }
        let control = matches!(
            frame["type"].as_str(),
            Some("control_request" | "control_cancel_request")
        );
        // Its mark cannot be checked yet: it replaces and grants nothing.
        if control && self.native_id.is_none() && !frame["session_id"].is_null() {
            return self.set_aside(frame).map(|()| None);
        }
        let native = self.native_id.as_deref();
        let Some(mut checked) = Checked::of(frame, native, &self.result_ids, relayed) else {
            return Ok(None);
        };
        if control {
            // What counts now is newer than what was set aside under its ID.
            self.unidentified
                .retain(|held| held["request_id"] != checked["request_id"]);
        }
        if checked["type"] == "control_request" {
            let id = codec::id(&checked["request_id"])?.to_owned();
            checked.delivered = self.replace(&id).await?;
        }
        Ok(Some(checked))
    }

    /// End every earlier request of this ID. True when an answer of one was
    /// written already.
    pub(super) async fn replace(&mut self, id: &str) -> Result<bool> {
        let delivered = self.retire_request(id).await? == Replacement::Delivered;
        self.drop_held(Some(id))?;
        self.sweep().await?;
        Ok(delivered)
    }

    /// Keep a frame until the session is known. A CLI that waits for its
    /// answer before `init` runs into the attestation deadline.
    fn set_aside(&mut self, frame: Value) -> Result<()> {
        if self.unidentified.len() >= CONTROL_QUEUE {
            return Err(codec::invalid().into());
        }
        self.attest_by
            .get_or_insert_with(|| control_deadline(hook_label!("claude-attestation")));
        self.unidentified.push(frame);
        Ok(())
    }

    /// The session is known: what was set aside takes the usual check, in order.
    pub(super) async fn admit_identified(&mut self, closing: bool) -> Result<()> {
        if self.native_id.is_some() {
            for frame in std::mem::take(&mut self.unidentified) {
                Box::pin(self.receive(frame, closing)).await?;
            }
        }
        Ok(())
    }

    /// Record a result so that it counts once.
    pub(super) fn consume(&mut self, result: &Checked) {
        if self.app.is_none()
            && let Ok(id) = codec::id(&result["uuid"])
        {
            self.result_ids.insert(id.to_owned());
        }
    }
}
