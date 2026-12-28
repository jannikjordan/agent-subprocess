//! The one place that decides which turn a frame of the CLI belongs to, when it
//! can also start turns by itself. A frame is checked first (this session, not
//! a replay, a result not seen before), then its owner is decided from the
//! evidence, and only then does it change anything.

use super::attribution::Lane;
use super::*;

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

/// What kind of evidence a frame can be.
enum Source {
    /// A question of the main agent.
    Request,
    Main,
    /// A sub-agent's frame carries its own ID and is never held.
    Child,
    Result,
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

    pub(super) async fn task_record(&mut self, frame: &Value) -> Result<()> {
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

    /// What `frame` may decide; None for one that says nothing about turns.
    fn source(&self, frame: &Value) -> Option<Source> {
        if frame["type"] == "control_request" {
            let request = &frame["request"];
            return (request["subtype"] == "can_use_tool" && request["agent_id"].is_null())
                .then_some(Source::Request);
        }
        let own = self.native_id.is_some() && frame["session_id"].as_str() == self.native_id.as_deref();
        let record = frame.as_object().filter(|_| own)?;
        match frame["type"].as_str() {
            Some("result") => {
                let seen = codec::id(&frame["uuid"]).is_ok_and(|id| self.result_ids.contains(id));
                (!seen && crate::run::run_usage::claude_invocation(record)).then_some(Source::Result)
            }
            Some("assistant" | "stream_event" | "user") if frame["isReplay"] != true => {
                Some(if crate::run::run_usage::claude_top_level(record) {
                    Source::Main
                } else {
                    Source::Child
                })
            }
            _ => None,
        }
    }

    /// Take a frame that is not the open user turn's to show now. False leaves
    /// it to the usual handling.
    pub(super) async fn attribute(&mut self, frame: &Value, closing: bool) -> Result<bool> {
        if !self.tracks_agents() || self.failed {
            return Ok(false);
        }
        let Some(source) = self.source(frame) else {
            return Ok(false);
        };
        let asks = matches!(source, Source::Request);
        if matches!(source, Source::Result) {
            return self.settle_result(frame, closing).await;
        }
        if self.turns.failing.is_some() {
            if asks {
                self.refuse(frame)?;
            }
            return Ok(true);
        }
        if matches!(source, Source::Child) {
            return match self.turns.cli_turn() {
                Some(_) if self.open_turn().is_none() => {
                    self.show_cli(frame, closing).await?;
                    Ok(true)
                }
                _ => Ok(false),
            };
        }
        if self.names_open_turn(frame) {
            self.claim(false, closing).await?;
            return Ok(false);
        }
        // A policy decides an approval as before, without a wait.
        let decided = asks && self.events.has_policy();
        match self.turns.lane {
            Lane::Cli(_) => self.show_cli(frame, closing).await?,
            Lane::Held(_) if decided => return Ok(false),
            Lane::Held(_) => self.keep(frame, closing).await?,
            Lane::Direct if self.open_turn().is_some() => {
                if decided || self.turns.named || !self.turns.unclear() {
                    // A reply taken without doubt makes the rest, up to the
                    // result, the same turn's: another one starts with `init`.
                    self.turns.named |= !self.turns.unclear() && is_reply(frame);
                    return Ok(false);
                }
                self.keep(frame, closing).await?;
            }
            Lane::Direct => {
                let starts = asks || matches!(frame["type"].as_str(), Some("assistant" | "stream_event"));
                if !self.turns.fresh || !starts || self.rename.is_some() || self.turn.is_some() {
                    return Ok(false);
                }
                self.open_cli(closing).await?;
                self.show_cli(frame, closing).await?;
            }
        }
        Ok(true)
    }

    /// Hold a frame without a sign. A request replaces the earlier one of its
    /// ID at once, and is refused if nothing can be granted any more.
    async fn keep(&mut self, frame: &Value, closing: bool) -> Result<()> {
        if frame["type"] == "control_request" {
            let id = codec::id(&frame["request_id"])?.to_owned();
            let stopping = self.turn.as_ref().is_some_and(|turn| turn.interrupt.is_some());
            let answered = self.retire_request(&id).await? == Replacement::Delivered;
            self.drop_held(Some(&id))?;
            Box::pin(self.sweep()).await?;
            if closing || stopping || answered {
                return self.refuse(frame);
            }
        }
        if let Some(over) = self.turns.hold(frame.clone()) {
            self.unplaced(closing).await?;
            self.show_cli(&over, closing).await?;
        }
        Ok(())
    }

    pub(super) fn refuse(&mut self, request: &Value) -> Result<()> {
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
