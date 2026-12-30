//! What a frame of the CLI does to the turn.

use super::checked::{Checked, Kind};
use super::*;
use crate::providers::compaction;

impl<'a> Connection<'a> {
    pub(super) async fn receive(&mut self, frame: Value, closing: bool) -> Result<()> {
        // Only startup and control traffic may bypass verification. Keep every
        // other frame in native order, including user frames with tool results.
        if self.settings.configured.is_some()
            && !self.failed
            && !closing
            && (!self.attested || self.verification.is_some())
            && !matches!(
                frame["type"].as_str(),
                Some("system" | "control_request" | "control_response" | "control_cancel_request")
            )
        {
            return self.hold(frame);
        }
        let Some(frame) = self.admit(frame, closing).await? else {
            return self.finish_turn().await;
        };
        // Its mode and session are checked as it arrives, before anything holds,
        // places or consumes the record.
        if frame["type"] == "system" && frame["subtype"] == "status" && !self.failed && !closing {
            self.observe_status(&frame)?;
        }
        // In the order of arrival: a held frame is acted on later.
        Box::pin(self.observe_answers(&frame)).await?;
        if self.settings.configured.is_some() {
            if let Some(usage) = configured::UsageAuthority::new(
                self.attested, self.native_id.as_deref(), self.events,
            ) {
                usage.observe(&mut self.configured_turn, &frame).await?;
            }
            if self.configured_turn.observe(
                &frame, self.native_id.as_deref(), self.model.as_deref(),
            )? {
                return Ok(());
            }
        }
        self.act(frame, closing).await
    }

    /// Find whose turn a checked frame is, then apply it there.
    pub(super) async fn act(&mut self, frame: Checked, closing: bool) -> Result<()> {
        // A shown child speaks for itself, in whatever turn the main agent is.
        if frame.child() && self.events.ledger(|ledger| ledger.shows_agents()) {
            if !closing && !self.failed {
                self.child_record(&frame).await?;
            }
            return self.finish_turn().await;
        }
        let Some(frame) = self.attribute(frame, closing).await? else {
            return self.finish_turn().await;
        };
        // After the attribution, which says whose turn a spawning call is.
        if self.tracks_agents() {
            self.observe_spawns(&frame);
        }
        self.turn_compaction(&frame).await?;
        match frame["type"].as_str() {
            Some("system") if frame["subtype"] == "commands_changed" => {
                self.observe_commands(&frame);
                self.report_commands().await?;
            }
            Some("system")
                if frame["subtype"] == "session_title_changed"
                    && self.native_id.is_some()
                    && frame["session_id"].as_str() == self.native_id.as_deref() =>
            {
                self.observe_title(&frame);
            }
            Some("system") if self.is_task_record(&frame) => self.task_record(&frame).await?,
            Some("control_request") => {
                self.approval(frame, closing, false).await?;
            }
            Some("control_cancel_request") => {
                let id = codec::id(&frame["request_id"])?;
                self.events.ledger(|ledger| ledger.cancelled(id, None));
                // Also a card the ledger already took back.
                self.withdraw(id).await?;
                self.drop_held(Some(id))?;
            }
            Some("system") if frame["subtype"] == "init" && !self.failed && !closing => {
                let deadline = self
                    .attest_by
                    .unwrap_or_else(|| control_deadline(hook_label!("claude-attestation")));
                self.turns.init();
                self.observe_init(&frame, deadline)?;
                self.publish_inventory(&frame).await?;
            }
            Some("control_response") if self.unassigned_settled(&frame).await? => {}
            Some("control_response") if self.context_reply(&frame).await? => {}
            Some("control_response") => {
                if let Some(turn) = &mut self.turn
                    && turn.interrupt.is_some()
                    && turn.interrupt.as_deref() == frame["response"]["request_id"].as_str()
                {
                    if frame["response"]["subtype"] != "success" {
                        return Err(Failure::new(
                            "provider_error",
                            "Claude rejected the interrupt.",
                        )
                        .into());
                    }
                    turn.interrupt_ack = true;
                }
            }
            Some("result") if frame.kind() == Kind::Repeat => {}
            Some("result") if self.rename.is_some() => self.finish_rename(&frame).await?,
            Some("result") if self.settles_turn(&frame) => self.end_turn(&frame, closing).await?,
            _ if !closing && !self.failed && self.is_turn_record(&frame) => {
                self.turn_record(&frame).await?;
            }
            _ => {}
        }
        self.finish_turn().await
    }

    /// Keep a frame until the startup is verified. It is read after the
    /// turn's init then, so a refusal that came before it loses its mark here.
    pub(super) fn hold(&mut self, mut frame: Value) -> Result<()> {
        if self.deferred.len() >= CONTROL_QUEUE {
            return Err(codec::invalid().into());
        }
        if !self.turn.as_ref().is_some_and(|turn| turn.initialized)
            && let Some(record) = frame.as_object_mut()
        {
            record.remove("local_command_outcome");
        }
        self.deferred.push(frame);
        Ok(())
    }

