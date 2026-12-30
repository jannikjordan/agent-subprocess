//! The session driver: its state and its loops.

use super::*;
use crate::providers::compaction;
use std::collections::VecDeque;

pub(super) struct Turn {
    pub(super) id: u64,
    /// The place for its end. None is a turn the app does not see.
    pub(super) terminal: Option<OwnedSemaphorePermit>,
    pub(super) deadline: Option<Instant>,
    pub(super) end: Option<(&'static str, Option<Failure>)>,
    pub(super) provider_failure: Option<Failure>,
    /// Why this turn alone fails when the provider ends it.
    pub(super) turn_failure: Option<Failure>,
    pub(super) usage_summary: Option<crate::run::run_usage::RunUsage>,
    pub(super) next_mode: Option<&'static str>,
    /// On a turn of the CLI's own: the user turn that caused it.
    pub(super) follows: Option<u64>,
    /// And the execution it answers for, by agent and number.
    pub(super) ran: Option<(String, u64)>,
    /// The open compaction: its trigger and the place of its end.
    pub(super) compaction: Option<(Value, OwnedSemaphorePermit)>,
}

impl Turn {
    pub(super) fn new(id: u64, terminal: Option<OwnedSemaphorePermit>, deadline: Option<Instant>) -> Self {
        Self {
            id,
            terminal,
            deadline,
            end: None,
            provider_failure: None,
            turn_failure: None,
            usage_summary: None,
            next_mode: None,
            follows: None,
            ran: None,
            compaction: None,
        }
    }
}

pub(super) struct Interrupt {
    pub(super) commands: Vec<Command>,
    pub(super) deadline: Instant,
    pub(super) sent: bool,
}

pub(super) struct Session<'a> {
    pub(super) id: &'a RunIdentity,
    pub(super) writer: &'a Writer,
    pub(super) control: mpsc::Sender<Control>,
    pub(super) gate: Arc<Mutex<ProviderState>>,
    pub(super) stop: &'a Stop,
    pub(super) input_closing: bool,
    pub(super) input_closed: bool,
    pub(super) interrupt_ack: bool,
    pub(super) buffered_at_drain: usize,
    pub(super) staged_provider_event: Option<ProviderEvent>,
    #[cfg(debug_assertions)]
    pub(super) plan_receipt_released: bool,
    #[cfg(test)]
    pub(super) before_pump: Option<Box<dyn FnOnce()>>,
    #[cfg(test)]
    pub(super) before_drain_wait: Option<Box<dyn FnOnce()>>,
    #[cfg(debug_assertions)]
    pub(super) observations: watch::Sender<scripted::Observations>,
    pub(super) request: &'a OpenSession,
    pub(super) commands: HashSet<String>,
    /// The turn that waits for dispatch: a message, or none for a compaction.
    pub(super) pending_send: Option<(Command, Option<String>)>,
    /// Why `compact` is refused on this session.
    pub(super) compact_refusal: Option<&'static str>,
    pub(super) pending_mode: Option<(Option<Command>, String)>,
    pub(super) pending_title: Option<(Command, Option<String>)>,
    pub(super) pending_title_slot: Option<OwnedSemaphorePermit>,
    pub(super) title_control: TitleControl,
    pub(super) permission_modes: &'static [&'static str],
    pub(super) mode_changes_after: Option<u64>,
    pub(super) turn: Option<Turn>,
    /// Turns of the CLI's own whose end is not out yet, the oldest first.
    pub(super) cli: VecDeque<Turn>,
    pub(super) trees: super::trees::Trees,
    pub(super) turn_count: u64,
    pub(super) interrupt: Option<Interrupt>,
    /// Whether a sub-agent ran at the last read under the gate.
    pub(super) agents_running: bool,
    /// Limit for a stopped sub-agent that no pending interrupt covers.
    pub(super) agent_stop_by: Option<Instant>,
    pub(super) native_id: Value,
    pub(super) startup: Option<Instant>,
    pub(super) startup_controls: HashMap<u64, Instant>,
    pub(super) idle: Option<Instant>,
    pub(super) closing: bool,
    pub(super) approvals: Vec<approval::Pending>,
    pub(super) approval_count: u64,
    pub(super) approval_scope: u64,
    pub(super) backlog: bool,
    pub(super) mode: Mode<'a>,
}

