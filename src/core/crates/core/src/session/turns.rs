//! What the driver does with provider events, and how a turn ends.

use super::*;
use crate::providers::context;

pub(super) fn is_review_event(kind: &str) -> bool {
    matches!(
        kind,
        "approval_review_started" | "approval_review_completed"
    )
}

impl<'a> Session<'a> {
    pub(super) fn event_frame(&self, kind: &str, turn: Option<u64>, data: Value) -> Value {
        json!({
            "type": "session_event", "session_ref": self.id.run_id, "provider": self.id.provider.name(),
            "kind": kind, "turn_id": turn.map(|id| format!("t{id}")), "data": data,
        })
    }

    pub(super) fn emit(&mut self, kind: &str, turn: Option<u64>, data: Value, capacity: SessionCapacity) -> bool {
        let frame = self.event_frame(kind, turn, data);
        match &mut self.mode {
            Mode::Chat => self.writer.session_event(frame, capacity),
            Mode::OneTurn(run) => run.event(self.writer, frame, capacity),
        }
    }

    /// An event of the session that belongs to no turn.
    pub(super) fn session_wide(&mut self, kind: &'static str, data: Value) -> Result<()> {
        if kind == "title" {
            self.emit(kind, None, data, SessionCapacity::TitleUpdate);
        } else if kind == context::KIND {
            self.emit(kind, None, data, SessionCapacity::Context);
        } else if !is_review_event(kind)
            && !self.emit(kind, None, data, SessionCapacity::Event)
            && self.turn.is_some()
        {
            self.fail_turn_for_backlog()?;
        }
        Ok(())
    }

    /// An update of a turn that may have ended. Usage is optional at the end of
    /// a session; the end of a tool call is not.
    pub(super) fn late_event(&mut self, id: u64, kind: &str, data: Value) -> Result<()> {
        // An execution without a place is not shown, and a shown one may have
        // moved to a later turn.
        let child = data["agent_id"].is_string();
        if child && self.trees.is_hidden(&data) {
            return Ok(());
        }
        let id = child.then(|| self.trees.turn_of(&data)).flatten().unwrap_or(id);
        let optional = kind == "usage";
        if !(optional && self.closing)
            && !self.emit(kind, Some(id), data, SessionCapacity::Event)
            && !optional
            && self.any_turn()
        {
            self.fail_turn_for_backlog()?;
        }
        Ok(())
    }

    /// The CLI left its session, or attested one, also the one after a reset.
    pub(super) fn identity(&mut self, event: ProviderEvent) -> Result<()> {
        let (report, mode_changes_after, replaced) = match event {
            ProviderEvent::Resetting => {
                self.native_id = Value::Null;
                self.leave_agents();
                return Ok(());
            }
            ProviderEvent::Attested(report, after) => (report, after, None),
            ProviderEvent::Cleared(report, after, replaced) => (report, after, Some(replaced)),
            _ => unreachable!("only attestations come here"),
        };
        self.native_id = report["native_session_id"].clone();
        if !self.closing {
            self.mode_changes_after = mode_changes_after;
        }
        match replaced {
            // The app learns the new identity even while it closes, and only then
            // is the old session free.
            Some(replaced) => {
                self.emit("session", None, report, SessionCapacity::Identity);
                replaced.release(self.native_id.as_str())?;
            }
            None if !self.closing => {
                self.emit("session", None, report, SessionCapacity::Report);
            }
            None => {}
        }
        Ok(())
    }

    /// Why the provider says the open turn fails; its end still follows.
    /// What the adapter reports about the start and end of a turn.
    pub(super) fn turn_event(&mut self, event: ProviderEvent) -> Result<()> {
        match event {
            ProviderEvent::UnwantedAgent => return self.unwanted_agent(),
            ProviderEvent::CompactCommand(advertised) => {
                self.compact_refusal = (!advertised).then_some(crate::providers::compaction::UNADVERTISED);
            }
            ProviderEvent::AgentAnswered(agent, execution) => self.trees.answered(&(agent, execution)),
            ProviderEvent::Agent(turn, data, follows) => return self.agent_event(turn, data, follows),
            ProviderEvent::TurnFailure(turn, failure) => self.note_turn_failure(turn, failure),
            ProviderEvent::Finished(turn, outcome) => self.provider_finished(turn, outcome, false),
            ProviderEvent::FinishedAfterInterrupt(turn, outcome) => {
                self.provider_finished(turn, outcome, true)
            }
            ProviderEvent::CliStarted(turn, place) => self.open_cli_turn(turn, place),
            ProviderEvent::CliFinished(turn, outcome, follows, ran) => {
                self.turn_result(turn, outcome, follows, ran);
            }
            ProviderEvent::Unassigned(turn) => {
                self.answer_unassigned(turn);
            }
            _ => unreachable!("only turn events come here"),
        }
        Ok(())
    }

