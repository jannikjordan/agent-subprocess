//! Interactive session lifecycle shared by provider adapters.

pub(crate) mod approval;
mod approval_cards;
pub(crate) mod authority;
mod cli_turns;
mod commands;
mod compaction;
mod dispatch;
mod driver;
mod events;
mod gate;
pub(crate) mod one_turn;
mod prepare;
mod request;
#[cfg(debug_assertions)]
mod scripted;
pub(crate) mod transport;
mod tree_events;
mod trees;
mod turns;

use commands::write_command_result;
use dispatch::WritingApproval;
pub(crate) use dispatch::{ApprovalWrite, Replacement};
use driver::{Interrupt, Session, Turn};
pub(crate) use events::{Control, ProviderEvent, ProviderEvents};
use gate::{ProviderState, WriterClaim, cancels_one};
use one_turn::Mode;
pub(crate) use request::OpenSession;
use prepare::{Prepared, prepare};
use request::{identifier, invalid, mode_request, require_mode_mapping};

use crate::system::claims::{Claim, Store};
use crate::rules::evidence;
use crate::base::failure::Failure;
use crate::run::operation::deadline_after;
use crate::system::process::{Stop, StopReason};
use crate::wire::protocol::{self, Inbound, ModelSelection, RunIdentity, SessionCapacity, Writer};
use crate::providers::{
    Provider, claude_session, codex_app_server,
};
use crate::screening::user_cli;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::hash::{BuildHasher, RandomState};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until};

pub(crate) const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const CLOSE_GRACE: Duration = Duration::from_secs(5);

// The user's cutoff expires before the automatic refusal can be written.
// Give the refusal a short budget for I/O without extending a grant.
const APPROVAL_REFUSAL_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const TEXT_LIMIT: usize = crate::rules::run_rules::MAX_PROMPT_BYTES;
const REVIEW_ID_PREFIX: &str = "review:";
const COMMAND_LIMIT: usize = crate::rules::run_rules::RECEIPT_FRAMES - 1;

// The adapter must be able to take a full turn's refusals, interrupt and EOF.
pub(crate) const CONTROL_QUEUE: usize = protocol::WRITER_QUEUE + 2;

type Result<T> = std::result::Result<T, Failure>;

/// The limit of one provider control step.
fn control_timeout(stage: &str) -> Duration {
    crate::base::hooks::session_control_timeout(stage).unwrap_or(CONTROL_TIMEOUT)
}

/// The deadline of one provider control step that starts now.
pub(crate) fn control_deadline(stage: &str) -> Instant {
    Instant::now() + control_timeout(stage)
}

pub(crate) trait Adapter {
    /// The store used by this adapter's provider process.
    fn store(&self, provider: Provider, cwd: &Path) -> Store;

    /// Modes beyond the legacy three that the adapter can launch and attest.
    fn permission_modes(&self) -> &'static [&'static str] {
        &[]
    }

    fn start(
        self: Box<Self>,
        request: &OpenSession,
        events: ProviderEvents,
        startup: Instant,
    ) -> Transport;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TitleControl {
    Unsupported,
    Independent,
    Prompt,
}

pub(crate) struct Transport {
    control: mpsc::Sender<Control>,
    title_control: TitleControl,
    permission_modes: &'static [&'static str],
    tasks: Vec<JoinHandle<()>>,
    // The adapter retains its containment owner until the session asks it to settle.
    cleanup: Option<Pin<Box<dyn Future<Output = Result<()>>>>>,
    #[cfg(debug_assertions)]
    trace_cleanup: bool,
    #[cfg(debug_assertions)]
    observations: watch::Sender<scripted::Observations>,
    #[cfg(debug_assertions)]
    admission_dir: Option<std::path::PathBuf>,
}

impl Transport {
    pub(crate) fn with_cleanup(mut self, followup: impl Future<Output = ()> + 'static) -> Self {
        let cleanup = self.cleanup.take();
        self.cleanup = Some(Box::pin(async move {
            let outcome = match cleanup {
                Some(cleanup) => cleanup.await,
                None => Ok(()),
            };
            followup.await;
            outcome
        }));
        self
    }

    pub(crate) fn managed(
        control: mpsc::Sender<Control>,
        title_control: TitleControl,
        cleanup: impl Future<Output = ()> + 'static,
    ) -> Self {
        Self {
            control,
            title_control,
            permission_modes: &[],
            tasks: Vec::new(),
            // A managed adapter's worker contains its own process, so its
            // cleanup has no failure for the session to report.
            cleanup: Some(Box::pin(async move {
                cleanup.await;
                Ok(())
            })),
            #[cfg(debug_assertions)]
            trace_cleanup: false,
            #[cfg(debug_assertions)]
            observations: watch::channel(scripted::Observations::default()).0,
            #[cfg(debug_assertions)]
            admission_dir: None,
        }
    }
}

/// A scripted adapter of a configured run feeds its own child process in tests.
#[cfg(debug_assertions)]
#[cfg_attr(not(test), allow(unused_mut, unused_variables))]
fn scripted_child(mut script: scripted::Script, mode: &Mode<'_>) -> Box<dyn Adapter> {
    #[cfg(test)]
    {
        script.one_turn = mode.one_turn().map(one_turn::State::child_inputs);
    }
    Box::new(script)
}

async fn adapter(
    provider: Provider,
    request: &OpenSession,
    stop: &Stop,
    startup: Instant,
    mode: &mut Mode<'_>,
) -> Result<Box<dyn Adapter>> {
    #[cfg(test)]
    if mode.one_turn().is_some()
        && let Some(path) = one_turn::adapter_path(provider)
    {
        return Ok(scripted_child(scripted::load(&path)?, mode));
    }
    if let Some(run) = mode.one_turn_mut().filter(|run| run.is_codex()) {
        let settings = run.codex_settings();
        let adapter = codex_app_server::prepare_configured(request, settings, stop, startup).await?;
        run.native_adapter_selected();
        return Ok(Box::new(adapter));
    }
    #[cfg(debug_assertions)]
    if let Some(path) = crate::base::hooks::get(crate::base::hooks::ADAPTER) {
        let load = tokio::task::spawn_blocking(move || scripted::load(Path::new(&path)));
        let script = crate::system::process::before_stop(load, stop, startup)
            .await
            .map_err(|error| {
                if error.code == "timeout" {
                    startup_timeout()
                } else {
                    error
                }
            })?
            .map_err(|_| Failure::new("core_error", "The adapter could not be loaded."))??;
        return Ok(scripted_child(script, mode));
    }
    if let Some(config) = &request.app_tools {
        let config = Arc::clone(config);
        return Ok(Box::new(
            claude_session::app_tools::session::prepare(request, config, stop, startup).await?,
        ));
    }
    if provider == Provider::Codex && evidence::supports(provider, evidence::INTERACTIVE) {
        return Ok(Box::new(
            codex_app_server::prepare(request, stop, startup).await?,
        ));
    }
    if (mode.one_turn().is_some() && provider == Provider::Claude) || claude_session::supported(provider) {
        let policy = mode.one_turn().and_then(one_turn::State::claude_policy);
        let adapter = claude_session::prepare(request, policy, stop, startup).await?;
        if let Some(run) = mode.one_turn_mut() {
            run.native_adapter_selected();
        }
        return Ok(Box::new(adapter));
    }
    Err(Failure::unsupported("The provider does not support interactive sessions."))
}

pub(crate) async fn run(
    id: RunIdentity,
    frame: Option<Map<String, Value>>,
    writer: &Writer,
    frames: mpsc::Receiver<Inbound>,
    close: watch::Receiver<Option<String>>,
    stop: &Stop,
    start: Instant,
    mode: Mode<'_>,
) {
    let one_turn = mode.one_turn().is_some();
    let request = frame
        .ok_or_else(invalid)
        .and_then(|frame| OpenSession::parse(id.provider, frame, one_turn));
    run_open(id, request, writer, frames, close, stop, start, mode).await;
}

// Keep typed tests on the same adapter preparation, driver and cleanup path as stdio.
#[allow(clippy::too_many_arguments)]
async fn run_open(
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
            let Prepared {
                adapter,
                request,
                startup,
                claim,
                modes,
            } = prepared;
            let (events_tx, mut events) = mpsc::channel(protocol::WRITER_QUEUE);
            let gate = Arc::new(Mutex::new(ProviderState {
                policy: request.approval_policy.clone(),
                provider: Some(id.provider),
                ledger: authority::Ledger::for_session(id.provider, &request),
                ..ProviderState::default()
            }));
            let mut transport = adapter.start(
                &request,
                ProviderEvents {
                    collect_usage: mode.one_turn().is_some_and(one_turn::State::collect_usage),
                    #[cfg(test)]
                    test_hold: transport::TEST_APPROVAL_HOLD.try_with(Clone::clone).ok(),
                    claim: Arc::clone(&claim),
                    events: events_tx,
                    gate: gate.clone(),
                    approvals: Arc::new(Semaphore::new(protocol::WRITER_QUEUE + 1)),
                    cli_places: writer.cli_places(),
                    stop: stop.clone(),
                    close: close.clone(),
                },
                startup,
            );
            transport.permission_modes = modes;
            #[cfg(debug_assertions)]
            if transport.trace_cleanup {
                writer.observe_session_cleanup(false);
            }
            let ((arm, deadlines), (elapsed, mut alarms)) = (watch::channel(None), mpsc::channel(1));
            let timer = tokio::spawn(run_timer(deadlines, elapsed));
            let mut session = Session::new(&id, writer, &request, &transport, gate, stop, startup, mode.reborrow());
            let outcome = session
                .drive(
                    &mut frames,
                    &mut close,
                    &mut events,
                    &arm,
                    &mut alarms,
                    stop,
                )
                .await;
            let now = Instant::now();
            let mut drain_deadline = now + CLOSE_GRACE;
            if let Some(run) = session.mode.one_turn_mut() {
                if outcome.is_ok() && !stop.is_set() {
                    drain_deadline = run.codex_drain_deadline(now).unwrap_or(drain_deadline);
                }
                run.set_close_verdict_deadline(drain_deadline);
            }
            let outcome = session
                .drain(
                    outcome,
                    &mut frames,
                    &close,
                    &mut events,
                    stop,
                    drain_deadline,
                )
                .await;
            for task in transport.tasks.into_iter().chain([timer]) {
                task.abort();
                let _ = task.await;
            }
            let outcome = outcome.and(session.finish_provider(&mut events));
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
            let outcome = if let Some(cleanup) = transport.cleanup {
                let cleaned = cleanup.await;
                #[cfg(debug_assertions)]
                if transport.trace_cleanup {
                    writer.observe_session_cleanup(true);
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
            let outcome = if stop.reason() == Some(StopReason::Invalid) {
                Err(invalid())
            } else {
                outcome
            };
            #[cfg(debug_assertions)]
            let outcome = outcome.and(transport.admission_dir.as_deref().map_or(Ok(()), |dir| {
                scripted::record_admitted(dir, &session.commands)
            }));
            let auth_source = session.gate.lock().unwrap().account.source();
            (outcome, session.native_id, auth_source)
        }
        Ok(None) => (Ok(()), Value::Null, None),
        Err(error) => (Err(error), Value::Null, None),
    };
    if mode.complete(outcome.as_ref().err()) {
        return;
    }
    write_session_result(writer, &id, outcome, native_id, auth_source);
}
fn write_session_result(
    writer: &Writer,
    id: &RunIdentity,
    outcome: Result<()>,
    native_id: Value,
    auth_source: Option<crate::account::auth::AuthSource>,
) {
    let status = match outcome.as_ref().err().map(|error| error.code) {
        None => "closed",
        Some("timeout") => "timed_out",
        Some("cancelled") => "cancelled",
        Some(_) => "failed",
    };
    let auth_source =
        crate::account::auth::result_source(auth_source, outcome.as_ref().err().map(|error| error.code));
    let mut result = json!({
        "session_ref": id.run_id, "provider": id.provider.name(), "status": status,
        "error": outcome.err().map(|error| error.to_json()), "native_session_id": native_id,
    });
    if let Some(source) = auth_source {
        result[crate::account::auth::AUTH_SOURCE] = json!(source);
    }
    writer.finish_session(result);
}

