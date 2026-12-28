//! What a frame of the CLI does to the turn.

use super::*;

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
        if self.settings.configured.is_some() {
            if let Some(usage) = configured::UsageAuthority::new(
                self.attested, self.native_id.as_deref(), self.events, &self.result_ids,
            ) {
                usage.observe(&mut self.configured_turn, &frame).await?;
            }
            if self.configured_turn.observe(
                &frame, self.native_id.as_deref(), self.model.as_deref(),
            )? {
                return Ok(());
            }
        }
        if self.tracks_agents() && frame["type"] == "assistant" {
            self.observe_spawns(&frame);
        }
        match frame["type"].as_str() {
            Some("system") if frame["subtype"] == "commands_changed" => {
                self.observe_commands(&frame)
            }
            Some("system")
                if frame["subtype"] == "session_title_changed"
                    && self.native_id.is_some()
                    && frame["session_id"].as_str() == self.native_id.as_deref() =>
            {
                self.observe_title(&frame);
            }
            Some("system")
                if matches!(
                    frame["subtype"].as_str(),
                    Some("task_started" | "task_updated" | "task_notification")
                ) && self.tracks_agents()
                    && self.native_id.is_some()
                    && frame["session_id"].as_str() == self.native_id.as_deref() =>
            {
                self.observe_task(&frame).await?;
            }
            Some("control_request") => self.approval(frame, closing).await?,
            Some("control_cancel_request") => {
                let id = codec::id(&frame["request_id"])?;
                self.events.ledger(|ledger| ledger.cancelled(id, None));
                // Also a card the ledger already took back.
                self.withdraw(id).await?;
            }
            Some("system") if frame["subtype"] == "init" && !self.failed && !closing => {
                let deadline = self
                    .attest_by
                    .unwrap_or_else(|| control_deadline(hook_label!("claude-attestation")));
                self.observe_init(&frame, deadline)?;
                self.publish_inventory(&frame).await?;
            }
            Some("system") if frame["subtype"] == "status" && !self.failed && !closing => {
                self.observe_status(&frame)?;
            }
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
            Some("result")
                if self.app.is_none()
                    && (frame["session_id"].as_str() == self.native_id.as_deref()
                        && codec::id(&frame["uuid"]).is_ok_and(|id| self.result_ids.contains(id))
                        || self.settings.configured.is_none()
                            && frame.as_object().is_some_and(|result| !crate::run::run_usage::claude_invocation(result))) => {}
            Some("result") if self.rename.is_some() => self.finish_rename(&frame).await?,
            Some("result")
                if self.turn.as_ref().is_some_and(|turn| {
                    turn.outcome.is_none()
                        && codec::prompt_match(&frame, &turn.prompt_id) != Some(false)
                }) => self.end_turn(&frame, closing).await?,
            _ if !closing && !self.failed && self.is_turn_record(&frame) => {
                self.turn_record(&frame).await?;
            }
            _ => {}
        }
        self.finish_turn().await
    }

    /// Keep a frame until the startup is verified. It is read after the
    /// turn's init then, so a refusal that came before it loses its mark here.
    fn hold(&mut self, mut frame: Value) -> Result<()> {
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
    async fn turn_record(&mut self, frame: &Value) -> Result<()> {
        let turn = self.turn.as_mut().expect("open turn");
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
        self.output.receive(self.events, turn.id, &turn.prompt_id, frame, answers).await
    }

    /// The result of the open turn decides its outcome and usage.
    async fn end_turn(&mut self, frame: &Value, closing: bool) -> Result<()> {
        self.attest_by = None;
        if self
            .native_id
            .as_deref()
            .is_some_and(|id| frame["session_id"] != id)
        {
            return Err(codec::invalid().into());
        }
        if self.app.is_none() && let Ok(id) = codec::id(&frame["uuid"]) {
            self.result_ids.insert(id.to_owned());
        }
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
        // What waits for a record of this turn is shown or refused
        // while the turn is still open.
        let id = self.turn.as_ref().unwrap().id;
        self.events
            .ledger(|ledger| ledger.turn_ending(id, Instant::now()));
        self.sweep().await?;
        self.events.stop_grants(id);
        let turn = self.turn.as_mut().unwrap();
        turn.outcome = Some(outcome);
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
            let event = if turn.interrupt_ack {
                ProviderEvent::FinishedAfterInterrupt(turn.id, outcome)
            } else {
                ProviderEvent::Finished(turn.id, outcome)
            };
            self.turn = None;
            self.events.send(event).await?;
        }
        Ok(())
    }
}
