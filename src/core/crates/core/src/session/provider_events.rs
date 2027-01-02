//! What the driver does with one provider event.

use super::*;
use super::turns::is_review_event;

impl<'a> Session<'a> {
    pub(super) fn provider_event(&mut self, event: ProviderEvent, stop: Option<StopReason>) -> Result<()> {
        let buffered = self.buffered_at_drain > 0;
        self.buffered_at_drain = self.buffered_at_drain.saturating_sub(1);
        match event {
            event @ (ProviderEvent::RunToolInventory(_)
            | ProviderEvent::RunUsage(_)
            | ProviderEvent::RunCloseConfirmed(_)) => {
                if let Some(run) = self.mode.one_turn_mut() {
                    run.observe(self.writer, event);
                }
            }
            ProviderEvent::StartupControl { id, pending } if self.startup.is_some() => {
                self.startup_control(id, pending);
            }
            ProviderEvent::Ready(report, mode_changes_after)
                if self.startup.is_some() || self.closing =>
            {
                self.ready(report, mode_changes_after)?
            }
            event @ (ProviderEvent::Attested(..)
            | ProviderEvent::Cleared(..)
            | ProviderEvent::Resetting) => self.identity(event)?,
            ProviderEvent::TurnUsage(id, usage) if self.is_active_turn(id) => {
                self.turn.as_mut().unwrap().usage_summary = usage;
            }
            ProviderEvent::Late(id, kind, data) if self.mode.one_turn().is_none() => {
                self.late_event(id, kind, data)?
            }
            ProviderEvent::Event(turn, kind, data)
                if kind == crate::providers::compaction::KIND && self.is_active_turn(turn) =>
            {
                self.compaction_event(turn, data)?
            }
            ProviderEvent::Event(turn, kind, data) if self.is_active_turn(turn) => {
                self.live_event(turn, kind, data, buffered)?
            }
            ProviderEvent::DroppedRequiredEvent(turn, kind, cutoff)
                if self.is_active_turn(turn) =>
            {
                self.writer
                    .count_session_discard(&self.event_frame(kind, Some(turn), json!({})));
                self.fail_turn_for_backlog()?;
                if cutoff {
                    return Err(event_backlog());
                }
            }
            ProviderEvent::SessionEvent(kind, data) => self.session_wide(kind, data)?,
            ProviderEvent::TitleResult(outcome) => self.title_result(outcome),
            event @ (ProviderEvent::Approval(_) | ProviderEvent::Refused(_)
            | ProviderEvent::Withdraw(_) | ProviderEvent::ApprovalDispatched(..)) => {
                self.approval_event(event)?
            }
            event @ (ProviderEvent::TurnFailure(..) | ProviderEvent::Finished(..)
            | ProviderEvent::FinishedAfterInterrupt(..) | ProviderEvent::CliStarted(..)
            | ProviderEvent::CliFinished(..) | ProviderEvent::Unassigned(_) | ProviderEvent::UnwantedAgent | ProviderEvent::Agent(..) | ProviderEvent::AgentAnswered(..) | ProviderEvent::CompactCommand(_)) => self.turn_event(event)?,
            ProviderEvent::Interrupted(turn)
                if self.is_current(turn) && self.interrupt.as_ref().is_some_and(|it| it.sent) =>
            {
                self.acknowledge_interrupt(stop)
            }
            ProviderEvent::InputClosed => self.input_closed = true,
            // A CLI may exit at a stop our close sent. Whether the next write or the
            // end of its output shows that, the app wanted it gone: that is a close.
            ProviderEvent::Failed(error) if error.connection_ended() && self.mode.one_turn().is_none() => {
                // A reply still running ends as it would without the close.
                if self.turns().any(|turn| turn.end.is_none()) {
                    self.end_turns("failed", &error);
                }
                self.cli_left = true;
            }
            // Drain keeps its earlier error when shutdown itself fails.
            ProviderEvent::RunCloseFailed(error) => return Err(error),
            ProviderEvent::Failed(error) => return Err(self.provider_failed(error, stop)),
            _ => {}
        }
        Ok(())
    }

    /// A control request of the startup opened or was answered.
    fn startup_control(&mut self, id: u64, pending: bool) {
        if pending {
            self.startup_controls
                .entry(id)
                .or_insert_with(|| Instant::now() + CONTROL_TIMEOUT);
        } else {
            self.startup_controls.remove(&id);
        }
    }