impl<'a> Session<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        id: &'a RunIdentity,
        writer: &'a Writer,
        request: &'a OpenSession,
        transport: &Transport,
        gate: Arc<Mutex<ProviderState>>,
        stop: &'a Stop,
        startup: Instant,
        mut mode: Mode<'a>,
    ) -> Self {
        Self {
            id,
            writer,
            control: transport.control.clone(),
            gate,
            stop,
            input_closing: false,
            input_closed: false,
            interrupt_ack: false,
            buffered_at_drain: 0,
            staged_provider_event: None,
            #[cfg(debug_assertions)]
            plan_receipt_released: false,
            #[cfg(test)]
            before_pump: None,
            #[cfg(test)]
            before_drain_wait: None,
            request,
            #[cfg(debug_assertions)]
            observations: transport.observations.clone(),
            commands: HashSet::new(),
            pending_send: mode.one_turn_mut()
                .and_then(|run| run.initial_send(writer))
                .map(|(command, text)| (command, Some(text))),
            compact_refusal: request.app_tools.is_some().then_some(compaction::APP_ONLY),
            pending_mode: None,
            pending_title: None,
            pending_title_slot: None,
            title_control: transport.title_control,
            permission_modes: transport.permission_modes,
            mode_changes_after: None,
            turn: None,
            cli: VecDeque::new(),
            trees: super::trees::Trees::new(request.sub_agents.limits()),
            turn_count: 0,
            interrupt: None,
            agents_running: false,
            agent_stop_by: None,
            native_id: Value::Null,
            startup: Some(startup),
            startup_controls: HashMap::new(),
            idle: None,
            closing: false,
            approvals: Vec::new(),
            approval_count: 0,
            approval_scope: RandomState::new().hash_one(&id.run_id),
            backlog: false,
            mode,
        }
    }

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
            if stop.is_set() {
                return Err(input_stop(stop, frames, close, &self.commands));
            }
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
            if self.closing && self.mode.configured_codex() {
                break;
            }
            #[cfg(debug_assertions)]
            if self.staged_provider_event.is_some() {
                continue;
            }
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
            let deadline = [
                credit,
                credit_poll,
                self.startup,
                self.idle,
                turn,
                interrupt,
                startup_reply,
                approval,
                self.agent_stop_by,
            ]
            .into_iter()
            .flatten()
            .min();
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
                    if deadline == credit { return Err(event_backlog()); }
                    if deadline == credit_poll { continue; }
                    if deadline == self.startup { return Err(startup_timeout()); }
                    if deadline == interrupt || deadline == startup_reply || deadline == self.agent_stop_by {
                        return Err(Failure::new("provider_error", "A provider control request timed out."));
                    }
                    if deadline == self.idle {
                        self.closing = true;
                    } else if deadline == turn {
                        if self.turn.as_ref().is_some_and(|turn| turn.next_mode.is_some()) {
                            return Err(Failure::new("provider_error", "The plan turn did not end after acceptance."));
                        }
                        self.interrupt(None)?;
                    } else {
                        self.deny("timed_out", |pending| pending.deadline.is_some_and(|at| at <= Instant::now()));
                    }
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

    pub(super) async fn drain(
        &mut self,
        mut outcome: Result<()>,
        frames: &mut mpsc::Receiver<Inbound>,
        close: &watch::Receiver<Option<String>>,
        events: &mut mpsc::Receiver<ProviderEvent>,
        stop: &Stop,
        until: Instant,
    ) -> Result<()> {
        // A stop that ended an active turn still needs the regular interrupt
        // exchange. A stop during close can go straight to containment cleanup.
        let interrupt_close_on_stop = self.mode.configured_codex()
            && (self.closing || !stop.is_set());
        let close_input_by = (until - CLOSE_GRACE / 2).min(Instant::now() + CLOSE_GRACE / 2);
        if stop.reason() == Some(StopReason::Cancel)
            && outcome
                .as_ref()
                .is_err_and(|error| error.code == "cancelled")
        {
            self.writer.discard_session_events_after(until);
        }
        let mut accept_commands = self.closing && !stop.is_set();
        // An error can use the same stdin cutoff as an explicit or idle close.
        if accept_commands && outcome.is_ok() {
            self.gate.lock().unwrap().graceful_close_deadline = Some(until);
        }
        self.closing = true;
        self.reject_send(outcome.as_ref().err().unwrap_or(&session_closing()));
        if let Some((Some(command), _)) = self.pending_mode.take() {
            self.result(
                command,
                Some(outcome.as_ref().err().unwrap_or(&session_closing())),
            );
        }
        self.deny("draining", |_| true);
        let control = self.control.clone();
        loop {
            if interrupt_close_on_stop && stop.is_set() {
                return outcome.and(Err(cancelled()));
            }
            let eof = !self.any_turn() || self.interrupt_ack || Instant::now() >= close_input_by;
            let polled = self.pump(events, close, eof);
            // The first drain pump settles acknowledgements already published under the gate.
            if let Some((command, _)) = self.pending_title.take() {
                self.pending_title_slot.take();
                self.result(
                    command,
                    Some(outcome.as_ref().err().unwrap_or(&session_closing())),
                );
            }
            outcome = outcome.and(polled);
            if events.is_closed() && events.is_empty() {
                break;
            }
            if self.turns().any(|turn| turn.end.is_none()) && self.interrupt.is_none()
            {
                self.interrupt(None)?;
                continue;
            }
            #[cfg(test)]
            if let Some(before_drain_wait) = self.before_drain_wait.take() {
                before_drain_wait();
            }
            tokio::select! {
                biased;
                () = sleep_until(until) => break,
                () = sleep_until(close_input_by), if !eof => {},
                () = stop.wait(), if accept_commands || interrupt_close_on_stop => accept_commands = false,
                event = events.recv() => self.staged_provider_event = event,
                _ = control.reserve(), if !control.is_closed()
                    && (self.control_pending() || eof && !self.input_closing) => {},
                input = receive(frames, self.writer), if accept_commands => match input {
                    Ok((Some(Inbound::Command(id, frame)), permit)) => self.command(id, frame, permit)?,
                    _ => accept_commands = false,
                },
            }
        }
        let state = self.gate.lock().unwrap();
        if !state.connected && !state.input_closed {
            return outcome.and(Err(provider_exit()));
        }
        outcome
    }

    pub(super) fn control_pending(&self) -> bool {
        self.approvals
            .iter()
            .any(|approval| !approval.in_flight && approval.terminal.is_some())
            || self
                .interrupt
                .as_ref()
                .is_some_and(|interrupt| !interrupt.sent)
            || self.pending_user_control(self.gate.lock().unwrap().ledger.holds_new_turn())
    }

    /// `held` says that a stopped sub-agent holds back a new turn.
    fn pending_user_control(&self, held: bool) -> bool {
        !self.closing
            && self.startup.is_none()
            && if self.pending_mode.is_some() {
                self.approvals.is_empty() && !self.agents_running && self.cli.is_empty() && self.interrupt.is_none()
            } else {
                (self.pending_send.is_some()
                    // A new turn waits until a stop has reached every sub-agent.
                    && !held
                    && self.interrupt.is_none()
                    && (self.title_control != TitleControl::Prompt || self.pending_title.is_none()))
                    || self
                        .pending_title
                        .as_ref()
                        .is_some_and(|(_, title)| title.is_some())
            }
    }

    pub(super) fn pump(
        &mut self,
        events: &mut mpsc::Receiver<ProviderEvent>,
        close: &watch::Receiver<Option<String>>,
        eof: bool,
    ) -> Result<()> {
        let gate = self.gate.clone();
        let mut state = gate.lock().unwrap();
        let now = Instant::now();
        if self.closing && !state.draining {
            state.draining = true;
            state.revoke_agents();
            self.buffered_at_drain =
                events.len() + usize::from(self.staged_provider_event.is_some());
        }
        // Interrupts may have to wait; the limit counts from the send.
        let supervised = self.interrupt.is_none() && !self.closing;
        let sent = state.ledger.interrupted_since().filter(|_| supervised);
        self.agent_stop_by =
            sent.map(|at| at + control_timeout(hook_label!("session-agent-stop")));
        let running = state.ledger.running(now);
        if running != self.agents_running {
            self.agents_running = running;
            if running {
                self.idle = None;
            } else {
                self.reset_idle();
            }
        }
        let stop = self.stop.clone();
        let outcome = stop.with_reason(|stop| {
            if !self.closing {
                if stop.is_some() {
                    return Err(cancelled());
                }
                if !state.connected || events.is_closed() || self.control.is_closed() {
                    return Err(provider_exit());
                }
            }
            self.consume_provider_events(events, stop)
        });
        if outcome.is_err() && !self.closing {
            return outcome;
        }
        self.settle_approvals(close);
        if self.request.app_tools.is_some()
            && self.interrupt.is_some()
            && let Some(turn) = &self.turn
            && !state.turn_closed(turn.id)
        {
            state.stop_grants(turn.id);
        }
        let outcome = outcome.and(self.finish_turn()).and(self.settle_trees());
        if outcome.is_err() && !self.closing {
            return outcome;
        }
        // A mode change restarts the CLI, so running sub-agents stop first.
        if self.pending_mode.is_some()
            && (self.agents_running || !self.cli.is_empty())
            && self.interrupt.is_none()
            && !self.closing
        {
            self.interrupt(None)?;
        }
        if self.interrupt.is_some() {
            state.revoke_agents();
            if !self.any_turn() && !self.agents_running {
                self.resolve_interrupt(None);
                // Trees settled before this end, so the next stop starts afresh here.
                self.trees.limit_said &= self.interrupt.is_some();
                self.reset_idle();
            }
        }

        self.send_next_control(&mut state, close, eof);
        outcome
    }

    /// Hand the adapter the one control that is due, when its queue has room.
    fn send_next_control(
        &mut self,
        state: &mut ProviderState,
        close: &watch::Receiver<Option<String>>,
        eof: bool,
    ) {
        let control = self.control.clone();
        if self
            .approvals
            .iter()
            .all(|approval| approval.in_flight || approval.terminal.is_none())
            && let Ok(permit) = control.try_reserve()
        {
            if let Some(interrupt) = self.interrupt.as_mut().filter(|interrupt| !interrupt.sent) {
                let turn = self.turn.as_ref().map(|turn| turn.id);
                permit.send(Control::Interrupt(turn.unwrap_or(self.turn_count)));
                let cli = self.cli.iter().map(|turn| turn.id);
                for turn in turn.filter(|_| self.request.app_tools.is_none()).into_iter().chain(cli) {
                    state.stop_grants(turn);
                }
                interrupt.sent = true;
            } else if self.closing
                // Configured Codex needs the drain's verdict deadline before Close.
                && (!self.mode.configured_codex() || state.draining)
                && (eof || !self.any_turn() || self.interrupt_ack)
                && !self.input_closing
            {
                permit.send(Control::Close);
                self.input_closing = true;
            } else if self.pending_user_control(state.ledger.holds_new_turn())
                && !self.stop.is_set()
                && close.borrow().is_none()
            {
                if let Some((_, mode)) = &self.pending_mode {
                    let deadline = deadline_after(self.request.startup, Instant::now());
                    self.startup = Some(deadline);
                    permit.send(Control::SetMode {
                        mode: mode.clone(),
                        deadline,
                    });
                } else if let Some(title) = self
                    .pending_title
                    .as_mut()
                    .and_then(|(_, title)| title.take())
                {
                    permit.send(Control::SetTitle(title));
                } else {
                    self.begin_turn(permit, state);
                }
            }
        }
    }

    pub(super) fn consume_provider_events(
        &mut self,
        events: &mut mpsc::Receiver<ProviderEvent>,
        stop: Option<StopReason>,
    ) -> Result<()> {
        let mut outcome = Ok(());
        while let Some(event) = self
            .staged_provider_event
            .take()
            .or_else(|| events.try_recv().ok())
        {
            #[cfg(debug_assertions)]
            if !self.closing
                && !self.plan_receipt_released
                && matches!(
                    event,
                    ProviderEvent::ApprovalDispatched(_, approval::Outcome::PlanAccepted(_))
                )
                && crate::base::hooks::exit_gate_directory("plan-accept-receipt").is_some()
            {
                self.staged_provider_event = Some(event);
                break;
            }
            outcome = outcome.and(self.provider_event(event, stop));
            if outcome.is_err() && !self.closing {
                break;
            }
        }
        outcome
    }

    pub(super) fn finish_provider(&mut self, events: &mut mpsc::Receiver<ProviderEvent>) -> Result<()> {
        // Once the adapter has stopped, this is the last chance to account
        // for its published receipts before declaring the remaining writes lost.
        let outcome = self.consume_provider_events(events, self.stop.reason());
        while !self.approvals.is_empty() {
            self.resolve_approval(0, approval::Outcome::Unwritable("draining"));
        }
        outcome.and(self.finish_turn())
    }
}