pub(super) struct Command {
    pub(super) id: String,
    pub(super) result: OwnedSemaphorePermit,
}

fn output_closed() -> Failure {
    Failure::new("core_error", "The SDK output closed.")
}

fn provider_exit() -> Failure {
    Failure::new(
        "provider_error",
        "The interactive provider connection closed.",
    )
}

fn event_backlog() -> Failure {
    Failure::new("cancelled", "The SDK stopped reading the turn's events.")
        .with_reason("event_backlog_full")
}

fn startup_timeout() -> Failure {
    Failure::new("timeout", "The interactive provider did not become ready.")
}

fn cancelled() -> Failure {
    Failure::new("cancelled", "The interactive session was cancelled.")
}

fn input_stop(
    stop: &Stop,
    frames: &mut mpsc::Receiver<Inbound>,
    close: &watch::Receiver<Option<String>>,
    admitted: &HashSet<String>,
) -> Failure {
    if stop.reason() == Some(StopReason::Invalid) {
        return invalid();
    }
    // Stateless frame errors reach Stop directly. Check queued identifiers
    // for the remaining frame error without admitting any more commands.
    let mut queued = HashSet::new();
    let priority = close.borrow();
    if priority.has_changed()
        && let Some(id) = priority.as_ref()
    {
        if admitted.contains(id) {
            return invalid();
        }
        queued.insert(id.clone());
    }
    while let Ok(Inbound::Command(id, _)) = frames.try_recv() {
        if admitted.contains(&id) || !queued.insert(id) {
            return invalid();
        }
    }
    cancelled()
}

fn admit_id(seen: &mut HashSet<String>, id: &str, limit: usize) -> Result<()> {
    if seen.contains(id) {
        return Err(invalid());
    }
    if seen.len() >= limit {
        return Err(Failure::new(
            "command_limit",
            "The session reached its command limit.",
        ));
    }
    seen.insert(id.to_owned());
    Ok(())
}

#[test]
fn command_budget_retains_the_oldest_id_and_refuses_overflow() {
    let mut seen = HashSet::new();
    for id in ["first", "second", "third"] {
        admit_id(&mut seen, id, 3).unwrap();
    }
    assert_eq!(
        admit_id(&mut seen, "first", 3).unwrap_err().code,
        "invalid_request"
    );
    assert_eq!(
        admit_id(&mut seen, "fourth", 3).unwrap_err().code,
        "command_limit"
    );
    assert_eq!(seen.len(), 3);
}

#[test]
fn queued_duplicate_precedes_cancel() {
    let (signal, stop) = crate::system::process::stop_channel();
    signal.request(StopReason::Cancel);
    for (admitted, queued) in [
        (HashSet::from(["old".to_owned()]), vec!["old"]),
        (HashSet::new(), vec!["new", "new"]),
    ] {
        let (sender, mut frames) = mpsc::channel(2);
        for id in queued {
            sender
                .try_send(Inbound::Command(id.to_owned(), Map::new()))
                .unwrap();
        }
        assert_eq!(
            input_stop(&stop, &mut frames, &watch::channel(None).1, &admitted).code,
            "invalid_request"
        );
    }
}

async fn receive(
    frames: &mut mpsc::Receiver<Inbound>,
    writer: &Writer,
) -> Result<(Option<Inbound>, OwnedSemaphorePermit)> {
    let slot = writer
        .command_slot()
        .await
        .ok_or_else(output_closed)?;
    Ok((frames.recv().await, slot))
}

async fn run_timer(
    mut deadlines: watch::Receiver<Option<Instant>>,
    elapsed: mpsc::Sender<Instant>,
) {
    loop {
        let deadline = *deadlines.borrow_and_update();
        if let Some(deadline) = deadline {
            tokio::select! {
                () = sleep_until(deadline) => {
                    if elapsed.send(deadline).await.is_err() { return; }
                }
                changed = deadlines.changed() => {
                    if changed.is_err() { return; }
                    continue;
                }
            }
        }
        if deadlines.changed().await.is_err() {
            return;
        }
    }
}

fn unsupported() -> Failure {
    Failure::new(
        "unsupported_operation",
        "The adapter does not support this command.",
    )
}