    /// The provider is up and reports what it runs with.
    fn ready(&mut self, report: Value, mode_changes_after: Option<u64>) -> Result<()> {
        if self.closing {
            return Ok(());
        }
        let expected = self
            .pending_mode
            .as_ref()
            .map_or(&self.request.mode, |(_, mode)| mode);
        if report["approval_mode"] != *expected || report["cwd"] != self.request.cwd {
            return Err(Failure::unsupported(
                "The provider reported different session settings.",
            ));
        }
        self.native_id = report["native_session_id"].clone();
        self.mode_changes_after = mode_changes_after;
        self.emit("session", None, report, SessionCapacity::Report);
        if let Some((Some(command), _)) = self.pending_mode.take() {
            self.result(command, None);
        }
        self.startup = None;
        self.startup_controls.clear();
        self.reset_idle();
        Ok(())
    }

    /// An event of the running turn. `buffered` marks one that waited at the drain.
    fn live_event(&mut self, turn: u64, kind: String, mut data: Value, buffered: bool) -> Result<()> {
        if kind == "usage" && let Some(usage) = self.turn.as_ref().and_then(|turn| turn.usage_summary) {
            data["usage_summary"] = json!(usage);
        }
        if is_review_event(&kind) {
            // Adapters correlate with an opaque key. Only the core assigns its wire namespace.
            let Some(key) = data
                .get("review_id")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
            else {
                return Ok(());
            };
            let id = format!("{REVIEW_ID_PREFIX}{key}");
            if !protocol::is_wire_id(&id) {
                return Ok(());
            }
            data["review_id"] = json!(id);
        }
        if self.closing && protocol::droppable_kind(&kind, &data) {
            return Ok(());
        }
        if self.backlog {
            self.writer
                .count_session_discard(&self.event_frame(&kind, Some(turn), data));
        } else if !self.emit(
            &kind,
            Some(turn),
            data,
            if buffered {
                SessionCapacity::DrainEvent
            } else {
                SessionCapacity::Event
            },
        ) {
            self.fail_turn_for_backlog()?;
        }
        Ok(())
    }

    fn title_result(&mut self, outcome: Result<Value>) {
        if let Some((command, _)) = self.pending_title.take() {
            match outcome {
                Ok(title) => self.result_with_title(command, None, Some(title)),
                Err(error) => {
                    self.pending_title_slot.take();
                    self.result(command, Some(&error));
                }
            }
            self.reset_idle();
        }
    }

    /// A request for approval, or what became of one.
    fn approval_event(&mut self, event: ProviderEvent) -> Result<()> {
        match event {
            ProviderEvent::Approval(request) => self.approval(request)?,
            // The ledger took back a card that is shown.
            ProviderEvent::Refused(ticket) => self.deny("turn_ended", |pending| {
                pending.request.key.ticket == Some(ticket)
            }),
            ProviderEvent::Withdraw(key) => {
                if let Some(index) = self
                    .approvals
                    .iter()
                    .position(|pending| pending.request.key == key)
                {
                    self.resolve_approval(index, approval::Outcome::Gone);
                }
            }
            ProviderEvent::ApprovalDispatched(instance, outcome) => {
                if let Some(index) = self
                    .approvals
                    .iter()
                    .position(|pending| pending.request.key.instance == instance)
                {
                    self.resolve_approval(index, outcome);
                }
            }
            _ => unreachable!("only approval events come here"),
        }
        Ok(())
    }

    /// The provider confirmed the interrupt of the running turn.
    fn acknowledge_interrupt(&mut self, stop: Option<StopReason>) {
        self.interrupt_ack = true;
        let error = stop.map(|reason| {
            if reason == StopReason::Invalid {
                invalid()
            } else {
                cancelled()
            }
        });
        self.resolve_interrupt(error.as_ref());
        let end = if self.backlog {
            ("failed", Some(event_backlog()))
        } else {
            ("interrupted", None)
        };
        self.turn.as_mut().unwrap().end.get_or_insert(end);
    }

    /// Record a failure of the connection and hand it back to end the session.
    fn provider_failed(&mut self, error: Failure, stop: Option<StopReason>) -> Failure {
        self.mode.complete(Some(&error));
        // A native result may still arrive while the failed connection drains.
        if stop.is_none()
            && let Some(turn) = &mut self.turn
            && turn.end.is_none()
        {
            turn.provider_failure.get_or_insert_with(|| error.clone());
        }
        error
    }
}
