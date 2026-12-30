//! One session, from its prepared adapter to its result.

use super::*;
use crate::account::auth::AuthSource;

/// What the caller of the session lends it until it ends.
struct Caller<'c> {
    id: &'c RunIdentity,
    writer: &'c Writer,
    frames: &'c mut mpsc::Receiver<Inbound>,
    close: &'c mut watch::Receiver<Option<String>>,
    stop: &'c Stop,
}

/// The outcome of a session and what its result frame names.
type Ended = (Result<()>, Value, Option<AuthSource>);

// Keep typed tests on the same adapter preparation, driver and cleanup path as stdio.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_open(
    id: RunIdentity,
    request: Result<OpenSession>,
    writer: &Writer,
    mut frames: mpsc::Receiver<Inbound>,
    mut close: watch::Receiver<Option<String>>,
    stop: &Stop,
    start: Instant,
    mut mode: Mode<'_>,
) {
    let prepared = prepare(
        &id, request, writer, &mut frames, &mut close, stop, start, &mut mode,
    )
    .await;
    let (outcome, native_id, auth_source) = match prepared {
        Ok(Some(prepared)) => {
            let caller = Caller {
                id: &id,
                writer,
                frames: &mut frames,
                close: &mut close,
                stop,
            };
            serve_prepared(prepared, caller, mode.reborrow()).await
        }
        Ok(None) => (Ok(()), Value::Null, None),
        Err(error) => (Err(error), Value::Null, None),
    };
    if mode.complete(outcome.as_ref().err()) {
        return;
    }
    write_session_result(writer, &id, outcome, native_id, auth_source);
}

/// Start the adapter, drive the session over it and settle everything it left.
async fn serve_prepared(prepared: Prepared, caller: Caller<'_>, mut mode: Mode<'_>) -> Ended {
    let Prepared {
        adapter,
        request,
        startup,
        claim,
        modes,
    } = prepared;
    let collect_usage = mode.one_turn().is_some_and(one_turn::State::collect_usage);
    let (provider, mut events) = provider_side(&caller, &request, &claim, collect_usage);
    let gate = provider.gate.clone();
    let mut transport = adapter.start(&request, provider, startup);
    transport.permission_modes = modes;
    #[cfg(debug_assertions)]
    if transport.trace_cleanup {
        caller.writer.observe_session_cleanup(false);
    }
    let ((arm, deadlines), (elapsed, mut alarms)) = (watch::channel(None), mpsc::channel(1));
    let timer = tokio::spawn(run_timer(deadlines, elapsed));
    let mut session = Session::new(caller.id, caller.writer, &request, &transport, gate, caller.stop, startup, mode.reborrow());
    let outcome = session
        .drive(
            caller.frames,
            caller.close,
            &mut events,
            &arm,
            &mut alarms,
            caller.stop,
        )
        .await;
    let drain_deadline = drain_by(&mut session, &outcome);
    let outcome = session
        .drain(
            outcome,
            caller.frames,
            caller.close,
            &mut events,
            caller.stop,
            drain_deadline,
        )
        .await;
    for task in std::mem::take(&mut transport.tasks).into_iter().chain([timer]) {
        task.abort();
        let _ = task.await;
    }
    let outcome = end_work(&mut session, outcome, &mut events);
    let outcome = release(&mut session, &mut transport, &claim, outcome).await;
    let auth_source = session.gate.lock().unwrap().account.source();
    (outcome, session.native_id, auth_source)
}

/// The sender the adapter reports through, and the end the driver reads.
fn provider_side(
    caller: &Caller<'_>,
    request: &OpenSession,
    claim: &Arc<WriterClaim>,
    collect_usage: bool,
) -> (ProviderEvents, mpsc::Receiver<ProviderEvent>) {
    let (events_tx, events) = mpsc::channel(protocol::WRITER_QUEUE);
    let gate = Arc::new(Mutex::new(ProviderState {
        policy: request.approval_policy.clone(),
        provider: Some(caller.id.provider),
        ledger: authority::Ledger::for_session(caller.id.provider, request),
        ..ProviderState::default()
    }));
    let provider = ProviderEvents {
        collect_usage,
        #[cfg(test)]
        test_hold: transport::TEST_APPROVAL_HOLD.try_with(Clone::clone).ok(),
        claim: Arc::clone(claim),
        events: events_tx,
        gate,
        approvals: Arc::new(Semaphore::new(protocol::WRITER_QUEUE + 1)),
        cli_places: caller.writer.cli_places(),
        stop: caller.stop.clone(),
        close: caller.close.clone(),
    };
    (provider, events)
}

/// Until when the drain may wait; a configured run also learns it.
fn drain_by(session: &mut Session<'_>, outcome: &Result<()>) -> Instant {
    let now = Instant::now();
    let mut drain_deadline = now + CLOSE_GRACE;
    if let Some(run) = session.mode.one_turn_mut() {
        if outcome.is_ok() && !session.stop.is_set() {
            drain_deadline = run.codex_drain_deadline(now).unwrap_or(drain_deadline);
        }
        run.set_close_verdict_deadline(drain_deadline);
    }
    drain_deadline
}

/// With the adapter stopped, end what still waits or runs.
fn end_work(
    session: &mut Session<'_>,
    outcome: Result<()>,
    events: &mut mpsc::Receiver<ProviderEvent>,
) -> Result<()> {
    let outcome = outcome.and(session.finish_provider(events));
    let pending_error = outcome
        .as_ref()
        .err()
        .cloned()
        .unwrap_or_else(provider_exit);
    session.reject_send(&pending_error);
    let turn_outcome = if outcome
        .as_ref()
        .is_err_and(|failure| failure.code != "cancelled")
    {
        "failed"
    } else {
        "interrupted"
    };
    session.end_turns(turn_outcome, &pending_error);
    outcome
}

/// Let the adapter and the processes settle, then give up the claim.
async fn release(
    session: &mut Session<'_>,
    transport: &mut Transport,
    claim: &WriterClaim,
    outcome: Result<()>,
) -> Result<()> {
    let outcome = if let Some(cleanup) = transport.cleanup.take() {
        let cleaned = cleanup.await;
        #[cfg(debug_assertions)]
        if transport.trace_cleanup {
            session.writer.observe_session_cleanup(true);
        }
        outcome.and(cleaned)
    } else {
        outcome
    };
    let cleanup_deadline = session
        .gate
        .lock()
        .unwrap()
        .graceful_close_deadline
        .unwrap_or_else(Instant::now);
    let cleanup = crate::system::process::settle_operation(cleanup_deadline).await;
    let outcome = outcome.and(cleanup).and(claim.release());
    let outcome = if session.stop.reason() == Some(StopReason::Invalid) {
        Err(invalid())
    } else {
        outcome
    };
    #[cfg(debug_assertions)]
    let outcome = outcome.and(transport.admission_dir.as_deref().map_or(Ok(()), |dir| {
        scripted::record_admitted(dir, &session.commands)
    }));
    outcome
}