    fn note_turn_failure(&mut self, id: u64, failure: Failure) {
        if self.is_current(id) && self.is_active_turn(id) {
            self.turn.as_mut().unwrap().turn_failure = Some(failure);
        }
    }

    /// The provider ended the turn. A failure of this turn alone replaces a
    /// native success or failure; a backlog or an interrupt outranks it.
    fn provider_finished(&mut self, id: u64, outcome: &'static str, after_interrupt: bool) {
        if !self.is_current(id) || !self.is_active_turn(id) {
            return;
        }
        let interrupted = after_interrupt || self.interrupt.is_some();
        if after_interrupt {
            self.interrupt_ack = true;
            self.resolve_interrupt(None);
        }
        self.deny("turn_ended", |pending| {
            !pending.request.key.detached() && pending.request.key.turn == id
        });
        let refusal = self.turn.as_mut().unwrap().turn_failure.take()
            .filter(|_| !interrupted && outcome != "interrupted");
        let (outcome, error) = if self.backlog {
            ("failed", Some(event_backlog()))
        } else if let Some(failure) = refusal {
            if let Some(run) = self.mode.one_turn_mut() {
                run.record_failure(&failure);
            }
            ("failed", Some(failure))
        } else {
            (
                outcome,
                (outcome == "failed").then(|| Failure::new("provider_error", "The turn failed.")),
            )
        };
        self.turn.as_mut().unwrap().end = Some((outcome, error));
    }

    pub(super) fn is_current(&self, id: u64) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.id == id)
    }

    pub(super) fn fail_turn_for_backlog(&mut self) -> Result<()> {
        self.backlog = self.any_turn();
        self.interrupt(None)
    }

    pub(super) fn finish_turn(&mut self) -> Result<()> {
        self.finish_cli_turns();
        // A turn waits for its own requests, not for those of running sub-agents.
        if !self.turn.as_ref().is_some_and(|turn| self.has_own_approval(turn.id))
            && let Some(turn) = &mut self.turn
            && let Some(end) = turn.end.take()
        {
            let (outcome, error) = turn
                .provider_failure
                .take()
                .map_or(end, |failure| ("failed", Some(failure)));
            let next_mode = turn.next_mode;
            if next_mode.is_some() && outcome != "interrupted" {
                let failure = error.unwrap_or_else(|| {
                    Failure::protocol(
                        "The provider ended the accepted plan turn without interrupting it.",
                    )
                });
                self.end_turn("failed", Some(&failure), None);
                return Err(failure);
            }
            self.end_turn(outcome, error.as_ref(), next_mode);
        }
        Ok(())
    }

    pub(super) fn resolve_interrupt(&mut self, error: Option<&Failure>) {
        // The stop stays pending, with its limit, until every sub-agent ended.
        if (self.agents_running || !self.cli.is_empty()) && !self.closing {
            return;
        }
        if let Some(interrupt) = self.interrupt.take() {
            // A close goes on with the stop it began in.
            if !self.closing {
                self.trees.end_stop();
            }
            for command in interrupt.commands {
                self.result(command, error);
            }
        }
    }

    /// The session ends: close whatever turn is still open.
    pub(super) fn end_turns(&mut self, outcome: &str, error: &Failure) {
        self.say_replaced_limit();
        self.end_cli_turns(outcome, error);
        self.end_turn(outcome, Some(error), None);
        self.end_agents();
    }

    pub(super) fn end_turn(&mut self, outcome: &str, error: Option<&Failure>, next_mode: Option<&str>) {
        self.resolve_interrupt(error);
        self.backlog = false;
        if !self.closing {
            self.interrupt_ack = false;
        }
        if let Some(mut turn) = self.turn.take() {
            let interrupted = outcome == "interrupted" || next_mode.is_some();
            self.end_compaction(&mut turn, interrupted);
            let mut data = json!({
                "outcome": outcome, "error": if outcome == "failed" { error.map(Failure::to_json) } else { None },
            });
            if let Some(mode) = next_mode {
                data = json!({"outcome":"plan_accepted","error":null,"next_mode":mode});
                if !self.closing {
                    self.pending_mode = Some((None, mode.to_owned()));
                }
            }
            if let Some(usage) = turn.usage_summary {
                data["usage_summary"] = json!(usage);
            }
            if let Some(terminal) = turn.terminal {
                self.emit(
                    "turn_finished",
                    Some(turn.id),
                    data,
                    SessionCapacity::TurnEnd(terminal),
                );
            }
            self.trees.turn_ended(turn.id, true);
            self.finished_trees(false);
            #[cfg(debug_assertions)]
            self.observations
                .send_modify(|state| state.finished = turn.id);
        }
        if self.mode.one_turn().is_some() {
            self.closing = true;
        }
        self.reset_idle();
    }
}
