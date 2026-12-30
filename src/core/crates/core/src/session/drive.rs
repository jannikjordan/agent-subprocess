//! The loop of a running session: what it waits for and what a passed limit does.

use super::*;

/// The limits of one wait that are not a field of the session.
struct Limits {
    turn: Option<Instant>,
    interrupt: Option<Instant>,
    startup_reply: Option<Instant>,
    approval: Option<Instant>,
    credit: Option<Instant>,
    credit_poll: Option<Instant>,
}

impl<'a> Session<'a> {
    pub(super) async fn drive(
        &mut self,
        frames: &mut mpsc::Receiver<Inbound>,
        close: &mut watch::Receiver<Option<String>>,
        events: &mut mpsc::Receiver<ProviderEvent>,
        arm: &watch::Sender<Option<Instant>>,
        alarms: &mut mpsc::Receiver<Instant>,
        stop: &Stop,
    ) -> Result<()> {
        let control = self.control.clone();
        while !self.closing {
            #[cfg(debug_assertions)]
            self.hold_plan_receipt().await;
            if stop.is_set() {
                return Err(input_stop(stop, frames, close, &self.commands));
            }
            self.pump_open(frames, close, events, stop)?;
            if self.closing && self.mode.configured_codex() {
                break;
            }
            #[cfg(debug_assertions)]
            if self.staged_provider_event.is_some() {
                continue;
            }
            let limits = self.limits();
            let deadline = self.earliest(&limits);
            arm.send_if_modified(|armed| {
                if *armed == deadline {
                    return false;
                }
                *armed = deadline;
                true
            });
            tokio::select! {
                biased;
                () = stop.wait() => return Err(input_stop(stop, frames, close, &self.commands)),
                Ok(()) = close.changed() => {
                    let id = close.borrow_and_update().clone().expect("close is set once");
                    self.command(id, json!({"type":"close", "x_priority":true}).as_object().unwrap().clone(), self.writer.close_slot())?;
                }
                alarm = alarms.recv() => {
                    if alarm != deadline || alarm.is_none() { continue; }
                    self.expired(deadline, &limits)?;
                }
                _ = control.reserve(), if !control.is_closed() && self.control_pending() => {},
                input = receive(frames, self.writer) => match input? {
                    (Some(Inbound::Command(id, frame)), slot) => self.command(id, frame, slot)?,
                    (Some(Inbound::SessionOverflow), _) if !stop.is_set() => {
                        return Err(Failure::new("core_error", "The SDK command queue overflowed."));
                    }
                    (Some(Inbound::SessionOverflow) | None, _) => {
                        return Err(input_stop(stop, frames, close, &self.commands));
                    }
                    _ => return Err(invalid()),
                },
                event = events.recv() => match event {
                    Some(event) => self.staged_provider_event = Some(event),
                    None => return Err(provider_exit()),
                },
                () = control.closed() => return Err(provider_exit()),
            }
        }
        Ok(())
    }

    /// Hold the loop before the receipt of an accepted plan, when a test asks.
    #[cfg(debug_assertions)]
    async fn hold_plan_receipt(&mut self) {
        if matches!(
            self.staged_provider_event,
            Some(ProviderEvent::ApprovalDispatched(
                _,
                approval::Outcome::PlanAccepted(_)
            ))
        ) && !self.plan_receipt_released
        {
            crate::base::hooks::pause_at("plan-accept-receipt").await;
            self.plan_receipt_released = true;
        }
    }

    /// Take what the provider reported. A stop outranks what that went wrong with.
    fn pump_open(
        &mut self,
        frames: &mut mpsc::Receiver<Inbound>,
        close: &watch::Receiver<Option<String>>,
        events: &mut mpsc::Receiver<ProviderEvent>,
        stop: &Stop,
    ) -> Result<()> {
        #[cfg(test)]
        if let Some(before_pump) = self.before_pump.take() {
            before_pump();
        }
        if let Err(error) = self.pump(events, close, false) {
            return Err(if stop.is_set() {
                input_stop(stop, frames, close, &self.commands)
            } else {
                error
            });
        }
        Ok(())
    }

    fn limits(&self) -> Limits {
        let turn = self.turn_deadline();
        let interrupt = self.interrupt.as_ref().map(|pending| pending.deadline);
        let startup_reply = self.startup_controls.values().copied().min();
        let approval = self
            .approvals
            .iter()
            .filter(|pending| !pending.in_flight && pending.terminal.is_none())
            .filter_map(|pending| pending.deadline)
            .chain(self.trees.deadline()).min();
        let credit = self
            .request
            .approval_policy
            .as_ref()
            .and_then(|_| self.writer.credit_deadline());
        let credit_poll = self
            .request
            .approval_policy
            .as_ref()
            .filter(|_| self.writer.event_credit_enabled())
            .map(|_| Instant::now() + std::time::Duration::from_secs(1));
        Limits {
            turn,
            interrupt,
            startup_reply,
            approval,
            credit,
            credit_poll,
        }
    }

    /// The limit that passes first.
    fn earliest(&self, limits: &Limits) -> Option<Instant> {
        [
            limits.credit,
            limits.credit_poll,
            self.startup,
            self.idle,
            limits.turn,
            limits.interrupt,
            limits.startup_reply,
            limits.approval,
            self.agent_stop_by,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Do what the limit at `deadline` asks, now that it passed.
    fn expired(&mut self, deadline: Option<Instant>, limits: &Limits) -> Result<()> {
        if deadline == limits.credit { return Err(event_backlog()); }
        if deadline == limits.credit_poll { return Ok(()); }
        if deadline == self.startup { return Err(startup_timeout()); }
        if deadline == limits.interrupt || deadline == limits.startup_reply || deadline == self.agent_stop_by {
            return Err(Failure::new("provider_error", "A provider control request timed out."));
        }
        if deadline == self.idle {
            self.closing = true;
        } else if deadline == limits.turn {
            if self.turn.as_ref().is_some_and(|turn| turn.next_mode.is_some()) {
                return Err(Failure::new("provider_error", "The plan turn did not end after acceptance."));
            }
            self.interrupt(None)?;
        } else {
            self.deny("timed_out", |pending| pending.deadline.is_some_and(|at| at <= Instant::now()));
        }
        Ok(())
    }
}
