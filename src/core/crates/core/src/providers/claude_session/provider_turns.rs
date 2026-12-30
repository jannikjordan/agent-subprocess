//! The one place that decides which turn a checked frame of the CLI belongs to,
//! when it can also start turns by itself. Its owner is decided from the
//! evidence, and only then does it change anything.

use super::attribution::Lane;
use super::checked::{Checked, Kind};
use super::*;
use crate::session::authority::ChildRequests;

/// Whether the result says that background work caused it.
pub(super) fn of_background_work(frame: &Value) -> bool {
    frame["origin"]["kind"] == "task-notification"
}

/// A model's own words or its question, not what the CLI says about the input.
pub(super) fn is_reply(frame: &Value) -> bool {
    match frame["type"].as_str() {
        Some("assistant") => frame["message"]["model"] != "<synthetic>",
        Some("stream_event" | "control_request") => true,
        _ => false,
    }
}

impl Connection<'_> {
    /// A start, change or end of the CLI's own tasks.
    pub(super) fn is_task_record(&self, frame: &Value) -> bool {
        matches!(
            frame["subtype"].as_str(),
            Some("task_started" | "task_updated" | "task_notification" | "background_tasks_changed")
        ) && self.tracks_agents()
            && self.native_id.is_some()
            && frame["session_id"].as_str() == self.native_id.as_deref()
    }

    pub(super) async fn task_record(&mut self, frame: &Checked) -> Result<()> {
        let turn = self.turn.as_ref().map(|turn| turn.id);
        self.turns.task(frame, turn);
        self.observe_task(frame).await
    }

    /// Whether a result ends the open turn of the app. Background work's result
    /// never does so by itself.
    pub(super) fn settles_turn(&self, frame: &Value) -> bool {
        self.turn.as_ref().is_some_and(|turn| {
            let named = codec::prompt_match(frame, &turn.prompt_id);
            turn.outcome.is_none()
                && named != Some(false)
                && (named.is_some() || !of_background_work(frame))
        })
    }

    /// The open user turn that has no result yet.
    pub(super) fn open_turn(&self) -> Option<&Turn> {
        self.turn.as_ref().filter(|turn| turn.outcome.is_none())
    }

    pub(super) fn names_open_turn(&self, frame: &Value) -> bool {
        self.open_turn()
            .is_some_and(|turn| codec::prompt_match(frame, &turn.prompt_id) == Some(true))
    }

    /// An older app sees a sub-agent's question as the main agent's, so it
    /// belongs to the turn that runs.
    fn presents_as_main(&self) -> bool {
        self.settings.child_requests == ChildRequests::AsBefore && !self.events.has_policy()
    }

    /// A question that would be the running turn's, but names another message.
    /// An unmarked one stays, as the CLI sends none with a message ID. A
    /// configured run tells no sub-agent apart.
    fn asks_for_another_turn(&self, frame: &Checked) -> bool {
        let as_main = self.settings.configured.is_some()
            || self.settings.child_requests == ChildRequests::AsBefore;
        matches!(frame.kind(), Kind::Question { child } if !child || as_main)
            && codec::prompt_match(frame, "").is_some()
            && !self.names_open_turn(frame)
    }

    /// Take a frame that is not the open user turn's to show now; one that is
    /// comes back for the usual handling.
    pub(super) async fn attribute(
        &mut self,
        frame: Checked,
        closing: bool,
    ) -> Result<Option<Checked>> {
        // Before anything places, holds or decides it. The app relay checks its own.
        if self.app.is_none() && self.asks_for_another_turn(&frame) {
            self.refuse(&frame)?;
            return Ok(None);
        }
        // Before any attribution, whatever else the result says about itself.
        if frame.kind() == Kind::Result && frame.own() && self.cleared.left_run(&frame) {
            Box::pin(self.left_result(&frame)).await?;
            return Ok(None);
        }
        if !self.tracks_agents() || self.failed {
            return Ok(Some(frame));
        }
        let (asks, child) = match frame.kind() {
            Kind::Question { child } if !child || self.presents_as_main() => (true, child),
            Kind::Reply if frame.own() => (false, false),
            Kind::Child if frame.own() => (false, true),
            // It takes part in a turn like a reply, and can show one of the CLI's.
            Kind::Compaction => (false, false),
            Kind::Result if frame.own() => {
                let taken = self.settle_result(&frame, closing).await?;
                return Ok((!taken).then_some(frame));
            }
            _ => return Ok(Some(frame)),
        };
        if self.turns.failing.is_some() {
            if asks {
                self.refuse(&frame)?;
            }
            return Ok(None);
        }
        if child && !asks {
            if self.turns.cli_turn().is_some() && self.open_turn().is_none() {
                self.show_cli(frame, closing).await?;
                return Ok(None);
            }
            return Ok(Some(frame));
        }
        if self.names_open_turn(&frame) {
            self.claim(false, closing).await?;
            return Ok(Some(frame));
        }
        // Only a policy decides without a wait. Every question the app sees is
        // held until its turn is known.
        let at_once = asks && self.events.has_policy();
        match self.turns.lane {
            Lane::Cli(_) => self.show_cli(frame, closing).await?,
            Lane::Held(_) if at_once => return self.decide_bound(frame, closing).await,
            Lane::Held(_) => self.keep(frame, closing).await?,
            Lane::Direct if self.open_turn().is_some() => {
                if self.turns.named || !self.turns.unclear() {
                    // A reply taken without doubt makes the rest, up to the
                    // result, the same turn's: another one starts with `init`.
                    self.turns.named |= !self.turns.unclear() && is_reply(&frame);
                    return Ok(Some(frame));
                }
                if at_once {
                    return self.decide_bound(frame, closing).await;
                }
                self.keep(frame, closing).await?;
            }
            // Also while the finished turn of the app waits for its end.
            Lane::Direct => {
                let starts = !child
                    && (asks || matches!(frame["type"].as_str(), Some("assistant" | "stream_event"))
                        || frame.kind() == Kind::Compaction && frame["status"] == "compacting");
                if !self.turns.fresh || !starts || self.rename.is_some() {
                    return Ok(Some(frame));
                }
                self.open_cli(closing).await?;
                self.show_cli(frame, closing).await?;
            }
        }
        Ok(None)
    }

    /// Decide a question now, bound to the unclear part it came in.
    async fn decide_bound(&mut self, frame: Checked, closing: bool) -> Result<Option<Checked>> {
        // Boxed: a replayed frame can come back here.
        Box::pin(self.approval(frame, closing, true)).await?;
        Ok(None)
    }

    /// Hold a frame without a sign. A request is refused if nothing can be
    /// granted any more.
    async fn keep(&mut self, frame: Checked, closing: bool) -> Result<()> {
        let stopping = self.turn.as_ref().is_some_and(|turn| turn.interrupt.is_some());
        if frame["type"] == "control_request" && (closing || stopping || frame.delivered()) {
            return self.refuse(&frame);
        }
        if let Some(over) = self.turns.hold(frame) {
            self.unplaced(closing).await?;
            self.show_cli(over, closing).await?;
        }
        Ok(())
    }

    pub(super) fn refuse(&mut self, request: &Checked) -> Result<()> {
        self.send(codec::deny(codec::id(&request["request_id"])?, None, false))
    }

    /// Drop held requests that the CLI withdrew or replaced, or refuse all.
    pub(super) fn drop_held(&mut self, withdrawn: Option<&str>) -> Result<()> {
        let Lane::Held(held) = &mut self.turns.lane else {
            return Ok(());
        };
        let mut refused = Vec::new();
        held.frames.retain(|frame| {
            let id = frame["request_id"].as_str();
            let drop = id.is_some() && (withdrawn.is_none() || withdrawn == id);
            refused.extend(id.filter(|_| drop && withdrawn.is_none()).map(str::to_owned));
            !drop
        });
        let mut sent = Ok(());
        for id in refused {
            sent = sent.and(self.send(codec::deny(&id, None, false)));
        }
        sent
    }
}
