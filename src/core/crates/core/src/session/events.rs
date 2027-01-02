//! What an adapter reports to the driver, and the handle it reports through.

use super::*;

pub(crate) enum Control {
    Send { turn: u64, text: String },
    /// A turn that only compacts the context.
    Compact { turn: u64 },
    Interrupt(u64),
    SetMode { mode: String, deadline: Instant },
    SetTitle(String),
    Approval(approval::Dispatch),
    Close,
}

#[cfg_attr(not(debug_assertions), allow(dead_code))]
pub(crate) enum ProviderEvent {
    StartupControl { id: u64, pending: bool },
    Ready(Value, Option<u64>),
    Attested(Value, Option<u64>),
    /// The session after a reset is attested; this report is never merged.
    Cleared(Value, Option<u64>, gate::Replaced),
    /// The CLI left the session: its ID is no longer the chat's.
    Resetting,
    /// Whether the CLI names a command of its own that compacts.
    CompactCommand(bool),
    Event(u64, String, Value),
    /// An update of a turn that may have ended.
    Late(u64, &'static str, Value),
    RunUsage(crate::run::run_usage::UsageObservation),
    TurnUsage(u64, Option<crate::run::run_usage::RunUsage>),
    RunToolInventory(crate::rules::tool_inventory::ToolInventory),
    DroppedRequiredEvent(u64, &'static str, bool),
    /// An agent started although sub-agents are switched off.
    UnwantedAgent,
    /// The turn that runs took the end of this execution, by agent and number,
    /// into a model request: no turn of the CLI's own follows for it.
    AgentAnswered(String, u64),
    /// What the ledger reports about an execution, on its turn. True when the
    /// CLI will answer for its end in a turn of its own.
    Agent(u64, Value, bool),
    /// A sub-agent changed in the ledger; the driver reads it again.
    AgentsChanged,
    SessionEvent(&'static str, Value),
    TitleResult(std::result::Result<Value, Failure>),
    Approval(approval::Request),
    Withdraw(approval::Key),
    /// The ledger takes back the card of this ticket.
    Refused(u64),
    ApprovalDispatched(u64, approval::Outcome),
    /// The CLI started a turn of its own, under this number. Without a place
    /// for its end the app does not see it.
    CliStarted(u64, Option<tokio::sync::OwnedSemaphorePermit>),
    /// Its result, the user turn whose background work caused it and the
    /// execution it answers for, by agent and number.
    CliFinished(u64, &'static str, Option<u64>, Option<(String, u64)>),
    /// The answer of a user turn could not be told apart.
    Unassigned(u64),
    Finished(u64, &'static str),
    FinishedAfterInterrupt(u64, &'static str),
    /// Why the open turn fails, sent before its end. The chat stays usable.
    TurnFailure(u64, Failure),
    Interrupted(u64),
    InputClosed,
    RunCloseConfirmed(Instant),
    RunCloseFailed(Failure),
    Failed(Failure),
}

pub(crate) struct ProviderEvents {
    pub(crate) collect_usage: bool,
    #[cfg(test)]
    pub(super) test_hold: Option<Arc<transport::ApprovalHold>>,
    pub(super) claim: Arc<WriterClaim>,
    pub(super) events: mpsc::Sender<ProviderEvent>,
    pub(super) gate: Arc<Mutex<ProviderState>>,
    pub(super) approvals: Arc<Semaphore>,
    /// The writer's places for the ends of turns the CLI starts.
    pub(super) cli_places: Arc<Semaphore>,
    pub(super) stop: Stop,
    pub(super) close: watch::Receiver<Option<String>>,
}

impl ProviderEvents {
    #[cfg(test)]
    pub(crate) fn for_test() -> (Arc<Self>, mpsc::Receiver<ProviderEvent>) {
        Self::for_test_with_store(Store::new(Provider::Claude, None))
    }

    /// A close that nothing failed before has begun.
    #[cfg(test)]
    pub(crate) fn begin_close_for_test(&self) {
        self.gate.lock().unwrap().graceful_close_deadline = Some(Instant::now());
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_store(store: Store) -> (Arc<Self>, mpsc::Receiver<ProviderEvent>) {
        let (events, rx) = mpsc::channel(protocol::WRITER_QUEUE);
        let provider = Self {
            collect_usage: false,
            test_hold: None,
            claim: Arc::new(WriterClaim::new(store, None)),
            events,
            gate: Arc::new(Mutex::new(ProviderState::with_open_turns(8))),
            approvals: Arc::new(Semaphore::new(4)),
            cli_places: Arc::new(Semaphore::new(4)),
            stop: crate::system::process::stop_channel().1,
            close: watch::channel(None).1,
        };
        (Arc::new(provider), rx)
    }

    /// Decide every approval by `policy`.
    #[cfg(test)]
    pub(crate) fn set_test_policy(&self, policy: &str) {
        let mut state = self.gate.lock().unwrap();
        state.policy = Some(policy.into());
        state.ledger = authority::Ledger::new(Provider::Claude, authority::ChildRequests::AsBefore, true);
    }

    /// A place for the end of a turn the CLI started; None shows it to nobody.
    pub(crate) fn cli_place(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.cli_places).try_acquire_owned().ok()
    }

    /// Whether an automatic policy decides the approvals.
    pub(crate) fn has_policy(&self) -> bool {
        self.gate.lock().unwrap().policy.is_some()
    }

    pub(crate) async fn confirm_writer_claim(&self, id: &str, deadline: Instant) -> Result<()> {
        self.claim
            .confirm(Some(id), &self.stop, Some(deadline))
            .await
    }

    pub(crate) async fn claim_left_session(&self, id: &str, deadline: Instant) -> Result<()> {
        self.claim.claim_left(id, &self.stop, deadline).await
    }

    pub(crate) async fn switch_writer_claim(&self, id: &str, deadline: Instant) -> Result<()> {
        self.claim.switch(id, &self.stop, deadline).await
    }

    /// Report the session after a reset, with the claims it replaces.
    pub(crate) async fn send_cleared(&self, report: Value, reopen: Option<u64>) -> Result<()> {
        let replaced = gate::Replaced(Arc::clone(&self.claim));
        self.send(ProviderEvent::Cleared(report, reopen, replaced)).await
    }

    pub(crate) async fn confirm_run_close(&self) -> Result<()> {
        let permit = self.events.reserve().await.map_err(|_| provider_exit())?;
        permit.send(ProviderEvent::RunCloseConfirmed(Instant::now()));
        Ok(())
    }

    /// Update the account evidence at once. A queued event could be lost
    /// behind a cancel and leave a contradicted value in the result.
    pub(crate) fn account(&self, update: impl FnOnce(&mut crate::account::auth::Evidence)) {
        update(&mut self.gate.lock().unwrap().account);
    }

    pub(crate) async fn send(&self, event: ProviderEvent) -> Result<()> {
        self.deliver(event).await.map(drop)
    }

    /// Publish an approval request. False when the ledger refuses it by now,
    /// and nothing was published.
    pub(crate) async fn publish(&self, request: approval::Request) -> Result<bool> {
        self.deliver(ProviderEvent::Approval(request)).await
    }

    async fn deliver(&self, mut event: ProviderEvent) -> Result<bool> {
        // A connection that ends counts only after a stop this close wrote: judged
        // here, where the adapter saw the end, not when the driver reads it.
        if let ProviderEvent::Failed(error) = &mut event {
            let stopped = self.gate.lock().unwrap().close_stop_written;
            *error = error.clone().ended(error.connection_ended() && stopped);
        }
        if let ProviderEvent::Failed(error) | ProviderEvent::RunCloseFailed(error) = &event {
            // Stop provider writes even when the event queue delays delivery.
            self.stop_grants(u64::MAX);
            if crate::account::auth::invalidates_source(error.code) {
                self.account(crate::account::auth::Evidence::revoke);
            }
        }
        // A report carrying a native ID is acknowledged only after the driver
        // owns that ID. A provider may otherwise write before the report is consumed.
        if let ProviderEvent::Ready(report, _)
        | ProviderEvent::Attested(report, _)
        | ProviderEvent::Cleared(report, ..) = &event
        {
            self.claim
                .confirm(report["native_session_id"].as_str(), &self.stop, None)
                .await?;
        }
        let permit = self.events.reserve().await.map_err(|_| provider_exit())?;
        let mut state = self.gate.lock().unwrap();
        match &mut event {
            ProviderEvent::Approval(request) => {
                if state.input_closed {
                    return Ok(true);
                }
                if request.key.ticket.is_some() && state.closed(&request.key) {
                    return Ok(false);
                }
                if state.draining {
                    request.discard_action();
                }
                state.check_replacement(|key| key.same_native(&request.key))?;
                request.credit = Some(
                    Arc::clone(&self.approvals)
                        .try_acquire_owned()
                        .map_err(|_| {
                            Failure::protocol("The provider has too many live approvals.")
                        })?,
                );
                state.next_instance += 1;
                request.bind_instance(state.next_instance);
                state
                    .live
                    .retain(|live| !live.key.same_native(&request.key));
                if let Some(policy) = state.policy.as_deref() {
                    request.restrict_policy(policy);
                }
                let policy = state.policy.clone();
                state
                    .live
                    .push(approval::Live::with_policy(request, policy));
            }
            ProviderEvent::Withdraw(key) => state.live.retain(|live| &live.key != key),
            ProviderEvent::ApprovalDispatched(instance, approval::Outcome::Unwritable(_)) => {
                state.live.retain(|live| live.key.instance != *instance);
            }
            ProviderEvent::Finished(turn, _)
            | ProviderEvent::FinishedAfterInterrupt(turn, _)
            | ProviderEvent::Interrupted(turn) => {
                state.stop_grants(*turn);
            }
            _ => {}
        }
        if matches!(
            &event,
            ProviderEvent::Approval(_)
                | ProviderEvent::Withdraw(_)
                | ProviderEvent::ApprovalDispatched(_, approval::Outcome::Unwritable(_))
        ) {
            state.approvals_changed.send_replace(());
        }
        permit.send(event);
        Ok(true)
    }

    /// Read or change the ledger under the same gate as approval writes.
    pub(crate) fn ledger<T>(&self, change: impl FnOnce(&mut authority::Ledger) -> T) -> T {
        change(&mut self.gate.lock().unwrap().ledger)
    }

    pub(crate) fn retain_live<T>(&self, generation: u64, pending: &mut HashMap<String, T>) {
        let state = self.gate.lock().unwrap();
        pending.retain(|request, _| {
            state
                .live
                .iter()
                .any(|key| key.key.generation == generation && key.key.request == *request)
        });
    }

    /// Keep a synchronous provider write poll ordered with revocation.
    pub(crate) fn while_active<T>(&self, turn: Option<u64>, send: impl FnOnce() -> T) -> Option<T> {
        let state = self.gate.lock().unwrap();
        let close = self.close.borrow();
        self.stop.with_reason(|stop| {
            let blocked = state.draining
                || state.input_closed
                || turn.is_some_and(|turn| {
                    state.turn_closed(turn)
                        || state.app_turn_deadline.is_some_and(|(active, by)| {
                            turn == active && Instant::now() >= by
                        })
                })
                || stop.is_some()
                || close.is_some();
            (!blocked).then(send)
        })
    }

    /// Once the native turn is ending, queued replies can only refuse.
    pub(crate) fn stop_grants(&self, turn: u64) {
        self.gate.lock().unwrap().stop_grants(turn);
        #[cfg(test)]
        if let Some(hold) = &self.test_hold {
            hold.stopped.notify_one();
        }
    }

    /// Revoke every sub-agent of the turns so far.
    pub(crate) fn revoke_agents(&self) {
        self.gate.lock().unwrap().revoke_agents();
    }

    pub(crate) fn grants_stopped(&self, turn: u64) -> bool {
        self.gate.lock().unwrap().turn_closed(turn)
    }

    pub(crate) fn approval_changes(&self) -> watch::Receiver<()> {
        self.gate.lock().unwrap().approvals_changed.subscribe()
    }

    /// Deadline for a clean provider exit after an explicit or idle close.
    pub(crate) fn graceful_close_deadline(&self) -> Option<Instant> {
        self.gate.lock().unwrap().graceful_close_deadline
    }

    /// End a session whose provider process is not running yet. Only a close, or
    /// the caller going away, ends it cleanly; any other control is `unexpected`.
    pub(crate) async fn closed_before_spawn(
        &self,
        command: Option<Control>,
        unexpected: Failure,
    ) -> crate::base::failure::Result<()> {
        if !matches!(command, Some(Control::Close) | None) {
            return Err(unexpected.into());
        }
        self.close_input(|| {}).await?;
        Ok(())
    }

    // Keep input writable if a newly published instance still needs a refusal.
    // Once this succeeds, a later stdout request cannot reopen provider stdin.
    pub(crate) async fn close_input(&self, cutoff: impl FnOnce()) -> Result<bool> {
        let permit = self.events.reserve().await.map_err(|_| provider_exit())?;
        let mut state = self.gate.lock().unwrap();
        if !state.live.is_empty() {
            return Ok(false);
        }
        if state.input_closed {
            return Ok(true);
        }
        cutoff();
        state.input_closed = true;
        permit.send(ProviderEvent::InputClosed);
        Ok(true)
    }

    #[cfg(debug_assertions)]
    pub(super) fn live_request(&self, name: &str) -> Option<approval::Key> {
        self.gate
            .lock()
            .unwrap()
            .live
            .iter()
            .find(|live| live.key.request == name)
            .map(|live| live.key.clone())
    }
}

impl Drop for ProviderEvents {
    fn drop(&mut self) {
        self.gate.lock().unwrap().connected = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No host command reaches an adapter before its CLI runs, so only a direct call
    /// can show that any control but a close fails the start.
    #[tokio::test]
    async fn only_a_close_ends_a_session_before_its_cli_runs() {
        let unexpected = || Failure::new("core_error", "Synthetic unexpected control.");
        for command in [Some(Control::Close), None] {
            let (events, mut received) = ProviderEvents::for_test();
            events.closed_before_spawn(command, unexpected()).await.unwrap();
            assert!(matches!(received.try_recv(), Ok(ProviderEvent::InputClosed)));
        }
        let (events, mut received) = ProviderEvents::for_test();
        let failed = events.closed_before_spawn(Some(Control::Interrupt(1)), unexpected());
        let Err(crate::base::failure::Error::Fail(failure)) = failed.await else {
            panic!("an unexpected control has to fail the start");
        };
        assert_eq!((failure.code, failure.message), ("core_error", unexpected().message));
        assert!(received.try_recv().is_err());
    }
}