fn session_closing() -> Failure {
    Failure::new("session_closing", "The session is closing.")
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use crate::system::process::stop_channel;
    use crate::providers::Provider;

    #[test]
    fn open_session_refuses_app_tools_and_the_removed_attestation() {
        for (field, accepted) in [
            ("", true),
            (r#","app_tools":{}"#, false),
            (r#","host_policy_attested":true"#, false),
        ] {
            let text = format!(
                r#"{{"type":"open_session","session_ref":"s","provider":"claude","cwd":".","permissions":"user_cli","workspace_trusted":true,"approval_mode":"ask"{field}}}"#
            );
            let Inbound::OpenSession(id, Some(frame)) =
                crate::wire::protocol::parse_frame(text.as_bytes(), true)
            else {
                panic!("attributable request");
            };
            let parsed = OpenSession::parse(id.provider, frame, false);
            assert_eq!(parsed.is_ok(), accepted, "{field}");
        }
    }

    pub(super) fn with_turn(
        test: impl FnOnce(
            Session<'_>,
            mpsc::Receiver<Control>,
            ProviderEvents,
            mpsc::Receiver<ProviderEvent>,
            crate::system::process::StopHandle,
        ),
    ) {
        with_policy_turn(None, test);
    }

    /// A configured Codex session whose run state the test owns.
    fn with_codex_run(
        test: impl FnOnce(
            Session<'_>,
            mpsc::Receiver<Control>,
            ProviderEvents,
            mpsc::Receiver<ProviderEvent>,
            crate::system::process::StopHandle,
        ),
    ) {
        let mut run = one_turn::State::for_test(Provider::Codex);
        with_mode_turn(Mode::OneTurn(&mut run), None, false, None, test);
    }

    fn with_policy_turn(
        policy: Option<&str>,
        test: impl FnOnce(
            Session<'_>,
            mpsc::Receiver<Control>,
            ProviderEvents,
            mpsc::Receiver<ProviderEvent>,
            crate::system::process::StopHandle,
        ),
    ) {
        with_request_turn(policy, None, test);
    }

    fn with_request_turn(
        policy: Option<&str>,
        app_tools: Option<Arc<claude_session::app_tools::Config>>,
        test: impl FnOnce(
            Session<'_>,
            mpsc::Receiver<Control>,
            ProviderEvents,
            mpsc::Receiver<ProviderEvent>,
            crate::system::process::StopHandle,
        ),
    ) {
        with_mode_turn(Mode::Chat, policy, false, app_tools, test);
    }

    fn with_mode_turn(
        mode: Mode<'_>,
        policy: Option<&str>,
        policy_decision: bool,
        app_tools: Option<Arc<claude_session::app_tools::Config>>,
        test: impl FnOnce(
            Session<'_>,
            mpsc::Receiver<Control>,
            ProviderEvents,
            mpsc::Receiver<ProviderEvent>,
            crate::system::process::StopHandle,
        ),
    ) {
        let (signal, stop) = stop_channel();
        let writer = Writer::new();
        let id = RunIdentity {
            run_id: "s".into(),
            provider: Provider::Codex,
        };
        let request = OpenSession {
            cwd: ".".into(),
            executable: None,
            mode: "ask".into(),
            family: None,
            selection: ModelSelection {
                model: None,
                effort: None,
            },
            title: None,
            resume: None,
            ephemeral: false,
            trust_workspace: false,
            environment: Vec::new(),
            startup: 120.0,
            turn: app_tools.as_ref().map(|_| 5.0),
            approval_timeout: None,
            approval_policy: policy.map(str::to_owned),
            policy_decision,
            child_requests: authority::ChildRequests::Detached,
            provider_turns: false,
            context_events: false,
            context_window: None,
            sub_agents: Default::default(),
            app_tools,
            idle: None,
        };
        let (control, controls) = mpsc::channel(1);
        let transport = Transport {
            control,
            title_control: TitleControl::Unsupported,
            permission_modes: &[],
            tasks: Vec::new(),
            cleanup: None,
            trace_cleanup: false,
            observations: watch::channel(scripted::Observations::default()).0,
            admission_dir: Default::default(),
        };
        let (events, rx) = mpsc::channel(protocol::WRITER_QUEUE);
        let gate = Arc::new(Mutex::new(ProviderState {
            policy: policy.map(str::to_owned),
            ..ProviderState::default()
        }));
        let provider = ProviderEvents {
            collect_usage: false,
            test_hold: None,
            claim: Arc::new(WriterClaim::new(Store::new(id.provider, None), None)),
            events,
            gate: gate.clone(),
            approvals: Arc::new(Semaphore::new(4)),
            cli_places: writer.cli_places(),
            stop: stop.clone(),
            close: watch::channel(None).1,
        };
        let mut session = Session::new(
            &id,
            &writer,
            &request,
            &transport,
            gate,
            &stop,
            Instant::now(),
            mode,
        );
        session.startup = None;
        provider.ledger(|ledger| ledger.turn_opened(1));
        session.turn = Some(Turn::new(1, writer.turn_slot(), None));
        test(session, controls, provider, rx, signal);
    }

    #[test]
    fn a_context_reading_on_a_full_queue_replaces_the_older_one_and_fails_no_turn() {
        with_request_turn(None, None, |mut session, _, _, _, _| {
            for _ in 0..protocol::WRITER_QUEUE {
                assert!(session.emit("plan", Some(1), json!({}), SessionCapacity::Event));
            }
            for used in [1, 2] {
                let data = json!({"used_tokens":used, "window_tokens":100});
                session.provider_event(ProviderEvent::SessionEvent("context", data), None).unwrap();
            }
            assert!(!session.backlog);
            let readings: Vec<Value> = std::iter::from_fn(|| session.writer.take_session_event())
                .filter(|frame| frame["kind"] == "context")
                .map(|frame| frame["data"]["used_tokens"].clone())
                .collect();
            assert_eq!(readings, [json!(2)]);
        });
    }

    #[test]
    fn a_reported_sign_in_failure_revokes_the_source_before_it_is_consumed() {
        for (code, expected) in [
            ("provider_error", Some(crate::account::auth::AuthSource::Subscription)),
            ("auth_required", None),
            ("subscription_required", None),
            ("auth_check_failed", None),
        ] {
            with_request_turn(None, None, |_, _, provider, _, _| {
                provider.account(|account| account.confirm(None));
                runtime()
                    .block_on(provider.send(ProviderEvent::Failed(Failure::new(code, "Synthetic."))))
                    .unwrap();
                // A cancel can still end the session before it reads the failure.
                assert_eq!(provider.gate.lock().unwrap().account.source(), expected, "{code}");
            });
        }
    }

    #[test]
    fn app_tools_revokes_grants_before_interrupt_dispatch() {
        let cwd = std::env::current_dir().unwrap();
        let data = json!({
            "permissions":"app_tools", "session":"ephemeral", "app_tools":
            json!({"command":cwd.join("synthetic"), "allowed_tools":["ping"]}).to_string()
        });
        let config = claude_session::app_tools::session_config(
            Provider::Claude, data.as_object().unwrap(),
        ).unwrap().map(Arc::new);
        assert!(config.is_some());
        for expires in [false, true] {
            with_request_turn(None, config.clone(), |mut session, mut controls, provider, _, _| {
                runtime().block_on(async {
                    tokio::time::pause();
                    // The fixture opened turn 1, so the next one is turn 2.
                    session.turn = None;
                    session.pending_send = Some((
                        Command {
                            id: "send".into(),
                            result: session.writer.command_slots_for_test(),
                        },
                        Some("first".into()),
                    ));
                    let control = session.control.clone();
                    session.begin_turn(control.try_reserve().unwrap(), &mut provider.gate.lock().unwrap());
                    assert!(provider.while_active(Some(2), || ()).is_some());
                    if expires {
                        tokio::time::advance(Duration::from_secs(5)).await;
                    } else {
                        session.command(
                            "interrupt".into(),
                            json!({"type":"interrupt"}).as_object().unwrap().clone(),
                            session.writer.command_slots_for_test(),
                        ).unwrap();
                    }
                    // The native send still occupies the queue. Neither the alarm
                    // nor the interrupt command can have run the adapter yet.
                    assert!(provider.while_active(Some(2), || ()).is_none());
                    assert!(provider.while_active(None, || ()).is_some());
                    assert!(matches!(controls.try_recv(), Ok(Control::Send { turn: 2, .. })));
                    assert!(controls.try_recv().is_err());
                });
            });
        }
    }

    #[test]
    fn session_turn_usage_survives_a_discarded_update_under_backlog() {
        with_turn(|mut session, _controls, _provider, _rx, _signal| {
            for _ in 0..protocol::WRITER_QUEUE {
                assert!(session.emit("answer_snapshot", Some(1), json!({"text":"fixture"}), SessionCapacity::Event));
            }
            let summary = crate::run::run_usage::RunUsage {
                input_tokens: Some(31),
                cache_write_input_tokens: Some(7),
                output_tokens: Some(9),
                ..Default::default()
            };
            session.provider_event(ProviderEvent::TurnUsage(1, Some(summary)), None).unwrap();
            session.provider_event(
                ProviderEvent::Event(1, "usage".into(), json!({"usage":{"input_tokens":80}})), None,
            ).unwrap();
            assert!(session.backlog);
            session.provider_event(ProviderEvent::Finished(1, "interrupted"), None).unwrap();
            session.finish_turn().unwrap();
            let mut terminal = None;
            while let Some(event) = session.writer.take_session_event() {
                assert_ne!(event["kind"], "usage");
                if event["kind"] == "turn_finished" {
                    terminal = Some(event);
                }
            }
            let terminal = terminal.expect("reserved terminal reading");
            assert_eq!(terminal["data"]["error"]["reason"], "event_backlog_full");
            assert_eq!(terminal["data"]["usage_summary"], json!(summary));
        });
    }

    #[test]
    fn policy_credit_pressure_uses_the_timer_and_fails_closed() {
        with_policy_turn(
            Some("auto_approve"),
            |mut session, mut controls, _provider, mut events, _| {
                runtime().block_on(async {
                    tokio::time::pause();
                    let start = Instant::now();
                    session
                        .writer
                        .configure_event_window(
                            "s",
                            json!({"event_window":{"frames":1,"bytes":33554432}})
                                .as_object()
                                .unwrap(),
                        )
                        .unwrap();
                    for _ in 0..2 {
                        session.emit(
                            "answer_snapshot",
                            Some(1),
                            json!({"text":"synthetic"}),
                            SessionCapacity::Event,
                        );
                    }
                    assert!(session.writer.select_credit_for_test(0));
                    assert!(!session.writer.select_credit_for_test(1));
                    let (_frames, mut frames) = mpsc::channel(1);
                    let (_close, mut close) = watch::channel(None);
                    let (arm, deadlines) = watch::channel(None);
                    let (elapsed, mut alarms) = mpsc::channel(1);
                    let timer = tokio::spawn(run_timer(deadlines, elapsed));
                    let stop = session.stop;
                    let failure = tokio::time::timeout(
                        Duration::from_secs(31),
                        session.drive(
                            &mut frames,
                            &mut close,
                            &mut events,
                            &arm,
                            &mut alarms,
                            stop,
                        ),
                    )
                    .await
                    .unwrap()
                    .unwrap_err();
                    assert_eq!(failure.code, "cancelled");
                    assert_eq!(failure.to_json()["reason"], "event_backlog_full");
                    assert!(
                        (Duration::from_secs(30)..Duration::from_secs(31))
                            .contains(&(Instant::now() - start))
                    );
                    assert!(controls.try_recv().is_err());
                    timer.abort();
                });
            },
        );
    }

    #[test]
    fn policy_context_reading_without_credit_starts_no_deadline() {
        with_policy_turn(Some("auto_approve"), |mut session, _, _, _, _| {
            let window = json!({"event_window":{"frames":1,"bytes":33554432}});
            session.writer.configure_event_window("s", window.as_object().unwrap()).unwrap();
            session.emit("answer_snapshot", Some(1), json!({"text":"synthetic"}), SessionCapacity::Event);
            assert!(session.writer.select_credit_for_test(0));
            let data = json!({"used_tokens":1, "window_tokens":100});
            session.provider_event(ProviderEvent::SessionEvent("context", data), None).unwrap();
            assert!(!session.writer.select_credit_for_test(1));
            assert!(session.writer.credit_deadline().is_none());
        });
    }

    #[test]
    fn policy_withdrawal_and_cancel_preserve_a_credit_blocked_terminal_backlog() {
        for cancel in [false, true] {
            with_policy_turn(
                Some("auto_approve"),
                |mut session, mut controls, provider, mut events, stop| {
                    runtime().block_on(async {
                    tokio::time::pause();
                    let started = Instant::now();
                    let (_close_tx, close) = watch::channel(None);
                    session.writer.configure_event_window("s", json!({"event_window":{"frames":1,"bytes":33554432}}).as_object().unwrap()).unwrap();
                    session.emit("answer_snapshot", Some(1), json!({"text":"retained"}), SessionCapacity::Event);
                    assert!(session.writer.select_credit_for_test(0));
                    provider.send(ProviderEvent::Approval(request("native"))).await.unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    assert!(!session.writer.select_credit_for_test(1));
                    let issued = session.approvals[0].visible.as_ref().unwrap().0.clone();
                    session.command("reply".into(), json!({"type":"approval_reply","request_id":issued,"decision":"allow"}).as_object().unwrap().clone(), session.writer.command_slots_for_test()).unwrap();
                    if cancel {
                        stop.request(StopReason::Cancel);
                        session.closing = true;
                        session.deny("draining", |_| true);
                        session.pump(&mut events, &close, false).unwrap();
                        let Control::Approval(dispatch) = controls.try_recv().unwrap() else { panic!("missing refusal") };
                        provider.dispatch(dispatch, |reply| { assert_eq!(reply.decision, "deny"); Ok(()) }).await.unwrap();
                        let _ = session.pump(&mut events, &close, false);
                    } else {
                        provider.withdraw_requests(1, |_| true).await.unwrap();
                        session.pump(&mut events, &close, false).unwrap();
                    }
                    assert!(session.approvals.is_empty());
                    assert!(controls.try_recv().is_err());
                    session.end_turn("interrupted", None, None);
                    session.writer.finish_session(json!({"session_ref":"s","provider":"codex","status":if cancel {"cancelled"} else {"closed"},"error":if cancel {json!({"code":"cancelled"})} else {Value::Null}}));
                    let receipt = session.writer.next_credit_frame_for_test(1).unwrap();
                    assert_eq!(receipt["kind"], "command_result");
                    assert_eq!(receipt["data"]["outcome"], "rejected");
                    let barrier = session.writer.next_credit_frame_for_test(2).unwrap();
                    assert_eq!(barrier["type"], "commands_done");
                    assert_eq!(barrier["ordinary_count"], 1);
                    let mut sequence = 2;
                    let mut kinds = Vec::new();
                    while let Some(frame) = session.writer.next_credit_frame_for_test(sequence) {
                        sequence += 1;
                        kinds.push(frame["kind"].as_str().unwrap().to_owned());
                    }
                    assert_eq!(kinds, ["approval_request", "approval_resolved", "turn_finished"]);
                    assert!(session.writer.take_finished_for_test().is_some());
                    assert_eq!(Instant::now(), started);
                });
                },
            );
        }
    }

    #[test]
    fn an_answer_being_written_outlives_the_end_of_its_execution() {
        with_turn(|mut session, mut controls, provider, mut events, _| {
            runtime().block_on(async {
                let (_, close) = watch::channel(None);
                let mut native = request("native");
                native.key.owner = Some(approval::Owner {
                    agent_id: "a1".into(),
                    execution: Some(1),
                    detached: true,
                });
                provider.send(ProviderEvent::Approval(native)).await.unwrap();
                session.pump(&mut events, &close, false).unwrap();
                let card = session.writer.take_session_event().unwrap();
                session
                    .approval_reply(
                        Command { id: "reply".into(), result: session.writer.reserve_command_slot() },
                        json!({"request_id":card["data"]["request_id"],"decision":"allow"})
                            .as_object()
                            .unwrap(),
                    )
                    .unwrap();
                session.pump(&mut events, &close, false).unwrap();
                let Control::Approval(dispatch) = controls.try_recv().unwrap() else {
                    panic!("expected reply")
                };
                let written = std::cell::Cell::new(false);
                let mut writing = Box::pin(provider.dispatch_when_written(dispatch, |_, step| {
                    match step {
                        ApprovalWrite::Complete { .. } if !written.get() => Poll::Pending,
                        _ => Poll::Ready(Ok(())),
                    }
                }));
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(writing.as_mut().poll(&mut cx).is_pending());
                // An interrupt, then the end of the execution.
                session.deny("turn_ended", |_| true);
                session.retire_cards(&json!({"agent_id":"a1","execution":1}));
                assert!(session.writer.take_session_event().is_none());
                written.set(true);
                writing.await.unwrap();
                session.pump(&mut events, &close, false).unwrap();
                let receipt = session.writer.take_session_event().unwrap();
                assert_eq!(receipt["data"]["outcome"], "accepted");
                let resolution = session.writer.take_session_event().unwrap();
                assert_eq!(resolution["data"]["reason"], "answered");
                assert_eq!(resolution["data"]["decision"], "allow");
            });
        });
    }

    #[test]
    fn title_saturation_rejects_before_native_dispatch() {
        with_turn(|mut session, mut controls, _, _, _| {
            session.turn = None;
            session.title_control = TitleControl::Independent;
            session
                .writer
                .configure_event_window(
                    "s",
                    json!({"event_window":{"frames":1,"bytes":33554432}})
                        .as_object()
                        .unwrap(),
                )
                .unwrap();
            let permits: Vec<_> = (0..256)
                .map(|_| session.writer.title_slot().unwrap())
                .collect();
            session
                .command(
                    "rename".into(),
                    json!({"type":"set_title","title":"Synthetic"})
                        .as_object()
                        .unwrap()
                        .clone(),
                    session.writer.command_slots_for_test(),
                )
                .unwrap();
            assert!(controls.try_recv().is_err());
            let receipt = session.writer.take_session_event().unwrap();
            assert_eq!(receipt["data"]["outcome"], "rejected");
            assert_eq!(receipt["data"]["error"]["code"], "cancelled");
            assert_eq!(receipt["data"]["error"]["reason"], "event_backlog_full");
            drop(permits);
        });
    }

    #[test]
    fn policy_reply_rechecks_the_frozen_choice_and_settles_one_receipt() {
        for policy in ["auto_approve", "auto_deny"] {
            for forged in [false, true] {
                with_policy_turn(
                    Some(policy),
                    |mut session, mut controls, provider, mut events, _| {
                        runtime().block_on(async {
                        let (_, close) = watch::channel(None);
                        let mut native = request("native");
                        approval::qualify_test(&mut native);
                        provider.send(ProviderEvent::Approval(native)).await.unwrap();
                        session.pump(&mut events, &close, false).unwrap();
                        let card = session.writer.take_session_event().unwrap();
                        let choice = if (policy == "auto_approve") != forged { "allow" } else { "deny" };
                        session.approval_reply(Command { id:"reply".into(), result:session.writer.reserve_command_slot() },
                            json!({"request_id":card["data"]["request_id"],"decision":choice}).as_object().unwrap()).unwrap();
                        session.pump(&mut events, &close, false).unwrap();
                        if forged {
                            let receipt = session.writer.take_session_event().unwrap();
                            assert_eq!(receipt["data"]["outcome"], "rejected");
                            assert!(controls.try_recv().is_err());
                        } else {
                            let Control::Approval(dispatch) = controls.try_recv().unwrap() else { panic!("expected reply") };
                            provider.dispatch(dispatch, |reply| { assert_eq!(reply.decision, choice); Ok(()) }).await.unwrap();
                            session.pump(&mut events, &close, false).unwrap();
                            let receipt = session.writer.take_session_event().unwrap();
                            assert_eq!(receipt["data"]["outcome"], "accepted");
                            let resolution = session.writer.take_session_event().unwrap();
                            assert_eq!(resolution["kind"], "approval_resolved");
                            assert!(session.approvals.is_empty());
                            assert!(session.writer.take_session_event().is_none());
                        }
                    });
                    },
                );
            }
        }
    }

    #[test]
    fn positive_waiting_for_writer_is_invalidated_before_submission() {
        for change in [
            "replacement",
            "action",
            "mode",
            "attestation",
            "expiry",
            "cancel",
            "terminal",
        ] {
            with_policy_turn(
                Some("auto_approve"),
                |mut session, mut controls, provider, mut events, stop| {
                    runtime().block_on(async {
                        let (_, close) = watch::channel(None);
                        let mut native = request("native");
                        approval::qualify_test(&mut native);
                        provider
                            .send(ProviderEvent::Approval(native))
                            .await
                            .unwrap();
                        session.pump(&mut events, &close, false).unwrap();
                        let card = session.writer.take_session_event().unwrap();
                        session
                            .approval_reply(
                                Command {
                                    id: "reply".into(),
                                    result: session.writer.reserve_command_slot(),
                                },
                                json!({"request_id":card["data"]["request_id"],"decision":"allow"})
                                    .as_object()
                                    .unwrap(),
                            )
                            .unwrap();
                        session.pump(&mut events, &close, false).unwrap();
                        let Control::Approval(mut dispatch) = controls.try_recv().unwrap() else {
                            panic!("expected reply")
                        };
                        if change == "expiry" {
                            dispatch.deadline = Some(Instant::now() + Duration::from_secs(60));
                        }
                        let ready = std::cell::Cell::new(false);
                        let grants = std::cell::Cell::new(0);
                        let mut waiting =
                            Box::pin(provider.dispatch_when_written(dispatch, |_, step| {
                                if let ApprovalWrite::Reply(reply) = step {
                                    if !ready.get() {
                                        return Poll::Pending;
                                    }
                                    grants
                                        .set(grants.get() + usize::from(reply.decision == "allow"));
                                }
                                Poll::Ready(Ok(()))
                            }));
                        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                        assert!(waiting.as_mut().poll(&mut cx).is_pending());
                        match change {
                            "replacement" | "action" => {
                                let mut replacement = request("native");
                                if change == "action" {
                                    replacement.preview["action"]["input"] =
                                        json!({"file_path":"different"});
                                }
                                approval::qualify_test(&mut replacement);
                                provider
                                    .send(ProviderEvent::Approval(replacement))
                                    .await
                                    .unwrap();
                            }
                            "mode" | "attestation" => provider.stop_grants(u64::MAX),
                            "expiry" => {
                                tokio::time::pause();
                                tokio::time::advance(Duration::from_secs(61)).await;
                            }
                            "cancel" => {
                                stop.request(StopReason::Cancel);
                            }
                            "terminal" => {
                                provider.send(ProviderEvent::Interrupted(1)).await.unwrap()
                            }
                            _ => unreachable!(),
                        }
                        ready.set(true);
                        tokio::time::timeout(Duration::from_secs(2), waiting)
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(grants.get(), 0, "{change}");
                    });
                },
            );
        }
    }

    /// Publish one request of user turn 1, of the main agent or of a child's
    /// run, and queue its grant.
    async fn queued_grant(
        session: &mut Session<'_>,
        controls: &mut mpsc::Receiver<Control>,
        provider: &ProviderEvents,
        events: &mut mpsc::Receiver<ProviderEvent>,
        detached: Option<bool>,
        grant: &str,
    ) -> approval::Dispatch {
        let (_, close) = watch::channel(None);
        let mut native = request("native");
        let policy = provider.gate.lock().unwrap().policy.is_some();
        let children = if policy {
            authority::ChildRequests::Named
        } else {
            authority::ChildRequests::Detached
        };
        provider.gate.lock().unwrap().provider = Some(Provider::Claude);
        native.key.ticket = Some(provider.ledger(|ledger| {
            let now = Instant::now();
            *ledger = authority::Ledger::new(Provider::Claude, children, policy);
            ledger.verified();
            ledger.turn_opened(1);
            ledger.call("call", None, None);
            let origin = authority::Origin::Call(Some("call"));
            ledger.started("child", "one", origin, now);
            let asker = detached.map(|_| authority::Asker {
                agent: "child",
                execution: None,
            });
            let ticket = ledger.asked("native", asker, false, now).expect("accepted");
            ledger.sweep(now, false);
            ticket
        }));
        native.key.owner = detached.map(|detached| approval::Owner {
            agent_id: "child".into(),
            execution: None,
            detached,
        });
        approval::qualify_test(&mut native);
        provider
            .send(ProviderEvent::Approval(native))
            .await
            .unwrap();
        session.pump(events, &close, false).unwrap();
        let card = session.writer.take_session_event().unwrap();
        session
            .approval_reply(
                Command {
                    id: "reply".into(),
                    result: session.writer.reserve_command_slot(),
                },
                json!({"request_id":card["data"]["request_id"],"decision":grant})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        session.pump(events, &close, false).unwrap();
        let Ok(Control::Approval(dispatch)) = controls.try_recv() else {
            panic!("expected a queued reply");
        };
        dispatch
    }

    #[test]
    fn a_reply_is_written_only_while_its_owner_may_be_granted_something() {
        // (policy, the request's owner, change before the write, grant written)
        let mut rows = vec![
            (None, Some(true), "nothing", true),
            (None, Some(true), "user turn ends", true),
            (None, Some(true), "execution ends", false),
            (None, Some(true), "execution replaced", false),
            (None, Some(true), "stop", false),
        ];
        // The automatic policies decide the same for the main agent's request
        // and, with the new negotiation, for a child's while its run is open.
        for policy in ["auto_approve", "auto_deny"] {
            for owner in [None, Some(false)] {
                for (change, open) in [
                    ("nothing", true),
                    ("execution ends", owner.is_none()),
                    ("user turn ends", false),
                ] {
                    // A refusal is written whatever happens to the turn.
                    rows.push((Some(policy), owner, change, open || policy == "auto_deny"));
                }
            }
        }
        for (policy, owner, change, granted) in rows {
            let grant = if policy == Some("auto_deny") {
                "deny"
            } else {
                "allow"
            };
            with_policy_turn(
                policy,
                |mut session, mut controls, provider, mut events, _| {
                    runtime().block_on(async {
                        let dispatch = queued_grant(
                            &mut session,
                            &mut controls,
                            &provider,
                            &mut events,
                            owner,
                            grant,
                        )
                        .await;
                        match change {
                            "user turn ends" => provider.stop_grants(1),
                            "execution ends" => {
                                provider.ledger(|ledger| ledger.ended("child", "one"));
                            }
                            "execution replaced" => {
                                let origin = authority::Origin::Call(None);
                                provider.ledger(|ledger| {
                                    ledger.started("child", "two", origin, Instant::now())
                                });
                            }
                            "stop" => {
                                provider.ledger(|ledger| ledger.stop());
                            }
                            _ => {}
                        }
                        let mut written = false;
                        provider
                            .dispatch(dispatch, |reply| {
                                written = reply.decision == grant;
                                Ok(())
                            })
                            .await
                            .unwrap();
                        assert_eq!(written, granted, "{policy:?} {owner:?} {change}");
                    });
                },
            );
        }
    }

    #[test]
    fn a_later_turn_never_closes_an_older_open_one() {
        let (provider, _events) = ProviderEvents::for_test();
        provider.stop_grants(2);
        assert!(provider.grants_stopped(2) && !provider.grants_stopped(1));
    }

    #[test]
    fn a_claude_cancel_of_a_child_ends_the_turn_grants_at_once() {
        for (claude, closed) in [(true, true), (false, false)] {
            let mut state = ProviderState {
                provider: Some(if claude {
                    Provider::Claude
                } else {
                    Provider::Codex
                }),
                ..ProviderState::default()
            };
            state.ledger.turn_opened(1);
            let mut native = request("native");
            native.key.owner = Some(approval::Owner {
                agent_id: "child".into(),
                execution: None,
                detached: true,
            });
            state.end_authority(&native.key);
            assert_eq!(state.turn_closed(1), closed, "claude: {claude}");
        }
    }

    #[test]
    fn policy_rejects_elevated_switch_before_native_control() {
        for policy in ["auto_approve", "auto_deny"] {
            for mode in ["auto_review", "full_access"] {
                with_policy_turn(Some(policy), |mut session, mut controls, _, _, _| {
                    session.turn = None;
                    session
                        .command(
                            "switch".into(),
                            json!({"type":"set_mode", "approval_mode":mode,
                        "acknowledge_unrestricted":true})
                            .as_object()
                            .unwrap()
                            .clone(),
                            session.writer.reserve_command_slot(),
                        )
                        .unwrap();
                    let result = session.writer.take_session_event().unwrap();
                    assert_eq!(result["data"]["outcome"], "rejected");
                    assert_eq!(
                        result["data"]["error"]["message"],
                        crate::rules::run_rules::POLICY_ELEVATED
                    );
                    assert!(controls.try_recv().is_err());
                    assert!(!session.closing);
                });
            }
        }
    }

    /// The card of a Claude tool or a Codex command, offering `decisions`.
    fn card(kind: &str, decisions: &Value, proven: bool, sub_agent: bool) -> approval::Request {
        let mut native = request("native");
        native.key.owner = sub_agent.then(|| approval::Owner {
            agent_id: "child".into(),
            execution: None,
            detached: false,
        });
        if kind == "command" {
            native.preview["kind"] = json!(kind);
            native.preview["action"] = json!({"command":"echo test","cwd":std::env::temp_dir()});
        }
        native.preview["decisions"] = decisions.clone();
        if proven {
            approval::qualify_test(&mut native);
        }
        native
    }

    /// The published card of `native` in a chat or a configured run, or None
    /// where none is shown, and whether the session takes `choice` as its reply.
    fn published(
        run: bool,
        policy: Option<&str>,
        asks: bool,
        native: approval::Request,
        choice: Option<usize>,
    ) -> Option<(Value, bool)> {
        let mut shown = None;
        let observe = |mut session: Session<'_>,
                       _: mpsc::Receiver<Control>,
                       provider: ProviderEvents,
                       mut events: mpsc::Receiver<ProviderEvent>,
                       _: crate::system::process::StopHandle| {
            runtime().block_on(async {
                let (_, close) = watch::channel(None);
                provider.send(ProviderEvent::Approval(native)).await.unwrap();
                session.pump(&mut events, &close, false).unwrap();
                let next = |session: &mut Session<'_>| {
                    session
                        .writer
                        .take_session_event()
                        .or_else(|| session.writer.take_event_for_one_turn_test())
                };
                let Some(card) = next(&mut session) else {
                    return;
                };
                let data = card["data"].clone();
                let mut taken = false;
                if let Some(choice) = choice.and_then(|index| data["decisions"].get(index)) {
                    let reply = json!({"request_id":data["request_id"], "decision":choice});
                    let command = Command {
                        id: "reply".into(),
                        result: session.writer.reserve_command_slot(),
                    };
                    session
                        .approval_reply(command, reply.as_object().unwrap())
                        .unwrap();
                    taken = session.approvals[0].answer.is_some();
                    let refused = next(&mut session);
                    assert_eq!(taken, refused.is_none(), "{refused:?}");
                }
                shown = Some((data, taken));
            });
        };
        let mut state = one_turn::State::for_test(Provider::Codex);
        let mode = if run {
            Mode::OneTurn(&mut state)
        } else {
            Mode::Chat
        };
        with_mode_turn(mode, policy, asks, None, observe);
        shown
    }

    #[test]
    fn an_approval_event_names_the_decision_the_session_takes() {
        let claude = json!(["allow", "deny", "cancel"]);
        let codex = json!(["accept", "decline", "cancel"]);
        // Kind, offered, proven, then the decision under auto_approve and auto_deny.
        for (kind, offered, proven, approve, deny) in [
            ("tool", &claude, true, Some("allow"), Some("deny")),
            ("tool", &claude, false, Some("deny"), Some("deny")),
            ("tool", &json!(["allow", "cancel"]), true, Some("allow"), Some("cancel")),
            ("command", &codex, true, Some("accept"), Some("decline")),
            ("command", &codex, false, Some("decline"), Some("decline")),
            ("command", &json!(["decline"]), true, Some("decline"), Some("decline")),
            ("tool", &json!(["deny", "cancel"]), true, Some("deny"), Some("deny")),
            ("tool", &json!(["allow"]), true, None, None),
        ] {
            for (run, sub_agent) in [(false, false), (false, true), (true, false), (true, true)] {
                let native = || card(kind, offered, proven, sub_agent);
                for (policy, expected) in [("auto_approve", approve), ("auto_deny", deny)] {
                    let name = format!("{kind} {offered} {proven} {run} {sub_agent} {policy}");
                    let Some((data, _)) = published(run, Some(policy), true, native(), None) else {
                        assert_eq!(expected, None, "{name}");
                        continue;
                    };
                    assert_eq!(data["policy_decision"], json!(expected), "{name}");
                    for index in 0..data["decisions"].as_array().unwrap().len() {
                        let (_, taken) =
                            published(run, Some(policy), true, native(), Some(index)).unwrap();
                        let choice = data["decisions"][index].as_str();
                        assert_eq!(taken, choice == expected, "{name} {choice:?}");
                    }
                    let unasked = published(run, Some(policy), false, native(), None).unwrap().0;
                    assert_eq!(unasked.get("policy_decision"), None, "{name}");
                }
                if let Some((data, _)) = published(run, None, true, native(), None) {
                    assert_eq!(data.get("policy_decision"), Some(&Value::Null), "{kind}");
                }
            }
        }
    }

    /// The published choice follows the card, not a second look at the evidence.
    #[test]
    fn a_published_decision_reads_only_the_card() {
        for (offered, expected) in [
            (json!(["allow", "deny", "cancel"]), Some("allow")),
            (json!(["accept", "cancel"]), Some("accept")),
            (json!(["cancel", "decline"]), Some("decline")),
            (json!([]), None),
        ] {
            let card = json!({"decisions": offered});
            assert_eq!(approval::published_decision(&card), expected, "{card}");
        }
    }

    #[test]
    fn policy_accept_only_refuses_without_card_or_timer() {
        for policy in ["auto_approve", "auto_deny"] {
            with_policy_turn(
                Some(policy),
                |mut session, mut controls, provider, mut events, _| {
                    runtime().block_on(async {
                        let (_, close) = watch::channel(None);
                        let mut native = request("native");
                        native.preview["decisions"] = json!(["allow"]);
                        provider
                            .send(ProviderEvent::Approval(native))
                            .await
                            .unwrap();
                        session.pump(&mut events, &close, false).unwrap();
                        assert!(session.writer.take_session_event().is_none());
                        let Control::Approval(dispatch) = controls.try_recv().unwrap() else {
                            panic!("expected denial")
                        };
                        assert!(dispatch.deadline.is_none());
                        provider
                            .dispatch(dispatch, |reply| {
                                assert_eq!(reply.decision, "deny");
                                Ok(())
                            })
                            .await
                            .unwrap();
                        session.pump(&mut events, &close, false).unwrap();
                        assert!(session.approvals.is_empty());
                        assert!(session.writer.take_session_event().is_none());
                    });
                },
            );
        }
    }

    #[test]
    fn queued_replies_recheck_the_original_decision_and_scope() {
        for forged in ["unoffered", "extra_fields", "permission_scope"] {
            with_turn(|mut session, mut controls, provider, mut events, _| {
                runtime().block_on(async {
                    let (_, close) = watch::channel(None);
                    let mut native = request("native");
                    if forged == "permission_scope" {
                        native.preview = json!({"kind":"permissions","preview_complete":true,
                            "decisions":["grant","deny"],
                            "action":{"permissions":{"fileSystem":{"read":["notes"]}}}});
                    }
                    provider
                        .send(ProviderEvent::Approval(native))
                        .await
                        .unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let card = session.writer.take_session_event().unwrap();
                    let decision = if forged == "permission_scope" {
                        "grant"
                    } else {
                        "allow"
                    };
                    session
                        .approval_reply(
                            Command {
                                id: "reply".into(),
                                result: session.writer.reserve_command_slot(),
                            },
                            json!({"request_id":card["data"]["request_id"],"decision":decision})
                                .as_object()
                                .unwrap(),
                        )
                        .unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let Ok(Control::Approval(mut dispatch)) = controls.try_recv() else {
                        panic!("expected a queued reply");
                    };
                    match forged {
                        "unoffered" => dispatch.reply.decision = "allow_for_session".into(),
                        "extra_fields" => {
                            dispatch.reply.fields.insert("extra".into(), json!(true));
                        }
                        _ => {
                            dispatch
                                .reply
                                .fields
                                .insert("permissions".into(), json!({"network":{}}));
                        }
                    }
                    let mut written = None;
                    provider
                        .dispatch(dispatch, |reply| {
                            written = Some((reply.decision.clone(), reply.fields.clone()));
                            Ok(())
                        })
                        .await
                        .unwrap();
                    assert_eq!(written, Some(("deny".into(), Map::new())));
                    session.pump(&mut events, &close, false).unwrap();
                    assert_eq!(
                        session.writer.take_session_event().unwrap()["data"]["outcome"],
                        "rejected"
                    );
                    let resolved = session.writer.take_session_event().unwrap();
                    assert_eq!(resolved["kind"], "approval_resolved");
                    assert_eq!(resolved["data"]["reason"], "turn_ended");
                    assert!(session.approvals.is_empty());
                    assert!(session.writer.take_session_event().is_none());
                });
            });
        }
    }

    fn check_native_denial_accept_only_and_cancel_only() {
        for offered in ["allow", "cancel"] {
            with_turn(|mut session, mut controls, provider, mut events, _| {
                runtime().block_on(async {
                    let (_, close) = watch::channel(None);
                    let mut native = request("native");
                    native.preview["decisions"] = json!([offered]);
                    provider
                        .send(ProviderEvent::Approval(native))
                        .await
                        .unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let card = session.writer.take_session_event().unwrap();
                    assert_eq!(card["data"]["decisions"], json!([offered]));
                    assert!(session.approvals[0].deadline.is_none());
                    session.deny("turn_ended", |_| true);
                    session.pump(&mut events, &close, false).unwrap();
                    let Ok(Control::Approval(dispatch)) = controls.try_recv() else {
                        panic!("expected native denial");
                    };
                    provider
                        .dispatch(dispatch, |reply| {
                            assert_eq!(reply.decision, "deny");
                            Ok(())
                        })
                        .await
                        .unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let resolved = session.writer.take_session_event().unwrap();
                    assert_eq!(resolved["kind"], "approval_resolved");
                    assert_eq!(resolved["data"]["request_id"], card["data"]["request_id"]);
                    assert_eq!(resolved["data"]["decision"], "deny");
                    assert!(session.writer.take_session_event().is_none());
                    assert!(session.approvals.is_empty());
                });
            });
        }
    }

    #[test]
    fn native_denial_without_a_chat_timer_has_a_bounded_write_and_completion() {
        check_native_denial_accept_only_and_cancel_only();
        for pending_stage in ["write", "completion", "cancellation"] {
            with_turn(|mut session, mut controls, provider, mut events, _| {
                runtime().block_on(async {
                    tokio::time::pause();
                    let (_, close) = watch::channel(None);
                    provider
                        .send(ProviderEvent::Approval(request("native")))
                        .await
                        .unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let _card = session.writer.take_session_event().unwrap();
                    session.deny("turn_ended", |_| true);
                    session.pump(&mut events, &close, false).unwrap();
                    let Ok(Control::Approval(dispatch)) = controls.try_recv() else {
                        panic!("expected native denial");
                    };
                    assert!(dispatch.deadline.is_none());
                    let start = Instant::now();
                    let write = provider.dispatch_when_written(dispatch, |_, step| match step {
                        ApprovalWrite::Reply(reply) => {
                            assert_eq!(reply.decision, "deny");
                            if pending_stage != "write" {
                                Poll::Ready(Ok(()))
                            } else {
                                Poll::Pending
                            }
                        }
                        ApprovalWrite::Complete { cancel: false } => Poll::Pending,
                        ApprovalWrite::Complete { cancel: true } => {
                            if pending_stage == "cancellation" {
                                Poll::Pending
                            } else {
                                Poll::Ready(Err(Failure::timeout()))
                            }
                        }
                        ApprovalWrite::Abandon => Poll::Ready(Ok(())),
                    });
                    let result = tokio::time::timeout(
                        CONTROL_TIMEOUT + CLOSE_GRACE + Duration::from_secs(1),
                        write,
                    )
                    .await
                    .expect("native refusal must settle without an approval timer");
                    assert!(result.is_err());
                    assert!(provider.grants_stopped(1));
                    assert!(
                        Instant::now() - start
                            < CONTROL_TIMEOUT + CLOSE_GRACE + Duration::from_secs(1)
                    );
                    session.pump(&mut events, &close, false).unwrap();
                    assert_eq!(
                        session.writer.take_session_event().unwrap()["kind"],
                        "approval_resolved"
                    );
                    assert!(session.approvals.is_empty());
                });
            });
        }
    }

    pub(super) fn request(name: &str) -> approval::Request {
        approval::Request {
            evidence: None,
            key: approval::Key {
                instance: 0,
                generation: 1,
                turn: 1,
                request: name.into(),
                item: None,
                owner: None,
                ticket: None,
            },
            credit: None,
            preview: json!({"kind":"tool","preview_complete":true,
                "decisions":["allow","deny","cancel"],"action":{"tool":"Write","input":{},"paths":[]}}),
        }
    }

    pub(super) fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn fill_event_lane(session: &mut Session<'_>) {
        for _ in 0..protocol::WRITER_QUEUE {
            assert!(session.emit(
                "answer_snapshot",
                Some(1),
                json!({"text":"full"}),
                SessionCapacity::Event
            ));
        }
    }

    #[test]
    fn emitted_review_id_cannot_answer_a_pending_approval() {
        with_turn(|mut session, mut controls, provider, mut events, _| {
            runtime().block_on(async {
                let (_, close) = watch::channel(None);
                provider.send(ProviderEvent::Approval(request("native"))).await.unwrap();
                session.pump(&mut events, &close, false).unwrap();
                let approval = session.writer.take_session_event().unwrap();
                let request_id = &approval["data"]["request_id"];
                let review_id = json!(format!("review:{}", request_id.as_str().unwrap()));
                for (kind, data) in [
                    ("approval_review_started", json!({"review_id":request_id})),
                    ("approval_review_completed", json!({"review_id":request_id,"status":"approved"})),
                ] {
                    provider.send(ProviderEvent::Event(1, kind.into(), data)).await.unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let review = session.writer.take_session_event().unwrap();
                    assert_eq!(review["kind"], kind);
                    assert_eq!(review["data"]["review_id"], review_id);
                    session.command(
                        kind.into(),
                        json!({"type":"approval_reply","request_id":review["data"]["review_id"],"decision":"allow"})
                            .as_object().unwrap().clone(),
                        session.writer.reserve_command_slot(),
                    ).unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let refusal = session.writer.take_session_event().unwrap();
                    assert_eq!(refusal["data"]["outcome"], "rejected");
                    assert_eq!(refusal["data"]["error"]["reason"], "request_not_pending");
                    assert!(matches!(controls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
                }
                session.command(
                    "grant".into(),
                    json!({"type":"approval_reply","request_id":request_id,"decision":"allow"})
                        .as_object().unwrap().clone(),
                    session.writer.reserve_command_slot(),
                ).unwrap();
                session.pump(&mut events, &close, false).unwrap();
                let Ok(Control::Approval(dispatch)) = controls.try_recv() else {
                    panic!("approval did not reach the adapter");
                };
                provider.dispatch(dispatch, |reply| {
                    assert_eq!(reply.key.request, "native");
                    assert_eq!(reply.decision, "allow");
                    Ok(())
                }).await.unwrap();
                session.pump(&mut events, &close, false).unwrap();
                let result = session.writer.take_session_event().unwrap();
                assert_eq!(result["data"]["outcome"], "accepted");
            });
        });
    }

    fn check_timed_out_refusal(queued_grant: bool, pending_completion: bool, writable: bool) {
        with_turn(|mut session, mut controls, provider, mut events, _| {
            runtime().block_on(async {
                tokio::time::pause();
                let (_, close) = watch::channel(None);
                provider
                    .send(ProviderEvent::Approval(request("native")))
                    .await
                    .unwrap();
                session.pump(&mut events, &close, false).unwrap();
                let issued = session.writer.take_session_event().unwrap();
                let cutoff = Duration::from_secs(1);
                session.approvals[0].deadline = Some(Instant::now() + cutoff);
                if queued_grant {
                    let reply =
                        json!({"request_id":issued["data"]["request_id"], "decision":"allow"});
                    session
                        .approval_reply(
                            Command {
                                id: "grant".into(),
                                result: session.writer.reserve_command_slot(),
                            },
                            reply.as_object().unwrap(),
                        )
                        .unwrap();
                } else {
                    tokio::time::advance(cutoff).await;
                }
                session.pump(&mut events, &close, false).unwrap();
                let Ok(Control::Approval(dispatch)) = controls.try_recv() else {
                    panic!("approval did not reach the adapter");
                };
                if queued_grant {
                    assert_eq!(dispatch.reply.decision, "allow");
                    tokio::time::advance(cutoff).await;
                } else {
                    assert_eq!(dispatch.reason, "timed_out");
                }
                let start = Instant::now();
                let mut pending = true;
                let attempt = provider.dispatch_when_written(dispatch, |cx, step| {
                    let wait = match step {
                        ApprovalWrite::Reply(reply) => {
                            assert_eq!(reply.decision, "deny");
                            !pending_completion
                        }
                        ApprovalWrite::Complete { cancel: false } => pending_completion,
                        ApprovalWrite::Complete { cancel: true } => {
                            return Poll::Ready(Err(Failure::timeout()));
                        }
                        ApprovalWrite::Abandon => false,
                    };
                    if wait && (!writable || std::mem::take(&mut pending)) {
                        if writable {
                            cx.waker().wake_by_ref();
                        }
                        return Poll::Pending;
                    }
                    Poll::Ready(Ok(()))
                });
                let result = tokio::time::timeout(APPROVAL_REFUSAL_WRITE_TIMEOUT * 2, attempt)
                    .await
                    .expect("a pending refusal must settle within its write budget");
                assert_eq!(result.is_ok(), writable, "{result:?}");
                if !writable {
                    assert!(start.elapsed() >= APPROVAL_REFUSAL_WRITE_TIMEOUT);
                }
                session.pump(&mut events, &close, false).unwrap();
                if queued_grant {
                    let receipt = session.writer.take_session_event().unwrap();
                    assert_eq!(receipt["kind"], "command_result");
                    assert_eq!(receipt["data"]["outcome"], "rejected");
                    assert_eq!(receipt["data"]["error"]["reason"], "request_not_pending");
                }
                let resolution = session.writer.take_session_event().unwrap();
                assert_eq!(resolution["kind"], "approval_resolved");
                assert_eq!(
                    resolution["data"],
                    json!({"request_id":issued["data"]["request_id"], "reason":"timed_out",
                           "decision":writable.then_some("deny")})
                );
            });
        });
    }

    #[test]
    fn timeout_refusal_bounds_a_pending_native_write() {
        for writable in [true, false] {
            check_timed_out_refusal(false, false, writable);
        }
    }

    #[test]
    fn timeout_refusal_bounds_pending_native_completion() {
        for writable in [true, false] {
            check_timed_out_refusal(false, true, writable);
        }
    }

    #[test]
    fn queued_grant_past_cutoff_can_only_write_a_refusal() {
        check_timed_out_refusal(true, false, true);
    }

    #[test]
    fn approval_dispatch_checks_expiry_and_stop_with_full_event_lane() {
        for trigger in [
            "deadline",
            "eof",
            "cancel",
            "turn_end",
            "broken_pipe",
            "write_completion",
        ] {
            with_turn(|mut session, mut controls, provider, mut events, stop| {
                runtime().block_on(async {
                    let (_, close) = watch::channel(None);
                    provider
                        .send(ProviderEvent::Approval(request("native")))
                        .await
                        .unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let issued = session.writer.take_session_event().unwrap();
                    fill_event_lane(&mut session);
                    session
                        .approval_reply(
                            Command {
                                id: "grant".into(),
                                result: session.writer.reserve_command_slot(),
                            },
                            json!({
                                "request_id":issued["data"]["request_id"], "decision":"allow"
                            })
                            .as_object()
                            .unwrap(),
                        )
                        .unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let Some(Control::Approval(mut dispatch)) = controls.recv().await else {
                        panic!("grant did not reach the adapter queue");
                    };
                    assert_eq!(dispatch.reply.decision, "allow");
                    match trigger {
                        "deadline" => dispatch.deadline = Some(Instant::now()),
                        "eof" => stop.request(StopReason::Eof),
                        "cancel" => stop.request(StopReason::Cancel),
                        "broken_pipe" | "write_completion" => {}
                        _ => provider
                            .send(ProviderEvent::Finished(1, "completed"))
                            .await
                            .unwrap(),
                    }
                    if matches!(trigger, "broken_pipe" | "write_completion") {
                        use tokio::io::AsyncWrite;
                        let (mut output, input) = tokio::io::duplex(16);
                        drop(input);
                        let error = provider
                            .dispatch_when_written(dispatch, |cx, step| {
                                if let ApprovalWrite::Reply(reply) = step {
                                    assert_eq!(reply.decision, "allow");
                                    if trigger == "write_completion" {
                                        return Poll::Ready(Ok(()));
                                    }
                                }
                                Pin::new(&mut output)
                                    .poll_write(cx, b"reply")
                                    .map(|result| {
                                        result.map(|_| ()).map_err(|error| {
                                            assert_eq!(
                                                error.kind(),
                                                std::io::ErrorKind::BrokenPipe
                                            );
                                            provider_exit()
                                        })
                                    })
                            })
                            .await
                            .unwrap_err();
                        assert_eq!(error.code, "provider_error");
                    } else {
                        provider
                            .dispatch(dispatch, |reply| {
                                assert_eq!(reply.decision, "deny", "{trigger}");
                                Ok(())
                            })
                            .await
                            .unwrap();
                    }
                    session.closing = true;
                    session.pump(&mut events, &close, false).unwrap();
                    let output: Vec<_> =
                        std::iter::from_fn(|| session.writer.take_session_event()).collect();
                    assert!(
                        output.iter().any(|frame| frame["kind"] == "command_result"
                            && frame["data"]["outcome"] == "rejected"),
                        "{trigger}"
                    );
                    assert_eq!(
                        output
                            .iter()
                            .filter(|frame| frame["kind"] == "approval_resolved"
                                && frame["data"]["request_id"] == issued["data"]["request_id"])
                            .count(),
                        1,
                        "{trigger}"
                    );
                })
            });
        }
    }

    #[test]
    fn applied_cancel_refuses_a_grant_already_queued_for_the_same_turn() {
        with_turn(|mut session, mut controls, provider, mut events, _| {
            runtime().block_on(async {
                let (_, close) = watch::channel(None);
                let mut queued = Vec::new();
                for decision in ["cancel", "allow"] {
                    provider
                        .send(ProviderEvent::Approval(request(decision)))
                        .await
                        .unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let issued = session.writer.take_session_event().unwrap();
                    session
                        .approval_reply(
                            Command {
                                id: decision.into(),
                                result: session.writer.reserve_command_slot(),
                            },
                            json!({"request_id":issued["data"]["request_id"], "decision":decision})
                                .as_object()
                                .unwrap(),
                        )
                        .unwrap();
                    session.pump(&mut events, &close, false).unwrap();
                    let Ok(Control::Approval(dispatch)) = controls.try_recv() else {
                        panic!("missing approval dispatch");
                    };
                    assert_eq!(dispatch.reply.decision, decision);
                    queued.push(dispatch);
                }
                // Both replies reached the adapter queue. Apply both before
                // letting the driver see the cancel receipt or issue interrupt.
                let mut applied = Vec::new();
                for dispatch in queued {
                    provider
                        .dispatch(dispatch, |reply| {
                            applied.push(reply.decision.clone());
                            Ok(())
                        })
                        .await
                        .unwrap();
                }
                assert_eq!(applied, ["cancel", "deny"]);
                session.pump(&mut events, &close, false).unwrap();
                for (id, outcome) in [("cancel", "accepted"), ("allow", "rejected")] {
                    let result = session.writer.take_session_event().unwrap();
                    assert_eq!(result["data"]["command_id"], id);
                    assert_eq!(result["data"]["outcome"], outcome);
                }
            });
        });
    }

    #[test]
    fn permission_requests_in_drain_keep_only_the_refusal_kind() {
        with_turn(|mut session, mut controls, provider, mut events, _| {
            runtime().block_on(async {
                let (_, close) = watch::channel(None);
                for id in ["buffered", "late"] {
                    let mut request = request(id);
                    request.preview = json!({"kind":"permissions","decisions":["grant","deny"],
                    "preview_complete":true,"action":{"permissions":{"fileSystem":{
                        "read":["p".repeat(1024 * 1024 + 1)]
                    }}}});
                    provider
                        .send(ProviderEvent::Approval(request))
                        .await
                        .unwrap();
                    session.closing = true;
                    session.pump(&mut events, &close, false).unwrap();
                    let Some(Control::Approval(dispatch)) = controls.recv().await else {
                        panic!("expected an automatic refusal");
                    };
                    assert_eq!(dispatch.reply.decision, "deny");
                    assert!(dispatch.reply.fields.is_empty());
                    assert_eq!(
                        session.approvals.last().unwrap().request.preview,
                        json!({"kind":"permissions"})
                    );
                }
            });
        });
    }

    #[test]
    fn close_settles_a_published_title_ack_before_rejecting_unresolved_renames() {
        with_turn(|mut session, mut controls, provider, mut events, _| {
            runtime().block_on(async {
                session.turn = None;
                session.title_control = TitleControl::Independent;
                let (_frames, mut frames) = mpsc::channel(1);
                let (close_tx, mut close) = watch::channel(None);
                let (arm, _) = watch::channel(None);
                let (_alarm_tx, mut alarms) = mpsc::channel(1);
                let stop = session.stop;
                session
                    .command(
                        "rename".into(),
                        json!({"type":"set_title","title":"Confirmed"})
                            .as_object()
                            .unwrap()
                            .clone(),
                        session.writer.reserve_command_slot(),
                    )
                    .unwrap();
                session.pump(&mut events, &close, false).unwrap();
                assert!(matches!(controls.try_recv(), Ok(Control::SetTitle(_))));

                let title = json!({"title":"Confirmed","title_source":"set"});
                {
                    use std::future::Future;
                    let drive = session.drive(
                        &mut frames,
                        &mut close,
                        &mut events,
                        &arm,
                        &mut alarms,
                        stop,
                    );
                    tokio::pin!(drive);
                    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                    assert!(drive.as_mut().poll(&mut cx).is_pending());
                    // Both branches become ready before the driver is polled again.
                    provider
                        .send(ProviderEvent::TitleResult(Ok(title.clone())))
                        .await
                        .unwrap();
                    close_tx.send_replace(Some("close".into()));
                    drive.await.unwrap();
                }
                assert_eq!(events.len(), 1, "close should win the select");
                session
                    .drain(
                        Ok(()),
                        &mut frames,
                        &close,
                        &mut events,
                        stop,
                        Instant::now(),
                    )
                    .await
                    .unwrap();

                // The in-memory writer keeps stdout held until both controls settle.
                let close = session.writer.take_session_event().unwrap();
                assert_eq!(close["data"]["command_id"], "close");
                let receipt = session.writer.take_session_event().unwrap();
                assert_eq!(
                    receipt["data"],
                    json!({"command_id":"rename","outcome":"accepted","error":null})
                );
                let confirmed = session.writer.take_session_event().unwrap();
                assert_eq!(confirmed["kind"], "title");
                assert_eq!(confirmed["data"], title);
                assert!(session.writer.take_session_event().is_none());
            });
        });
    }

    #[test]
    fn drain_cutoff_preserves_a_dispatch_receipt_already_published() {
        with_turn(|mut session, mut controls, provider, mut events, _| {
            runtime().block_on(async {
                let (_frames, mut frames) = mpsc::channel(1);
                let (_, close) = watch::channel(None);
                provider
                    .send(ProviderEvent::Approval(request("refusal")))
                    .await
                    .unwrap();
                session.pump(&mut events, &close, false).unwrap();
                let issued = session.writer.take_session_event().unwrap();
                session
                    .approval_reply(
                        Command {
                            id: "deny".into(),
                            result: session.writer.reserve_command_slot(),
                        },
                        json!({"request_id":issued["data"]["request_id"], "decision":"deny"})
                            .as_object()
                            .unwrap(),
                    )
                    .unwrap();
                session.pump(&mut events, &close, false).unwrap();
                let Ok(Control::Approval(dispatch)) = controls.try_recv() else {
                    panic!("missing refusal dispatch");
                };
                let send = provider.events.clone();
                session.before_drain_wait = Some(Box::new(move || {
                    assert!(
                        send.try_send(ProviderEvent::ApprovalDispatched(
                            dispatch.reply.key.instance,
                            approval::Outcome::Applied("draining", "deny".into()),
                        ))
                        .is_ok()
                    );
                }));
                // Publish after the last pump with the drain timer already ready.
                session
                    .drain(
                        Ok(()),
                        &mut frames,
                        &close,
                        &mut events,
                        session.stop,
                        Instant::now() - Duration::from_secs(1),
                    )
                    .await
                    .unwrap();
                assert_eq!(events.len(), 1, "the deadline should win the select");
                drop(provider);
                session.finish_provider(&mut events).unwrap();
                let result = session.writer.take_session_event().unwrap();
                assert_eq!(result["data"]["outcome"], "rejected");
                assert_eq!(result["data"]["error"]["reason"], "request_not_pending");
                let resolution = session.writer.take_session_event().unwrap();
                assert_eq!(resolution["data"]["reason"], "draining");
                assert_eq!(resolution["data"]["decision"], "deny");
            });
        });
    }

    #[test]
    fn drain_cutoff_preserves_only_a_timely_close_confirmation() {
        for offset in [0, 1] {
            with_codex_run(|mut session, _controls, provider, mut events, _| {
                runtime().block_on(async {
                    let (_frames, mut frames) = mpsc::channel(1);
                    let (_close, close) = watch::channel(None);
                    let until = Instant::now() - Duration::from_secs(1);
                    session.mode.one_turn_mut().unwrap().set_close_verdict_deadline(until);
                    let send = provider.events.clone();
                    session.before_drain_wait = Some(Box::new(move || {
                        send.try_send(ProviderEvent::RunCloseConfirmed(until + Duration::from_millis(offset)))
                            .unwrap();
                    }));
                    session
                        .drain(Ok(()), &mut frames, &close, &mut events, session.stop, until)
                        .await
                        .unwrap();
                    assert_eq!(events.len(), 1, "the timer should win the select");
                    assert!(!session.mode.one_turn().unwrap().close_confirmed());
                    session.finish_provider(&mut events).unwrap();
                    assert_eq!(session.mode.one_turn().unwrap().close_confirmed(), offset == 0);
                });
            });
        }
    }

    #[test]
    fn cancel_interrupts_every_close_mode_before_and_after_stdin_cutoff() {
        for mode in [None, Some(false), Some(true)] {
            for (input_closed, already_cancelled) in [(false, false), (true, false), (false, true)] {
                with_codex_run(|mut session, _controls, provider, mut events, stop| {
                    runtime().block_on(async {
                        tokio::time::pause();
                        let (_frames, mut frames) = mpsc::channel(1);
                        let (_close, close) = watch::channel(None);
                        if !input_closed {
                            provider
                                .send(ProviderEvent::Approval(request("refusal")))
                                .await
                                .unwrap();
                            session.pump(&mut events, &close, false).unwrap();
                        }
                        session.gate.lock().unwrap().input_closed = input_closed;
                        session.closing = true;
                        if already_cancelled {
                            stop.request(StopReason::Cancel);
                        } else {
                            session.before_drain_wait = Some(Box::new(move || stop.request(StopReason::Cancel)));
                        }
                        let drain = async {
                            tokio::time::timeout(
                                Duration::from_millis(100),
                                session.drain(
                                    Ok(()), &mut frames, &close, &mut events, session.stop,
                                    Instant::now() + CLOSE_GRACE,
                                ),
                            )
                            .await
                            .expect("cancel must wake close")
                            .unwrap_err()
                        };
                        let error = if let Some(wrapped) = mode {
                            one_turn::TEST_CLOSE_DIAGNOSTIC.scope(wrapped, drain).await
                        } else {
                            drain.await
                        };
                        assert_eq!(error.code, "cancelled");
                    });
                });
            }
        }
    }

    #[test]
    fn driver_preserves_the_order_of_buffered_turn_completion_and_provider_failure() {
        for completed_first in [true, false] {
            with_turn(|mut session, _controls, provider, mut events, _| {
                runtime().block_on(async {
                    let (_frames, mut frames) = mpsc::channel(1);
                    let (_close, mut close) = watch::channel(None);
                    let (arm, _) = watch::channel(None);
                    let (_, mut alarms) = mpsc::channel(1);
                    let failure = Failure::new("provider_error", "The provider connection closed.");
                    let failed = ProviderEvent::Failed(failure.clone());
                    let completed = ProviderEvent::Finished(1, "completed");
                    // Queue both before the driver can publish a turn outcome.
                    let ordered = if completed_first {
                        [completed, failed]
                    } else {
                        [failed, completed]
                    };
                    for event in ordered {
                        provider.send(event).await.unwrap();
                    }
                    let outcome = session
                        .drive(
                            &mut frames,
                            &mut close,
                            &mut events,
                            &arm,
                            &mut alarms,
                            session.stop,
                        )
                        .await;
                    assert_eq!(outcome.as_ref().unwrap_err(), &failure);
                    assert!(session.writer.take_session_event().is_none());
                    drop(provider);
                    let error = session
                        .drain(
                            outcome,
                            &mut frames,
                            &close,
                            &mut events,
                            session.stop,
                            Instant::now() + CLOSE_GRACE,
                        )
                        .await
                        .unwrap_err();
                    assert_eq!(error, failure);
                    let turn = session.writer.take_session_event().unwrap();
                    assert_eq!(turn["kind"], "turn_finished");
                    assert_eq!(
                        turn["data"],
                        if completed_first {
                            json!({"outcome":"completed","error":null})
                        } else {
                            json!({"outcome":"failed","error":failure.to_json()})
                        }
                    );
                    assert!(session.writer.take_session_event().is_none());
                });
            });
        }
    }

    /// Deliver a refusal and then `end` to one open turn, of a chat and of
    /// a configured run. Returns the chat's `turn_finished` data and the code
    /// of the failure the run recorded.
    fn refused_turn(end: impl Fn() -> ProviderEvent, backlog: bool) -> (Value, Option<&'static str>) {
        let deliver = |mode: Mode<'_>| {
            let mut data = Value::Null;
            with_mode_turn(mode, None, false, None, |mut session, _controls, provider, mut queued, _| {
                runtime().block_on(async {
                    let (_, close) = watch::channel(None);
                    let refusal = ProviderEvent::TurnFailure(1, Failure::command_refused());
                    provider.send(refusal).await.unwrap();
                    session.pump(&mut queued, &close, false).unwrap();
                    session.backlog = backlog;
                    provider.send(end()).await.unwrap();
                    session.pump(&mut queued, &close, false).unwrap();
                    session.finish_turn().unwrap();
                    while let Some(frame) = session.writer.take_session_event() {
                        if frame["kind"] == "turn_finished" {
                            data = frame["data"].clone();
                        }
                    }
                });
            });
            data
        };
        let mut run = one_turn::State::for_test(Provider::Claude);
        deliver(Mode::OneTurn(&mut run));
        (deliver(Mode::Chat), run.failure_code())
    }

    #[test]
    fn a_refused_turn_ends_invalid_request_unless_something_stronger_ends_it() {
        for native in ["completed", "failed"] {
            let (data, run) = refused_turn(|| ProviderEvent::Finished(1, native), false);
            assert_eq!(data["error"]["code"], "invalid_request", "{native}: {data}");
            assert_eq!(run, Some("invalid_request"), "{native}");
        }
        let (data, run) = refused_turn(|| ProviderEvent::Finished(1, "interrupted"), false);
        assert_eq!((data["outcome"].as_str(), run), (Some("interrupted"), None), "{data}");
        let (data, run) = refused_turn(|| ProviderEvent::FinishedAfterInterrupt(1, "failed"), false);
        assert_eq!(data["error"]["code"], "provider_error", "{data}");
        assert_eq!(run, None);
        let (data, run) = refused_turn(|| ProviderEvent::FinishedAfterInterrupt(1, "completed"), false);
        assert_eq!((data["outcome"].as_str(), run), (Some("completed"), None), "{data}");
        assert!(data["error"].is_null(), "{data}");
        let (data, run) = refused_turn(|| ProviderEvent::Finished(1, "completed"), true);
        assert_eq!(data["error"]["code"], event_backlog().code, "{data}");
        assert_eq!(run, None);
    }

    #[test]
    fn driver_preserves_buffered_completion_at_disconnect_and_stop_boundaries() {
        for eof in [false, true] {
            with_turn(|mut session, _controls, provider, mut events, stop| {
                runtime().block_on(async {
                    let (_, mut frames) = mpsc::channel(1);
                    let (_, mut close) = watch::channel(None);
                    let (arm, _) = watch::channel(None);
                    let (_, mut alarms) = mpsc::channel(1);
                    for event in [
                        ProviderEvent::Event(1, "answer_snapshot".into(), json!({"text":"final"})),
                        ProviderEvent::Finished(1, "completed"),
                        ProviderEvent::Event(1, "answer_snapshot".into(), json!({"text":"late"})),
                        ProviderEvent::Finished(1, "failed"),
                    ] {
                        provider.send(event).await.unwrap();
                    }
                    fill_event_lane(&mut session);
                    session.staged_provider_event = events.try_recv().ok();
                    // Both transitions occur after the outer stop check, before
                    // the driver takes the selected frame out of the buffer.
                    let connected_at_stop = if eof {
                        session.before_pump = Some(Box::new(move || stop.request(StopReason::Eof)));
                        Some(provider)
                    } else {
                        session.before_pump = Some(Box::new(move || drop(provider)));
                        None
                    };
                    let outcome = session
                        .drive(
                            &mut frames,
                            &mut close,
                            &mut events,
                            &arm,
                            &mut alarms,
                            session.stop,
                        )
                        .await;
                    assert_eq!(
                        outcome.as_ref().unwrap_err().code,
                        if eof { "cancelled" } else { "provider_error" }
                    );
                    drop(connected_at_stop);
                    session
                        .drain(
                            outcome,
                            &mut frames,
                            &close,
                            &mut events,
                            session.stop,
                            Instant::now() + CLOSE_GRACE,
                        )
                        .await
                        .unwrap_err();
                    for _ in 0..protocol::WRITER_QUEUE {
                        assert_eq!(
                            session.writer.take_session_event().unwrap()["data"]["text"],
                            "full"
                        );
                    }
                    assert_eq!(
                        session.writer.take_session_event().unwrap()["data"]["text"],
                        "final"
                    );
                    assert_eq!(
                        session.writer.take_session_event().unwrap()["data"]["outcome"],
                        "completed"
                    );
                    assert!(session.writer.take_session_event().is_none());
                })
            });
        }
    }

    #[test]
    fn only_explicit_and_idle_close_share_the_drain_deadline() {
        for cause in ["explicit", "idle", "overflow"] {
            with_turn(|mut session, mut controls, provider, mut events, _| {
                runtime().block_on(async {
                    session.turn = None;
                    let (input, mut frames) = mpsc::channel(1);
                    let (close_tx, mut close) = watch::channel(None);
                    let (arm, _) = watch::channel(None);
                    let (alarm, mut alarms) = mpsc::channel(1);
                    match cause {
                        "explicit" => {
                            close_tx.send_replace(Some("close".into()));
                        }
                        "idle" => {
                            let at = Instant::now();
                            session.idle = Some(at);
                            alarm.try_send(at).unwrap();
                        }
                        _ => {
                            assert!(input.try_send(Inbound::SessionOverflow).is_ok());
                        }
                    }
                    let stop = session.stop;
                    let outcome = session
                        .drive(
                            &mut frames,
                            &mut close,
                            &mut events,
                            &arm,
                            &mut alarms,
                            stop,
                        )
                        .await;
                    let expected_error = (cause == "overflow").then_some("core_error");
                    assert_eq!(
                        outcome.as_ref().err().map(|error| error.code),
                        expected_error
                    );
                    let deadline = Instant::now() + CLOSE_GRACE;
                    let (result, ()) = tokio::join!(
                        session.drain(outcome, &mut frames, &close, &mut events, stop, deadline),
                        async {
                            assert!(matches!(controls.recv().await, Some(Control::Close)));
                            assert_eq!(
                                provider.graceful_close_deadline(),
                                expected_error.is_none().then_some(deadline),
                                "{cause}"
                            );
                            assert!(provider.close_input(|| {}).await.unwrap());
                            drop(provider);
                        }
                    );
                    assert_eq!(result.err().map(|error| error.code), expected_error);
                });
            });
        }
    }

    #[test]
    fn driver_validates_priority_close_duplicate_when_stop_is_also_ready() {
        for reason in [StopReason::Eof, StopReason::Cancel] {
            with_turn(|mut session, _controls, _provider, mut events, stop| {
                runtime().block_on(async {
                    let (_frames, mut frames) = mpsc::channel(1);
                    let (close_tx, mut close) = watch::channel(None);
                    let (arm, _) = watch::channel(None);
                    let (_, mut alarms) = mpsc::channel(1);
                    session.commands.insert("reused".to_owned());
                    close_tx.send_replace(Some("reused".to_owned()));
                    stop.request(reason);
                    drop(close_tx);
                    assert_eq!(
                        session
                            .drive(
                                &mut frames,
                                &mut close,
                                &mut events,
                                &arm,
                                &mut alarms,
                                session.stop
                            )
                            .await
                            .unwrap_err()
                            .code,
                        "invalid_request"
                    );
                })
            });
        }
    }

    #[test]
    fn saturated_control_and_queued_late_approval_precede_provider_eof() {
        with_turn(|mut session, mut controls, provider, mut events, _| {
            runtime().block_on(async {
                let (_, close) = watch::channel(None);
                session.interrupt(None).unwrap();
                session.pump(&mut events, &close, false).unwrap();
                session.closing = true;
                provider.send(ProviderEvent::Interrupted(1)).await.unwrap();
                for name in ["first", "late"] {
                    provider
                        .send(ProviderEvent::Approval(request(name)))
                        .await
                        .unwrap();
                }
                session.pump(&mut events, &close, false).unwrap();
                assert!(matches!(controls.try_recv(), Ok(Control::Interrupt(1))));
                for name in ["first", "late"] {
                    session.pump(&mut events, &close, false).unwrap();
                    let Ok(Control::Approval(dispatch)) = controls.try_recv() else {
                        panic!("missing refusal")
                    };
                    provider
                        .dispatch(dispatch, |reply| {
                            assert_eq!(reply.key.request, name);
                            assert_eq!(reply.decision, "deny");
                            Ok(())
                        })
                        .await
                        .unwrap();
                }
                session.pump(&mut events, &close, false).unwrap();
                assert!(matches!(controls.try_recv(), Ok(Control::Close)));
            })
        });
    }
}

#[cfg(all(test, debug_assertions))]
#[path = "session/native_policy_tests.rs"]
mod native_policy_tests;
