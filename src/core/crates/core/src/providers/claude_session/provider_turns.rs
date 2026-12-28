//! Turns the CLI starts by itself after background work ended: which turn a
//! frame goes to, so that no turn of the app ends with another's answer.

use super::attribution::{Cli, Lane};
use super::*;

/// Whether the result says that background work caused it.
pub(super) fn of_background_work(frame: &Value) -> bool {
    frame["origin"]["kind"] == "task-notification"
}

fn aborted(frame: &Value) -> bool {
    matches!(
        frame["terminal_reason"].as_str(),
        Some("aborted_tools" | "aborted_streaming")
    )
}

/// A model's own words or its question, not what the CLI says about the input.
pub(super) fn is_reply(frame: &Value) -> bool {
    match frame["type"].as_str() {
        Some("assistant") => frame["message"]["model"] != "<synthetic>",
        Some("stream_event" | "control_request") => true,
        _ => false,
    }
}

/// The outcome a result reports.
fn outcome(frame: &Value) -> &'static str {
    match (frame["subtype"].as_str(), frame["is_error"].as_bool()) {
        (Some("success"), Some(false)) => "completed",
        _ if aborted(frame) => "interrupted",
        _ => "failed",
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

    /// The open user turn that has no result yet, and its message ID.
    fn open_turn(&self) -> Option<&Turn> {
        self.turn.as_ref().filter(|turn| turn.outcome.is_none())
    }

    fn names_open_turn(&self, frame: &Value) -> bool {
        self.open_turn()
            .is_some_and(|turn| codec::prompt_match(frame, &turn.prompt_id) == Some(true))
    }

    /// Take a frame that is not the open user turn's to show now. False leaves
    /// it to the usual handling.
    pub(super) async fn attribute(&mut self, frame: &Value) -> Result<bool> {
        if !self.tracks_agents() {
            return Ok(false);
        }
        let asks = frame["type"] == "control_request";
        let kind = frame["type"].as_str();
        if asks && (frame["request"]["subtype"] != "can_use_tool" || !frame["request"]["agent_id"].is_null())
            || !asks && !matches!(kind, Some("assistant" | "stream_event" | "user" | "result"))
            || !asks && frame["session_id"].as_str() != self.native_id.as_deref()
        {
            return Ok(false);
        }
        if kind == Some("result") {
            return self.settle_result(frame).await;
        }
        if self.turns.failing.is_some() {
            if asks {
                self.send(codec::deny(codec::id(&frame["request_id"])?, None, false))?;
            }
            return Ok(true);
        }
        if !frame["parent_tool_use_id"].is_null() {
            // A sub-agent's frame carries its own ID and is never held.
            return match self.turns.cli_turn() {
                Some(turn) if self.open_turn().is_none() => {
                    self.cli_frame(turn, frame).await?;
                    Ok(true)
                }
                _ => Ok(false),
            };
        }
        if self.names_open_turn(frame) {
            self.claim().await?;
            return Ok(false);
        }
        if matches!(self.turns.lane, Lane::Direct) {
            if self.open_turn().is_some() {
                // A policy decides an approval as before, without a wait.
                let decided = asks && self.events.has_policy();
                if self.turns.named || !self.turns.unclear() || decided {
                    // A reply taken without doubt makes the rest, up to the
                    // result, the same turn's: another one starts with `init`.
                    self.turns.named |= !self.turns.unclear() && is_reply(frame);
                    return Ok(false);
                }
            } else {
                let reply = asks || matches!(kind, Some("assistant" | "stream_event"));
                if !self.turns.fresh || !reply || self.rename.is_some() || self.turn.is_some() {
                    return Ok(false);
                }
                self.open_cli().await?;
            }
        }
        match self.turns.lane {
            Lane::Cli(_) => self.show_cli(frame).await?,
            _ => {
                if self.turns.hold(frame.clone()) {
                    self.unplaced().await?;
                }
            }
        }
        Ok(true)
    }

    /// Start a turn of the CLI's own; the SDK may not accept one.
    async fn open_cli(&mut self) -> Result<()> {
        let turn = if self.settings.provider_turns {
            let turn = self.events.ledger(|ledger| ledger.cli_turn_opened());
            self.events.send(ProviderEvent::CliStarted(turn)).await?;
            Some(turn)
        } else {
            None
        };
        self.turns.lane = Lane::Cli(Cli {
            turn,
            ..Cli::default()
        });
        Ok(())
    }

    /// The bound of the held frames: show them as an answer of its own.
    async fn unplaced(&mut self) -> Result<()> {
        let Lane::Held(held) = std::mem::take(&mut self.turns.lane) else {
            return Ok(());
        };
        self.open_cli().await?;
        for frame in held.frames {
            self.show_cli(&frame).await?;
        }
        Ok(())
    }

    async fn show_cli(&mut self, frame: &Value) -> Result<()> {
        match self.turns.cli_turn() {
            Some(turn) => self.cli_frame(turn, frame).await,
            None if frame["type"] == "control_request" => {
                self.send(codec::deny(codec::id(&frame["request_id"])?, None, false))
            }
            None => Ok(()),
        }
    }

    async fn cli_frame(&mut self, turn: u64, frame: &Value) -> Result<()> {
        if frame["type"] == "control_request" {
            return Box::pin(self.approval(frame.clone(), false)).await;
        }
        if let Lane::Cli(cli) = &mut self.turns.lane {
            cli.answered |= frame["type"] == "assistant" && frame["parent_tool_use_id"].is_null();
        }
        self.output.receive(self.events, turn, "", frame, true).await
    }

    /// The user turn's message is named: what came before is not its answer.
    async fn claim(&mut self) -> Result<()> {
        self.turns.named = true;
        self.turns.init_by = None;
        match std::mem::take(&mut self.turns.lane) {
            Lane::Direct => {}
            Lane::Held(held) if held.answers() => {
                self.turns.lane = Lane::Held(held);
                self.unplaced().await?;
                self.end_cli("completed", None, None).await?;
            }
            Lane::Held(held) => {
                for frame in held.frames {
                    Box::pin(self.receive(frame, false)).await?;
                }
            }
            cli @ Lane::Cli(_) => {
                self.turns.lane = cli;
                self.end_cli("completed", None, None).await?;
            }
        }
        Ok(())
    }

    async fn end_cli(
        &mut self,
        outcome: &'static str,
        cause: Option<u64>,
        result: Option<&Value>,
    ) -> Result<()> {
        let Lane::Cli(cli) = std::mem::take(&mut self.turns.lane) else {
            return Ok(());
        };
        if let Some(turn) = cli.turn {
            // What waits for a record of this turn is decided while it is open.
            self.events
                .ledger(|ledger| ledger.turn_ending(turn, Instant::now()));
            self.sweep().await?;
            self.events.stop_grants(turn);
            if let Some(result) = result {
                if !cli.answered && outcome == "completed" {
                    self.result_answer(turn, result).await?;
                }
                if let Some(usage) = super::usage(result.get("usage")) {
                    super::session_events::emit(self.events, turn, "usage", json!({"usage":usage}))
                        .await?;
                }
            }
            self.events
                .send(ProviderEvent::CliFinished(turn, outcome, cause))
                .await?;
        }
        self.turns.inherit(cli, cause);
        Ok(())
    }

    async fn result_answer(&mut self, turn: u64, result: &Value) -> Result<()> {
        let Some(text) = result["result"].as_str().filter(|text| !text.is_empty()) else {
            return Ok(());
        };
        let mut text_prefix = session_events::TextPrefix::default();
        text_prefix.append(text);
        let data = json!({"text":text_prefix.text, "truncated":text_prefix.truncated});
        session_events::emit(self.events, turn, "answer_snapshot", data).await
    }

    /// Whose result this is. True when it is not the open user turn's.
    async fn settle_result(&mut self, frame: &Value) -> Result<bool> {
        let settled = codec::id(&frame["uuid"]).is_ok_and(|id| self.result_ids.contains(id));
        if settled || self.rename.is_some() && !of_background_work(frame) {
            return Ok(false);
        }
        let unclear = self.turns.unclear() || !matches!(self.turns.lane, Lane::Direct);
        self.turns.result();
        if self.names_open_turn(frame) {
            let split = !self.turns.named;
            self.claim().await?;
            if let Some(turn) = self.open_turn().map(|turn| turn.id)
                && split
                && unclear
                && outcome(frame) == "completed"
            {
                // Nothing of the reply reached this turn.
                self.result_answer(turn, frame).await?;
            }
            return Ok(false);
        }
        if of_background_work(frame) {
            self.finish_cli(frame).await?;
            return Ok(true);
        }
        let other = self
            .open_turn()
            .is_some_and(|turn| codec::prompt_match(frame, &turn.prompt_id) == Some(false));
        if other || self.turns.failing.is_some() {
            return Ok(other);
        }
        // Without a held reply or a turn of the CLI's own there is no other
        // answer this result could be about.
        let waits = self.open_turn().is_some()
            && !self.turns.named
            && match &self.turns.lane {
                Lane::Held(held) => held.answers(),
                Lane::Cli(_) => true,
                Lane::Direct => false,
            };
        if !waits && matches!(self.turns.lane, Lane::Held(_)) {
            self.claim().await?;
            return Ok(false);
        }
        if waits && self.open_turn().is_some_and(|turn| turn.interrupt.is_some()) && aborted(frame) {
            // The app's own stop covers every turn.
            self.claim().await?;
            return Ok(false);
        }
        if waits {
            self.unplaced().await?;
            self.end_cli(outcome(frame), None, Some(frame)).await?;
            self.turns.await_init();
            return Ok(true);
        }
        if matches!(self.turns.lane, Lane::Cli(_)) {
            self.end_cli(outcome(frame), None, Some(frame)).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// A result that background work caused ends a turn of the CLI's own.
    async fn finish_cli(&mut self, frame: &Value) -> Result<()> {
        if let Ok(id) = codec::id(&frame["uuid"]) {
            self.result_ids.insert(id.to_owned());
        }
        match &self.turns.lane {
            Lane::Held(_) => self.unplaced().await?,
            Lane::Direct => self.open_cli().await?,
            Lane::Cli(_) => {}
        }
        let cause = self.turns.cause(&frame["origin"]["runId"]);
        self.end_cli(outcome(frame), cause, Some(frame)).await
    }

    /// Run out the waits for a sign.
    pub(super) async fn expire_attribution(&mut self) -> Result<()> {
        let now = Instant::now();
        if self.turns.held_due(now) {
            self.unplaced().await?;
        }
        if self.turns.init_by.is_some_and(|by| by <= now) {
            self.turns.init_by = None;
            if let Some(turn) = self.open_turn().map(|turn| turn.id) {
                // A late answer must not reach the next message.
                let request = format!("unassigned-{turn}");
                self.send(codec::control(&request, "interrupt"))?;
                self.turns.failing = Some((request, control_deadline(hook_label!("claude-unassigned"))));
            }
        }
        if self.turns.failing.as_ref().is_some_and(|(_, by)| *by <= now) {
            return Err(Failure::new("provider_error", "Claude did not answer the interrupt.").into());
        }
        Ok(())
    }

    /// The CLI settled after the interrupt of an unassigned turn.
    pub(super) async fn unassigned_settled(&mut self, frame: &Value) -> Result<bool> {
        let Some((request, _)) = &self.turns.failing else {
            return Ok(false);
        };
        if frame["response"]["request_id"].as_str() != Some(request) {
            return Ok(false);
        }
        self.turns.failing = None;
        if let Some(turn) = self.turn.take() {
            self.events.ledger(|ledger| ledger.turn_closed(turn.id));
            self.events.send(ProviderEvent::Unassigned(turn.id)).await?;
        }
        Ok(true)
    }

    /// Drop held requests that the CLI withdrew, or refuse all of them.
    pub(super) fn drop_held(&mut self, withdrawn: Option<&str>) {
        let Lane::Held(held) = &mut self.turns.lane else {
            return;
        };
        let mut refused = Vec::new();
        held.frames.retain(|frame| {
            let id = frame["request_id"].as_str();
            let drop = id.is_some() && (withdrawn.is_none() || withdrawn == id);
            refused.extend(id.filter(|_| drop && withdrawn.is_none()).map(str::to_owned));
            !drop
        });
        for id in refused {
            // A closed pipe leaves nothing to answer.
            let _ = self.send(codec::deny(&id, None, false));
        }
    }
}