    fn is_turn_record(&self, frame: &Value) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.outcome.is_none())
            && self.native_id.is_some()
            && frame["session_id"].as_str() == self.native_id.as_deref()
    }

    /// A record of the open turn: what it shows, and whether Claude took the
    /// text as a command it does not run.
    async fn turn_record(&mut self, frame: &Checked) -> Result<()> {
        let turn = self.turn.as_mut().expect("open turn");
        // A compaction has no answer to show, and Claude's sentence about a
        // failure is the compaction's message.
        if turn.requested.is_some() {
            return Ok(());
        }
        if codec::prompt_match(frame, &turn.prompt_id) != Some(false)
            && let Some(failure) = frame.as_object().and_then(|record| {
                let ended = turn.outcome.is_some();
                let session = self.native_id.as_deref();
                crate::providers::refused_command(record, session, turn.initialized, ended)
            })
        {
            turn.refused = true;
            self.events.send(ProviderEvent::TurnFailure(turn.id, failure)).await?;
        }
        let answers = !turn.refused;
        turn.answered |=
            self.output.receive(self.events, turn.id, &turn.prompt_id, frame, answers).await?;
        Ok(())
    }

    /// The result of the open turn decides its outcome and usage.
    async fn end_turn(&mut self, frame: &Checked, closing: bool) -> Result<()> {
        self.attest_by = None;
        if self
            .native_id
            .as_deref()
            .is_some_and(|id| frame["session_id"] != id)
        {
            return Err(codec::invalid().into());
        }
        self.consume(frame);
        if self.settings.configured.is_some() && frame["is_error"] == true
            && let Some(failure) = result_failure(frame)
        {
            return Err(failure.into());
        }
        let outcome = match (frame["subtype"].as_str(), frame["is_error"].as_bool()) {
            (Some("success"), Some(false))
                if !self.failed && (self.attested || self.verification.is_some()) =>
            {
                "completed"
            }
            (Some(_), Some(true))
                if matches!(
                    frame["terminal_reason"].as_str(),
                    Some("aborted_tools" | "aborted_streaming")
                ) =>
            {
                "interrupted"
            }
            (Some(_), Some(true)) => "failed",
            _ if self.failed => "failed",
            _ => return Err(codec::invalid().into()),
        };
        self.release_compaction().await?;
        let turn = self.turn.as_ref().expect("open turn");
        let requested = turn.requested.as_ref().filter(|_| !self.failed);
        let outcome = match requested {
            Some(requested) => {
                requested.outcome(outcome, turn.interrupt.is_some())
            }
            None => outcome,
        };
        // What waits for a record of this turn is shown or refused
        // while the turn is still open.
        let id = self.turn.as_ref().unwrap().id;
        self.events
            .ledger(|ledger| ledger.turn_ending(id, Instant::now()));
        self.sweep().await?;
        self.events.stop_grants(id);
        let turn = self.turn.as_mut().unwrap();
        turn.outcome = Some(outcome);
        if turn.requested.is_some() {
            return Ok(());
        }
        let summary = if self.settings.configured.is_none()
            && !self.failed
            && self.native_id.is_some()
            && codec::id(&frame["uuid"]).is_ok()
            && codec::prompt_match(frame, &turn.prompt_id) == Some(true)
        {
            frame.as_object()
                .filter(|result| crate::run::run_usage::claude_invocation(result))
                .and_then(crate::run::run_usage::RunUsage::claude_turn)
        } else {
            None
        };
        if let Some(summary) = summary {
            if self.attested && self.verification.is_none() {
                self.events.send(ProviderEvent::TurnUsage(turn.id, Some(summary))).await?;
            } else {
                turn.pending_usage = Some(summary);
            }
        }
        if !closing && let Some(usage) = super::usage(frame.get("usage")) {
            super::session_events::emit(self.events, turn.id, "usage", json!({"usage":usage})).await?;
        }
        Ok(())
    }

    pub(super) async fn finish_turn(&mut self) -> Result<()> {
        if let Some(turn) = self.turn.as_mut().filter(|turn| {
            turn.outcome.is_some()
                && (turn.interrupt.is_none() || turn.interrupt_ack)
                && (turn.outcome != Some("completed") || self.verification.is_none())
        }) {
            let outcome = turn.outcome.unwrap();
            if outcome == "completed"
                && let Some(text) = self.configured_turn.answer_update.take()
                && !turn.refused
            {
                super::session_events::emit(
                    self.events,
                    turn.id,
                    "answer_snapshot",
                    json!({"text":text, "final":true}),
                )
                .await?;
            }
            if self.attested && self.verification.is_none()
                && let Some(summary) = turn.pending_usage.take()
            {
                self.events.send(ProviderEvent::TurnUsage(turn.id, Some(summary))).await?;
            }
            let (id, ask) = (turn.id, !turn.refused);
            // The requested compaction ends as its turn does: one decision.
            let settled = match turn.requested {
                Some(_) => turn.compaction.end(compaction::End::of_outcome(outcome), None),
                None => turn.compaction.settle(turn.interrupt_ack),
            }
            .filter(|_| self.settings.context_events);
            self.records.turn_ended(id);
            self.report_compaction(id, settled).await?;
            let turn = self.turn.as_ref().expect("open turn");
            let event = if turn.interrupt_ack {
                ProviderEvent::FinishedAfterInterrupt(turn.id, outcome)
            } else {
                ProviderEvent::Finished(turn.id, outcome)
            };
            self.turn = None;
            self.events.send(event).await?;
            if ask {
                self.ask_context();
            }
        }
        Ok(())
    }
}
