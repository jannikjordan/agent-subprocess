//! Interactive session lifecycle shared by provider adapters.

pub(crate) mod agents;
pub(crate) mod approval;
// The Codex adapter moves to the ledger in the next commit of #368.
#[allow(dead_code)]
pub(crate) mod authority;
pub(crate) mod one_turn;
#[cfg(debug_assertions)]
mod scripted;
pub(crate) mod transport;

use crate::claims::{Claim, Store};
use crate::evidence;
use crate::failure::Failure;
use crate::operation::deadline_after;
use crate::process::{Stop, StopReason};
use crate::protocol::{self, Inbound, ModelSelection, RunIdentity, SessionCapacity, Writer};
use crate::providers::{
    Provider, claude_session, codex_app_server, is_session_id, validate_model_effort,
};
use crate::user_cli;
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
const TEXT_LIMIT: usize = 1024 * 1024;
const REVIEW_ID_PREFIX: &str = "review:";
const COMMAND_LIMIT: usize = crate::run_rules::RECEIPT_FRAMES - 1;
// The adapter must be able to take a full turn's refusals, interrupt and EOF.
pub(crate) const CONTROL_QUEUE: usize = protocol::WRITER_QUEUE + 2;
type Result<T> = std::result::Result<T, Failure>;

pub(crate) struct OpenSession {
    pub(crate) cwd: String,
    pub(crate) executable: Option<Vec<String>>,
    pub(crate) mode: String,
    pub(crate) selection: ModelSelection,
    pub(crate) title: Option<String>,
    pub(crate) resume: Option<String>,
    pub(crate) ephemeral: bool,
    pub(crate) trust_workspace: bool,
    pub(crate) environment: Vec<(OsString, OsString)>,
    startup: f64,
    turn: Option<f64>,
    idle: Option<f64>,
    approval_timeout: Option<f64>,
    approval_policy: Option<String>,
    pub(crate) child_requests: agents::ChildRequests,
    /// The app server of an app-only session.
    app_tools: Option<Arc<claude_session::app_tools::Config>>,
}

fn invalid() -> Failure {
    Failure::invalid_frame()
}

fn identifier(value: &Value) -> Result<&str> {
    let value = value.as_str().ok_or_else(invalid)?;
    let name = value
        .strip_prefix("--")
        .or_else(|| value.strip_prefix('-'))
        .unwrap_or(value);
    let mut bytes = name.bytes();
    if name.len() <= 64
        && bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    {
        Ok(value)
    } else {
        Err(invalid())
    }
}

fn mode_request(frame: &Map<String, Value>) -> Result<(&str, bool)> {
    let mode = identifier(frame.get("approval_mode").ok_or_else(invalid)?)?;
    let acknowledged = match frame.get("acknowledge_unrestricted") {
        Some(value) => value.as_bool().ok_or_else(invalid)?,
        None => false,
    };
    Ok((mode, acknowledged))
}

fn validate_mode(provider: Provider, mode: &str, acknowledged: bool) -> Result<()> {
    if matches!(mode, "ask" | "accept_edits" | "plan") {
        return Ok(());
    }
    if !evidence::permission_mode_feature(mode)
        .is_some_and(|feature| evidence::supports(provider, feature))
    {
        return Err(Failure::new(
            "unsupported_setting",
            "The provider does not offer the requested approval mode.",
        ));
    }
    if mode == "full_access" && !acknowledged {
        return Err(Failure::new(
            "permission_denied",
            "Full access requires an explicit acknowledgement on this request.",
        )
        .with_reason("unrestricted_ack_required"));
    }
    Ok(())
}

fn require_mode_mapping(mode: &str, mapped: &[&str]) -> Result<()> {
    if evidence::permission_mode_feature(mode).is_some() && !mapped.contains(&mode) {
        return Err(Failure::new(
            "unsupported_setting",
            "The adapter does not implement the requested approval mode.",
        ));
    }
    Ok(())
}

fn is_review_event(kind: &str) -> bool {
    matches!(
        kind,
        "approval_review_started" | "approval_review_completed"
    )
}

fn seconds(frame: &Map<String, Value>, key: &str) -> Result<Option<f64>> {
    frame
        .get(key)
        .map(|value| {
            value
                .as_f64()
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                .ok_or_else(invalid)
        })
        .transpose()
}

impl OpenSession {
    /// Check the consent settings of a `user_cli` session and return its mode.
    fn configured_mode(provider: Provider, frame: &Map<String, Value>) -> Result<&str> {
        if let Some(failure) = crate::run_rules::native_tool_failure(
            frame.get("native_tools"),
            None,
            provider.name(),
            "user_cli",
            "ephemeral",
            false,
        ) {
            return Err(failure);
        }
        if frame.get("permissions").and_then(Value::as_str) != Some("user_cli")
            || frame.get("workspace_trusted").and_then(Value::as_bool) != Some(true)
            || frame
                .get("trust_workspace")
                .is_some_and(|value| !value.is_boolean())
        {
            return Err(invalid());
        }
        let (mode, acknowledged) = mode_request(frame)?;
        validate_mode(provider, mode, acknowledged)?;
        Ok(mode)
    }

    fn parse(provider: Provider, frame: Map<String, Value>) -> Result<Self> {
        if frame.contains_key(crate::protocol::REMOVED_ATTESTATION) {
            return Err(invalid());
        }
        let app_tools = claude_session::app_tools::session_config(provider, &frame)?;
        let mode = if app_tools.is_some() {
            "ask"
        } else {
            Self::configured_mode(provider, &frame)?
        };
        let optional = |key| protocol::string_if_present(&frame, key).map_err(|()| invalid());
        let title = optional("title")?;
        let resume = optional("resume_session_id")?;
        let ephemeral = match optional("session")?.as_deref() {
            None | Some("persistent") => false,
            Some("ephemeral") if title.is_none() && resume.is_none() => true,
            _ => return Err(invalid()),
        };
        if title.as_ref().is_some_and(String::is_empty)
            || resume.as_deref().is_some_and(|id| !is_session_id(id))
        {
            return Err(invalid());
        }
        let policy_operation = if one_turn::active() {
            "run"
        } else {
            "interactive"
        };
        let policy_retention = if resume.is_some() {
            "resume"
        } else if ephemeral {
            "ephemeral"
        } else {
            "persistent"
        };
        let approval_policy = approval::check_policy(
            frame.get("approval_policy"),
            policy_operation,
            provider.name(),
            mode,
            policy_retention,
        )
        .or_else(|failure| {
            if failure.message
                == crate::run_rules::policy_unavailable(
                    policy_operation,
                    provider.name(),
                    crate::platform::current()
                        .map(|os| os.name())
                        .unwrap_or("unknown"),
                    mode,
                    policy_retention,
                    frame["approval_policy"].as_str().unwrap_or(""),
                )
                && (approval::policy_fixture(&frame) || one_turn::fixture_enabled())
            {
                Ok(frame["approval_policy"].as_str().map(str::to_owned))
            } else {
                Err(failure)
            }
        })?;
        let executable = protocol::executable(frame.get("executable")).map_err(|()| invalid())?;
        let names = match frame.get("env_passthrough") {
            Some(names) => serde_json::from_value(names.clone()).map_err(|_| invalid())?,
            None => Vec::new(),
        };
        let environment = if app_tools.is_some() {
            // The app route builds its own restricted environment.
            Vec::new()
        } else {
            user_cli::launch_environment(&crate::platform::environment(), &names)?
        };
        let selection = ModelSelection::parse(&frame).map_err(|()| invalid())?;
        validate_model_effort(provider, selection.model.as_deref(), selection.effort.as_deref())?;
        let cwd = frame
            .get("cwd")
            .and_then(Value::as_str)
            .and_then(|path| crate::platform::resolve(Path::new(path)).ok())
            .filter(|path| path.is_dir())
            .ok_or_else(|| {
                Failure::new("invalid_request", "Choose an existing working directory.")
            })?;
        Ok(Self {
            cwd: cwd.into_os_string().into_string().map_err(|_| invalid())?,
            executable,
            mode: mode.to_owned(),
            selection,
            title,
            resume,
            ephemeral,
            trust_workspace: frame.get("trust_workspace") == Some(&Value::Bool(true)),
            environment,
            startup: seconds(&frame, "startup_timeout_seconds")?.unwrap_or(120.0),
            turn: seconds(&frame, "turn_deadline_seconds")?,
            idle: seconds(&frame, "idle_close_seconds")?,
            approval_timeout: seconds(&frame, "approval_timeout_seconds")?,
            child_requests: match frame.get("agent_approvals") {
                None | Some(Value::Bool(false)) => agents::ChildRequests::AsBefore,
                Some(Value::Bool(true)) if approval_policy.is_some() => agents::ChildRequests::Named,
                Some(Value::Bool(true)) => agents::ChildRequests::Detached,
                Some(_) => return Err(invalid()),
            },
            approval_policy,
            app_tools: app_tools.map(Arc::new),
        })
    }
}

#[cfg_attr(not(debug_assertions), allow(dead_code))]
pub(crate) enum Control {
    Send { turn: u64, text: String },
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
    Event(u64, String, Value),
    RunUsage(crate::run_usage::UsageObservation),
    TurnUsage(u64, Option<crate::run_usage::RunUsage>),
    LateUsage(u64, Value),
    RunToolInventory(crate::tool_inventory::ToolInventory),
    DroppedRequiredEvent(u64, &'static str, bool),
    /// The agent registry changed; the driver reads it again.
    AgentsChanged,
    SessionEvent(&'static str, Value),
    TitleResult(std::result::Result<Value, Failure>),
    Approval(approval::Request),
    Withdraw(approval::Key),
    /// The ledger takes back the card of this ticket.
    Refused(u64),
    ApprovalDispatched(u64, approval::Outcome),
    Finished(u64, &'static str),
    FinishedAfterInterrupt(u64, &'static str),
    Interrupted(u64),
    InputClosed,
    RunCloseConfirmed(Instant),
    RunCloseFailed(Failure),
    Failed(Failure),
}

pub(crate) enum ApprovalWrite<'a> {
    Reply(&'a approval::Reply),
    Complete { cancel: bool },
    Abandon,
}

struct WritingApproval {
    instance: u64,
    replacement: Option<tokio::sync::oneshot::Sender<Result<()>>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Replacement {
    Vacant,
    Retired,
    Delivered,
}

// The adapter serializes native request publication, dispatch and input cutoff.
/// Cancel ends one Codex sub-agent. Claude's interrupt stops the whole tree.
fn cancels_one(provider: Option<Provider>, key: &approval::Key) -> bool {
    provider == Some(Provider::Codex) && key.owner.is_some()
}

/// The limit of one provider control step.
fn control_timeout(stage: &str) -> Duration {
    crate::hooks::session_control_timeout(stage).unwrap_or(CONTROL_TIMEOUT)
}

/// The deadline of one provider control step that starts now.
pub(crate) fn control_deadline(stage: &str) -> Instant {
    Instant::now() + control_timeout(stage)
}

struct ProviderState {
    live: Vec<approval::Live>,
    policy: Option<String>,
    approvals_changed: watch::Sender<()>,
    writing: Option<WritingApproval>,
    next_instance: u64,
    /// The user turns, and what Claude's sub-agents may be granted.
    ledger: authority::Ledger,
    /// Which CLI it is: a Codex cancel ends one sub-agent only.
    provider: Option<Provider>,
    agents: agents::Agents,
    app_turn_deadline: Option<(u64, Instant)>,
    connected: bool,
    draining: bool,
    input_closed: bool,
    graceful_close_deadline: Option<Instant>,
    account: crate::auth::Evidence,
}

impl Default for ProviderState {
    fn default() -> Self {
        Self {
            live: Vec::new(),
            policy: None,
            approvals_changed: watch::channel(()).0,
            writing: None,
            next_instance: 0,
            ledger: authority::Ledger::new(Provider::Claude, agents::ChildRequests::AsBefore, false),
            provider: None,
            agents: agents::Agents::default(),
            app_turn_deadline: None,
            connected: true,
            draining: false,
            input_closed: false,
            graceful_close_deadline: None,
            account: crate::auth::Evidence::default(),
        }
    }
}

impl ProviderState {
    /// Adapter tests send turns without the driver that opens them.
    #[cfg(test)]
    fn with_open_turns(turns: u64) -> Self {
        let mut state = Self::default();
        (1..=turns).for_each(|turn| state.ledger.turn_opened(turn));
        state
    }

    /// End what the user turn grants. `u64::MAX` revokes every grant.
    fn stop_grants(&mut self, turn: u64) {
        if turn == u64::MAX {
            self.ledger.close();
        } else {
            self.ledger.turn_closed(turn);
        }
        self.approvals_changed.send_replace(());
    }

    fn turn_closed(&self, turn: u64) -> bool {
        self.ledger.is_turn_closed(turn)
    }

    /// An ended user turn grants nothing. A sub-agent's own request lasts as
    /// long as its execution may be granted something.
    fn closed(&self, key: &approval::Key) -> bool {
        // Claude's requests are judged by the ledger, never by the registry.
        if self.provider == Some(Provider::Claude)
            && let Some(ticket) = key.ticket
        {
            return !self.ledger.verdict(ticket, Instant::now());
        }
        match key.owner.as_ref().filter(|owner| owner.detached) {
            Some(owner) => self.turn_closed(u64::MAX) || !self.agents.authorizes(owner.serial),
            None => self.turn_closed(key.turn),
        }
    }

    /// A reply could not be written. A sub-agent's own request closes no turn.
    fn stop_turn_grants(&mut self, key: &approval::Key) {
        if key.detached() {
            self.approvals_changed.send_replace(());
        } else {
            self.stop_grants(key.turn);
        }
    }

    /// Revoke every sub-agent of the turns so far, also those reported later.
    fn revoke_agents(&mut self) {
        let latest = self.ledger.latest();
        let mut changed = self.ledger.stop();
        if !self.agents.stopped(latest) {
            self.agents.stop(latest);
            changed = true;
        }
        if changed {
            self.approvals_changed.send_replace(());
        }
    }

    /// A cancel or an accepted plan is about to reach the CLI: revoke what it
    /// ends before another reply can be written.
    fn end_authority(&mut self, key: &approval::Key) {
        match &key.owner {
            Some(owner) if cancels_one(self.provider, key) => {
                self.agents.revoke(owner.serial);
                self.stop_turn_grants(key);
            }
            // The whole tree ends, so no open turn grants anything either.
            _ => {
                self.revoke_agents();
                self.ledger.close_turns();
                self.approvals_changed.send_replace(());
            }
        }
    }

    fn check_replacement(&self, matches: impl Fn(&approval::Key) -> bool) -> Result<()> {
        if self.live.iter().any(|key| {
            self.writing
                .as_ref()
                .is_some_and(|write| write.instance == key.key.instance)
                && matches(&key.key)
        }) {
            return Err(Failure::protocol(
                "The provider reused an approval being written.",
            ));
        }
        Ok(())
    }
}

/// The driver owns the claim until the adapter and its process tree have stopped.
struct WriterClaim {
    store: Store,
    held: Mutex<Option<Claim>>,
}

impl WriterClaim {
    fn new(store: Store, held: Option<Claim>) -> Self {
        Self {
            store,
            held: Mutex::new(held),
        }
    }

    async fn confirm(
        &self,
        id: Option<&str>,
        stop: &Stop,
        deadline: Option<Instant>,
    ) -> Result<()> {
        if let Some(held) = self.held.lock().unwrap().as_ref() {
            return held.verify_id(id);
        }
        if let Some(id) = id {
            let budget = crate::hooks::session_control_timeout(hook_label!("session-writer-claim"))
                .unwrap_or(CONTROL_TIMEOUT);
            let claim_by = Instant::now() + budget;
            let claim = self
                .store
                .claim(
                    id,
                    false,
                    stop,
                    deadline.map_or(claim_by, |due| due.min(claim_by)),
                )
                .await
                .map_err(crate::failure::Error::into_failure)?;
            let mut held = self.held.lock().unwrap();
            if let Some(current) = held.as_ref() {
                current.verify_id(Some(id))?;
            } else {
                *held = Some(claim);
            }
        }
        Ok(())
    }

    fn release(&self) -> Result<()> {
        let claim = self.held.lock().unwrap().take();
        Claim::release(claim)
    }
}

pub(crate) struct ProviderEvents {
    pub(crate) collect_usage: bool,
    #[cfg(test)]
    test_hold: Option<Arc<transport::ApprovalHold>>,
    claim: Arc<WriterClaim>,
    events: mpsc::Sender<ProviderEvent>,
    gate: Arc<Mutex<ProviderState>>,
    approvals: Arc<Semaphore>,
    stop: Stop,
    close: watch::Receiver<Option<String>>,
}

#[cfg_attr(not(debug_assertions), allow(dead_code))]
impl ProviderEvents {
    #[cfg(test)]
    pub(crate) fn for_test() -> (Arc<Self>, mpsc::Receiver<ProviderEvent>) {
        Self::for_test_with_store(Store::new(Provider::Claude, None))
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
            stop: crate::process::stop_channel().1,
            close: watch::channel(None).1,
        };
        (Arc::new(provider), rx)
    }

    pub(crate) async fn confirm_writer_claim(&self, id: &str, deadline: Instant) -> Result<()> {
        self.claim
            .confirm(Some(id), &self.stop, Some(deadline))
            .await
    }

    pub(crate) async fn confirm_run_close(&self) -> Result<()> {
        let permit = self.events.reserve().await.map_err(|_| provider_exit())?;
        permit.send(ProviderEvent::RunCloseConfirmed(Instant::now()));
        Ok(())
    }

    /// Update the account evidence at once. A queued event could be lost
    /// behind a cancel and leave a contradicted value in the result.
    pub(crate) fn account(&self, update: impl FnOnce(&mut crate::auth::Evidence)) {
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
        if let ProviderEvent::Failed(error) | ProviderEvent::RunCloseFailed(error) = &event {
            // Stop provider writes even when the event queue delays delivery.
            self.stop_grants(u64::MAX);
            if crate::auth::invalidates_source(error.code) {
                self.account(crate::auth::Evidence::revoke);
            }
        }
        // A report carrying a native ID is acknowledged only after the driver
        // owns that ID. A provider may otherwise write before the report is consumed.
        if let ProviderEvent::Ready(report, _) | ProviderEvent::Attested(report, _) = &event {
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

    // The closure applies the reply to this instance at the provider's input
    // boundary. A writer must never reinterpret the reply using a reused ID.
    pub(crate) async fn dispatch(
        &self,
        dispatch: approval::Dispatch,
        apply: impl FnOnce(&approval::Reply) -> Result<()>,
    ) -> Result<()> {
        let mut apply = Some(apply);
        self.dispatch_when_written(dispatch, |_, step| {
            Poll::Ready(match step {
                ApprovalWrite::Reply(reply) => apply.take().expect("dispatch applies once")(reply),
                _ => Ok(()),
            })
        })
        .await
    }

    /// Validate again on each write poll, while holding the same gate as withdrawal.
    pub(crate) async fn dispatch_when_written(
        &self,
        dispatch: approval::Dispatch,
        mut write: impl FnMut(&mut std::task::Context<'_>, ApprovalWrite<'_>) -> Poll<Result<()>>,
    ) -> Result<()> {
        use approval::Outcome;
        let permit = self.events.reserve().await.map_err(|_| provider_exit())?;
        let instance = dispatch.reply.key.instance;
        let mut changes = self.approval_changes();
        let mut close_signal = self.close.clone();
        let mut stop_seen = false;
        let mut deadline = dispatch.deadline;
        let mut refusal_timer = None;
        let (mut outcome, mut result) = {
            let writing = std::future::poll_fn(|cx| {
                let mut state = self.gate.lock().unwrap();
                let close = self.close.borrow();
                self.stop.with_reason(|stop| {
                    let reply = &dispatch.reply;
                    let outcome = match state
                        .live
                        .iter()
                        .position(|live| live.key.same_native(&reply.key))
                    {
                        None => Outcome::Gone,
                        Some(index) if state.live[index].key != reply.key => Outcome::Replaced,
                        Some(index) => {
                            let expired = dispatch.deadline.is_some_and(|at| Instant::now() >= at);
                            let reason = if state.draining || stop.is_some() || close.is_some() {
                                "draining"
                            } else if expired {
                                "timed_out"
                            } else if dispatch.reason == "answered"
                                && (state.closed(&reply.key)
                                    || !state.live[index].accepts(reply))
                            {
                                "turn_ended"
                            } else {
                                dispatch.reason
                            };
                            let refusal;
                            let reply = if reason == "answered" {
                                reply
                            } else {
                                refusal = approval::Reply {
                                    key: reply.key.clone(),
                                    decision: state.live[index].refusal().to_owned(),
                                    fields: Map::new(),
                                    credit: None,
                                };
                                &refusal
                            };
                            // Denial must settle even when legacy chat has no timer.
                            let refusing = reason != "answered"
                                || matches!(reply.decision.as_str(), "deny" | "decline" | "cancel");
                            let refusal_expired = refusing && {
                                let timer = refusal_timer.get_or_insert_with(|| {
                                    Box::pin(sleep(if reason == "timed_out" {
                                        APPROVAL_REFUSAL_WRITE_TIMEOUT
                                    } else {
                                        CONTROL_TIMEOUT
                                    }))
                                });
                                if reason == "timed_out" {
                                    let cutoff = Instant::now() + APPROVAL_REFUSAL_WRITE_TIMEOUT;
                                    if cutoff < timer.deadline() {
                                        timer.as_mut().reset(cutoff);
                                    }
                                }
                                Instant::now() >= timer.deadline()
                                    || timer.as_mut().poll(cx).is_ready()
                            };
                            let attempt = if refusal_expired {
                                Poll::Ready(Err(Failure::timeout()))
                            } else {
                                write(cx, ApprovalWrite::Reply(reply))
                            };
                            let written = match attempt {
                                Poll::Pending if expired && !refusing => Err(Failure::timeout()),
                                Poll::Pending => return Poll::Pending,
                                Poll::Ready(result) => result,
                            };
                            if let Err(failure) = written {
                                state.live.swap_remove(index);
                                if let Some(ticket) = reply.key.ticket {
                                    state.ledger.answered(ticket, false);
                                }
                                state.stop_turn_grants(&reply.key);
                                state.approvals_changed.send_replace(());
                                return Poll::Ready((Outcome::Unwritable(reason), Err(failure)));
                            }
                            state.writing = Some(WritingApproval {
                                instance,
                                replacement: None,
                            });
                            let next_mode = reply.plan_exit_mode();
                            let ends = reply.decision == "cancel" || next_mode.is_some();
                            if let Some(ticket) = reply.key.ticket {
                                // Before the CLI can use the ID again.
                                state.ledger.answered(ticket, ends);
                            }
                            if ends {
                                // Freeze the old turn before another reply can reach stdin.
                                // The reopen still requires the completed write receipt.
                                state.end_authority(&reply.key);
                            }
                            if next_mode.is_some() {
                                // An accepted plan replaces the CLI process.
                                state.ledger.process_ended();
                            }
                            if let Some(mode) = next_mode {
                                Outcome::PlanAccepted(mode)
                            } else {
                                Outcome::Applied(reason, reply.decision.clone())
                            }
                        }
                    };
                    Poll::Ready((outcome, Ok(())))
                })
            });
            tokio::pin!(writing);
            loop {
                tokio::select! {
                    result = &mut writing => break result,
                    Ok(()) = changes.changed() => {},
                    Ok(()) = close_signal.changed() => {},
                    () = self.stop.wait(), if !stop_seen => stop_seen = true,
                    () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => deadline = None,
                }
            }
        };
        let applied = match outcome {
            Outcome::Applied(reason, _) => Some(reason),
            Outcome::PlanAccepted(_) => Some("answered"),
            _ => None,
        };
        if let Some(reason) = applied {
            let completion_deadline = refusal_timer
                .as_ref()
                .map(|timer| timer.deadline())
                .or(dispatch.deadline);
            // The complete frame has reached the native write call. On Windows,
            // the pipe may still be completing that write in the kernel.
            let reuse = async {
                loop {
                    if self
                        .gate
                        .lock()
                        .unwrap()
                        .writing
                        .as_ref()
                        .is_some_and(|write| {
                            write.instance == instance && write.replacement.is_some()
                        })
                    {
                        return;
                    }
                    let _ = changes.changed().await;
                }
            };
            let completed = tokio::select! {
                biased;
                result = std::future::poll_fn(|cx| write(cx, ApprovalWrite::Complete { cancel: false })) => Some(result),
                () = reuse => None,
                () = sleep_until(completion_deadline.unwrap_or_else(Instant::now)), if completion_deadline.is_some() => None,
            };
            result = match completed {
                Some(result) => result,
                // CancelIoEx can lose to completion. The native write result
                // still decides which receipt the SDK sees.
                None => tokio::time::timeout(
                    CLOSE_GRACE / 2,
                    std::future::poll_fn(|cx| write(cx, ApprovalWrite::Complete { cancel: true })),
                )
                .await
                .unwrap_or_else(|_| Err(Failure::timeout())),
            };
            if result.is_err() {
                let _ = tokio::time::timeout(
                    CLOSE_GRACE / 2,
                    std::future::poll_fn(|cx| write(cx, ApprovalWrite::Abandon)),
                )
                .await;
            }
            let mut state = self.gate.lock().unwrap();
            let replacement = state.writing.take().and_then(|write| write.replacement);
            if result.is_err() {
                state.stop_turn_grants(&dispatch.reply.key);
                outcome = if replacement.is_some() {
                    Outcome::Replaced
                } else {
                    Outcome::Unwritable(reason)
                };
            }
            state.live.retain(|live| live.key.instance != instance);
            permit.send(ProviderEvent::ApprovalDispatched(instance, outcome));
            if let Some(replacement) = replacement {
                let _ = replacement.send(result.clone());
            }
            state.approvals_changed.send_replace(());
        } else {
            let closed = tokio::time::timeout(
                CLOSE_GRACE / 2,
                std::future::poll_fn(|cx| write(cx, ApprovalWrite::Abandon)),
            )
            .await
            .unwrap_or_else(|_| Err(Failure::timeout()));
            result = result.and(closed);
            permit.send(ProviderEvent::ApprovalDispatched(instance, outcome));
        }
        result
    }

    /// Withdraw matching requests before waiting to publish their events.
    pub(crate) async fn withdraw_requests(
        &self,
        generation: u64,
        matches: impl Fn(&str) -> bool,
    ) -> Result<Vec<String>> {
        let by_request = |key: &approval::Key| matches(&key.request);
        let (withdrawn, _) = self
            .withdraw_selected(generation, |_| by_request, false)
            .await?;
        Ok(withdrawn)
    }

    /// Read or change the ledger under the same gate as approval writes.
    pub(crate) fn ledger<T>(&self, change: impl FnOnce(&mut authority::Ledger) -> T) -> T {
        change(&mut self.gate.lock().unwrap().ledger)
    }

    /// Change the agent registry under the same gate as approval writes.
    pub(crate) fn agents<T>(&self, change: impl FnOnce(&mut agents::Agents) -> T) -> T {
        change(&mut self.gate.lock().unwrap().agents)
    }

    /// The turn of an execution that a stop already covers: the one its record
    /// names, or the latest when it names none.
    pub(crate) fn stopped_turn(&self, named: Option<u64>) -> Option<u64> {
        let state = self.gate.lock().unwrap();
        Some(named.unwrap_or(state.ledger.latest())).filter(|turn| state.agents.stopped(*turn))
    }

    /// Report whether records wait that may still start an execution.
    pub(crate) async fn unresolved(&self, unresolved: bool) -> Result<()> {
        let changed = std::mem::replace(
            &mut self.gate.lock().unwrap().agents.unresolved,
            unresolved,
        ) != unresolved;
        if changed {
            self.send(ProviderEvent::AgentsChanged).await?;
        }
        Ok(())
    }

    /// Every change of an execution passes here: the registry changes and the
    /// requests of the execution it ended leave the write gate in one step.
    pub(crate) async fn settle(
        &self,
        generation: u64,
        change: impl FnOnce(&mut agents::Agents) -> Option<u64>,
    ) -> Result<Vec<String>> {
        let select = |state: &mut ProviderState| {
            let ended = change(&mut state.agents);
            move |key: &approval::Key| {
                key.owner
                    .as_ref()
                    .is_some_and(|owner| owner.detached && Some(owner.serial) == ended)
            }
        };
        let (withdrawn, _) = self.withdraw_selected(generation, select, false).await?;
        self.send(ProviderEvent::AgentsChanged).await?;
        Ok(withdrawn)
    }

    /// Retire an earlier native ID and wait for any submitted write's receipt.
    pub(crate) async fn replace_request(&self, generation: u64, id: &str) -> Result<Replacement> {
        let (withdrawn, delivered) = self
            .withdraw_selected(generation, |_| |key: &approval::Key| key.request == id, true)
            .await?;
        Ok(if delivered {
            Replacement::Delivered
        } else if withdrawn.is_empty() {
            Replacement::Vacant
        } else {
            Replacement::Retired
        })
    }

    async fn withdraw_selected<M: Fn(&approval::Key) -> bool>(
        &self,
        generation: u64,
        select: impl FnOnce(&mut ProviderState) -> M,
        replacing: bool,
    ) -> Result<(Vec<String>, bool)> {
        let (withdrawn, replacement) = {
            let mut state = self.gate.lock().unwrap();
            let matches = select(&mut state);
            let writing = state.writing.as_ref().map(|write| write.instance);
            let matched = |key: &approval::Key| key.generation == generation && matches(key);
            let in_flight = replacing
                && state
                    .live
                    .iter()
                    .any(|key| Some(key.key.instance) == writing && matched(&key.key));
            let replacement = if in_flight {
                let write = state.writing.as_mut().expect("matching submitted write");
                if write.replacement.is_some() {
                    return Err(Failure::protocol(
                        "The provider repeated a pending replacement.",
                    ));
                }
                let (done, wait) = tokio::sync::oneshot::channel();
                write.replacement = Some(done);
                Some(wait)
            } else {
                None
            };
            let withdrawn: Vec<_> = state
                .live
                .extract_if(.., |key| {
                    Some(key.key.instance) != writing && matched(&key.key)
                })
                .collect();
            if !withdrawn.is_empty() || replacement.is_some() {
                state.approvals_changed.send_replace(());
            }
            (withdrawn, replacement)
        };
        let mut requests = Vec::with_capacity(withdrawn.len());
        for key in withdrawn {
            requests.push(key.key.request.clone());
            self.events
                .send(ProviderEvent::Withdraw(key.key))
                .await
                .map_err(|_| provider_exit())?;
        }
        let delivered = if let Some(done) = replacement {
            done.await.map_err(|_| provider_exit())??;
            true
        } else {
            false
        };
        Ok((requests, delivered))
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
    fn live_request(&self, name: &str) -> Option<approval::Key> {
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
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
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

async fn adapter(
    provider: Provider,
    request: &OpenSession,
    stop: &Stop,
    startup: Instant,
) -> Result<Box<dyn Adapter>> {
    #[cfg(test)]
    if let Some(path) = one_turn::adapter_path() {
        return Ok(Box::new(scripted::load(&path)?));
    }
    if one_turn::configured_codex() {
        let adapter = codex_app_server::prepare_configured(request, stop, startup).await?;
        one_turn::native_adapter_selected();
        return Ok(Box::new(adapter));
    }
    #[cfg(debug_assertions)]
    if let Some(path) = crate::hooks::get(crate::hooks::ADAPTER) {
        let load = tokio::task::spawn_blocking(move || scripted::load(Path::new(&path)));
        let script = crate::process::before_stop(load, stop, startup)
            .await
            .map_err(|error| {
                if error.code == "timeout" {
                    startup_timeout()
                } else {
                    error
                }
            })?
            .map_err(|_| Failure::new("core_error", "The adapter could not be loaded."))??;
        return Ok(Box::new(script));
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
    if (one_turn::active() && provider == Provider::Claude) || claude_session::supported(provider) {
        let adapter = claude_session::prepare(request, stop, startup).await?;
        one_turn::native_adapter_selected();
        return Ok(Box::new(adapter));
    }
    Err(Failure::new(
        "unsupported_setting",
        "The provider does not support interactive sessions.",
    ))
}

pub(crate) async fn run(
    id: RunIdentity,
    frame: Option<Map<String, Value>>,
    writer: &Writer,
    frames: mpsc::Receiver<Inbound>,
    close: watch::Receiver<Option<String>>,
    stop: &Stop,
    start: Instant,
) {
    let request = frame
        .ok_or_else(invalid)
        .and_then(|frame| OpenSession::parse(id.provider, frame));
    run_open(id, request, writer, frames, close, stop, start).await;
}

// Keep typed tests on the same adapter preparation, driver and cleanup path as stdio.
async fn run_open(
    id: RunIdentity,
    request: Result<OpenSession>,
    writer: &Writer,
    mut frames: mpsc::Receiver<Inbound>,
    mut close: watch::Receiver<Option<String>>,
    stop: &Stop,
    start: Instant,
) {
    let prepared = async {
        let request = one_turn::bind_environment(request?);
        let startup = deadline_after(request.startup, start);
        let (adapter, claim, modes) = {
            let (cancel, prep_stop) = crate::process::stop_channel();
            let prep = async {
                let adapter = adapter(id.provider, &request, &prep_stop, startup).await?;
                let modes = adapter.permission_modes();
                require_mode_mapping(&request.mode, modes)?;
                let store = adapter.store(id.provider, Path::new(&request.cwd));
                let held = match request.resume.as_deref() {
                    Some(id) => Some(
                        store
                            .claim(id, true, &prep_stop, startup)
                            .await
                            .map_err(crate::failure::Error::into_failure)?,
                    ),
                    None => None,
                };
                Ok::<_, Failure>((adapter, Arc::new(WriterClaim::new(store, held)), modes))
            };
            tokio::pin!(prep);
            let selected = tokio::select! {
                biased;
                () = stop.wait() => None,
                Ok(()) = close.changed() => None,
                adapter = &mut prep => Some(adapter),
            };
            if let Some(adapter) = selected {
                adapter?
            } else {
                // Discovery owns its process until the probe has been reaped.
                cancel.request(StopReason::Cancel);
                let _ = prep.await;
                crate::process::settle_orphans(startup).await?;
                if stop.is_set() {
                    return Err(input_stop(stop, &mut frames, &close, &HashSet::new()));
                }
                let command = close.borrow_and_update().clone().expect("priority close");
                settle_preparation_close(writer, &id, &mut frames, command).await?;
                return Ok(None);
            }
        };
        Ok(Some((adapter, request, startup, claim, modes)))
    }
    .await;
    let (outcome, native_id, auth_source) = match prepared {
        Ok(Some((adapter, request, startup, claim, modes))) => {
            let (events_tx, mut events) = mpsc::channel(protocol::WRITER_QUEUE);
            let gate = Arc::new(Mutex::new(ProviderState {
                policy: request.approval_policy.clone(),
                provider: Some(id.provider),
                ledger: authority::Ledger::new(
                    id.provider,
                    request.child_requests,
                    request.approval_policy.is_some(),
                ),
                ..ProviderState::default()
            }));
            let mut transport = adapter.start(
                &request,
                ProviderEvents {
                    collect_usage: one_turn::collect_usage(),
                    #[cfg(test)]
                    test_hold: transport::TEST_APPROVAL_HOLD.try_with(Clone::clone).ok(),
                    claim: Arc::clone(&claim),
                    events: events_tx,
                    gate: gate.clone(),
                    approvals: Arc::new(Semaphore::new(protocol::WRITER_QUEUE + 1)),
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
            let (arm, deadlines) = watch::channel(None);
            let (elapsed, mut alarms) = mpsc::channel(1);
            let timer = tokio::spawn(run_timer(deadlines, elapsed));
            let mut session = Session::new(&id, writer, &request, &transport, gate, stop, startup);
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
            let drain_deadline = if outcome.is_ok() && !stop.is_set() {
                one_turn::codex_drain_deadline(now).unwrap_or(now + CLOSE_GRACE)
            } else {
                now + CLOSE_GRACE
            };
            one_turn::set_close_verdict_deadline(drain_deadline);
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
            session.end_turn(turn_outcome, Some(&pending_error), None);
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
            let cleanup = crate::process::settle_orphans(cleanup_deadline).await;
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
    if one_turn::complete(outcome.as_ref().err()) {
        return;
    }
    let status = match outcome.as_ref().err().map(|error| error.code) {
        None => "closed",
        Some("timeout") => "timed_out",
        Some("cancelled") => "cancelled",
        Some(_) => "failed",
    };
    let auth_source =
        crate::auth::result_source(auth_source, outcome.as_ref().err().map(|error| error.code));
    let mut result = json!({
        "session_ref": id.run_id, "provider": id.provider.name(), "status": status,
        "error": outcome.err().map(|error| error.to_json()), "native_session_id": native_id,
    });
    if let Some(source) = auth_source {
        result[crate::auth::AUTH_SOURCE] = json!(source);
    }
    writer.finish_session(result);
}

struct Command {
    id: String,
    result: OwnedSemaphorePermit,
}

fn write_command_result(
    writer: &Writer,
    id: &RunIdentity,
    command: &str,
    slot: Arc<OwnedSemaphorePermit>,
    error: Option<&Failure>,
) {
    writer.session_event(json!({
        "type":"session_event", "session_ref":id.run_id, "provider":id.provider.name(),
        "kind":"command_result", "turn_id":null,
        "data":{"command_id":command, "outcome":if error.is_some() {"rejected"} else {"accepted"},
            "error":error.map(Failure::to_json)}
    }), SessionCapacity::Command(slot));
}

async fn settle_preparation_close(
    writer: &Writer,
    id: &RunIdentity,
    frames: &mut mpsc::Receiver<Inbound>,
    command: String,
) -> Result<()> {
    let mut admitted = HashSet::new();
    admit_id(&mut admitted, &command, COMMAND_LIMIT)?;
    writer.admit_command(&command, true);
    write_command_result(writer, id, &command, writer.close_slot().into(), None);
    for _ in 0..frames.len() {
        match frames.try_recv() {
            Ok(Inbound::Command(command, frame)) => {
                admit_id(&mut admitted, &command, COMMAND_LIMIT)?;
                writer.admit_command(&command, false);
                let slot = writer
                    .command_slot()
                    .await
                    .ok_or_else(|| Failure::new("core_error", "The SDK output closed."))?;
                let error = if frame.is_empty() {
                    invalid()
                } else {
                    session_closing()
                };
                write_command_result(writer, id, &command, slot.into(), Some(&error));
            }
            // The marker represents dropped commands, not a malformed frame.
            Ok(Inbound::SessionOverflow) => break,
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

struct Turn {
    id: u64,
    terminal: OwnedSemaphorePermit,
    deadline: Option<Instant>,
    end: Option<(&'static str, Option<Failure>)>,
    provider_failure: Option<Failure>,
    usage_summary: Option<crate::run_usage::RunUsage>,
    next_mode: Option<&'static str>,
}

struct Interrupt {
    commands: Vec<Command>,
    deadline: Instant,
    sent: bool,
}

struct Session<'a> {
    id: &'a RunIdentity,
    writer: &'a Writer,
    control: mpsc::Sender<Control>,
    gate: Arc<Mutex<ProviderState>>,
    stop: &'a Stop,
    input_closing: bool,
    input_closed: bool,
    interrupt_ack: bool,
    buffered_at_drain: usize,
    staged_provider_event: Option<ProviderEvent>,
    #[cfg(debug_assertions)]
    plan_receipt_released: bool,
    #[cfg(test)]
    before_pump: Option<Box<dyn FnOnce()>>,
    #[cfg(test)]
    before_drain_wait: Option<Box<dyn FnOnce()>>,
    #[cfg(debug_assertions)]
    observations: watch::Sender<scripted::Observations>,
    request: &'a OpenSession,
    commands: HashSet<String>,
    pending_send: Option<(Command, String)>,
    pending_mode: Option<(Option<Command>, String)>,
    pending_title: Option<(Command, Option<String>)>,
    pending_title_slot: Option<OwnedSemaphorePermit>,
    title_control: TitleControl,
    permission_modes: &'static [&'static str],
    mode_changes_after: Option<u64>,
    turn: Option<Turn>,
    turn_count: u64,
    interrupt: Option<Interrupt>,
    /// The registry's state at the last read under the gate.
    agents_running: bool,
    /// Limit for a stopped sub-agent that no pending interrupt covers.
    agent_stop_by: Option<Instant>,
    native_id: Value,
    startup: Option<Instant>,
    startup_controls: HashMap<u64, Instant>,
    idle: Option<Instant>,
    closing: bool,
    approvals: Vec<approval::Pending>,
    approval_count: u64,
    approval_scope: u64,
    backlog: bool,
}

/// Name the sub-agent that an approval event belongs to.
fn name_agent(data: &mut Value, key: &approval::Key) {
    if let Some(owner) = &key.owner {
        data["agent_id"] = json!(owner.agent_id);
    }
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
    let (signal, stop) = crate::process::stop_channel();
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

impl<'a> Session<'a> {
    fn new(
        id: &'a RunIdentity,
        writer: &'a Writer,
        request: &'a OpenSession,
        transport: &Transport,
        gate: Arc<Mutex<ProviderState>>,
        stop: &'a Stop,
        startup: Instant,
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
            pending_send: one_turn::initial_send(writer),
            pending_mode: None,
            pending_title: None,
            pending_title_slot: None,
            title_control: transport.title_control,
            permission_modes: transport.permission_modes,
            mode_changes_after: None,
            turn: None,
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
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive(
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
                crate::hooks::pause_at("plan-accept-receipt").await;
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
            if self.closing && one_turn::configured_codex() {
                break;
            }
            #[cfg(debug_assertions)]
            if self.staged_provider_event.is_some() {
                continue;
            }
            let turn = self.turn.as_ref().and_then(|turn| turn.deadline);
            let interrupt = self.interrupt.as_ref().map(|pending| pending.deadline);
            let startup_reply = self.startup_controls.values().copied().min();
            let approval = self
                .approvals
                .iter()
                .filter(|pending| !pending.in_flight && pending.terminal.is_none())
                .filter_map(|pending| pending.deadline)
                .min();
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

    fn event_frame(&self, kind: &str, turn: Option<u64>, data: Value) -> Value {
        json!({
            "type": "session_event", "session_ref": self.id.run_id, "provider": self.id.provider.name(),
            "kind": kind, "turn_id": turn.map(|id| format!("t{id}")), "data": data,
        })
    }

    fn emit(&self, kind: &str, turn: Option<u64>, data: Value, capacity: SessionCapacity) -> bool {
        if one_turn::active() {
            return one_turn::event(self.writer, self.event_frame(kind, turn, data), capacity);
        }
        self.writer
            .session_event(self.event_frame(kind, turn, data), capacity)
    }

    fn result(&mut self, command: Command, error: Option<&Failure>) {
        self.result_with_title(command, error, None);
    }

    fn result_with_title(
        &mut self,
        command: Command,
        error: Option<&Failure>,
        title: Option<Value>,
    ) {
        let credit = Arc::new(command.result);
        if let Some(title) = title {
            let title_slot = self
                .pending_title_slot
                .take()
                .map(Arc::new)
                .unwrap_or_else(|| Arc::clone(&credit));
            self.emit(
                "title",
                None,
                title,
                SessionCapacity::ConfirmedTitle(title_slot),
            );
        }
        if one_turn::active() && command.id.is_empty() {
            return;
        }
        write_command_result(self.writer, self.id, &command.id, credit, error);
        #[cfg(debug_assertions)]
        self.observations.send_if_modified(|state| {
            state.record(&command.id, scripted::CommandMilestone::ResultQueued)
        });
    }

    fn command(
        &mut self,
        id: String,
        frame: Map<String, Value>,
        result: OwnedSemaphorePermit,
    ) -> Result<()> {
        if one_turn::active() && frame.get("type").and_then(Value::as_str) != Some("approval_reply")
        {
            return Err(invalid());
        }
        let command = Command { id, result };
        let priority = frame.get("x_priority").and_then(Value::as_bool) == Some(true);
        if let Err(failure) = admit_id(&mut self.commands, &command.id, COMMAND_LIMIT) {
            if failure.code == "command_limit" {
                self.writer.admit_command(&command.id, priority);
                self.result(command, Some(&failure));
            }
            return Err(failure);
        }
        self.writer.admit_command(&command.id, priority);
        #[cfg(debug_assertions)]
        self.observations.send_if_modified(|state| {
            state.record(&command.id, scripted::CommandMilestone::Admitted)
        });
        let Some(kind) = frame.get("type").and_then(Value::as_str) else {
            self.reset_idle();
            self.result(command, Some(&invalid()));
            return Ok(());
        };
        let mode = (kind == "set_mode").then(|| mode_request(&frame));
        let rejection = match kind {
            _ if self.closing => session_closing(),
            kind if self.request.ephemeral
                && crate::run_rules::PERSISTENT_SESSION_COMMANDS.contains(&kind) =>
            {
                unsupported()
            }
            "set_mode" if mode.as_ref().is_some_and(Result::is_err) => invalid(),
            "send" | "set_mode" if self.turn.is_some() || self.pending_send.is_some() => {
                Failure::new("turn_active", "A turn is already running.")
            }
            "send" => {
                let text = frame.get("text").and_then(Value::as_str).filter(|text| {
                    !text.is_empty() && text.len() <= TEXT_LIMIT && !text.contains('\0')
                });
                if let Some(text) = text {
                    self.pending_send = Some((command, text.to_owned()));
                    self.idle = None;
                    return Ok(());
                }
                invalid()
            }
            "close" => {
                self.writer
                    .discard_session_events_after(Instant::now() + CLOSE_GRACE);
                self.result(command, None);
                self.closing = true;
                return Ok(());
            }
            "interrupt" => {
                {
                    let mut state = self.gate.lock().unwrap();
                    if self.request.app_tools.is_some() && let Some(turn) = &self.turn {
                        state.stop_grants(turn.id);
                    }
                    // Executions reported after this command are stopped too.
                    state.revoke_agents();
                    self.agents_running = state.agents.busy();
                }
                return self.interrupt(Some(command));
            }
            "set_mode" => match mode.expect("set_mode").and_then(|(mode, acknowledged)| {
                if self.request.approval_policy.is_some()
                    && !crate::run_rules::POLICY_MODES.contains(&mode)
                {
                    return Err(Failure::new(
                        "unsupported_setting",
                        crate::run_rules::POLICY_ELEVATED,
                    ));
                }
                validate_mode(self.id.provider, mode, acknowledged)?;
                require_mode_mapping(mode, self.permission_modes)?;
                Ok(mode)
            }) {
                Err(error) => error,
                Ok(mode)
                    if self
                        .mode_changes_after
                        .is_some_and(|minimum| self.turn_count >= minimum)
                        && self.startup.is_none()
                        && self.pending_mode.is_none()
                        && self.pending_title.is_none() =>
                {
                    self.pending_mode = Some((Some(command), mode.to_owned()));
                    self.idle = None;
                    return Ok(());
                }
                Ok(_) => unsupported(),
            },
            "set_title" => match frame
                .get("title")
                .and_then(Value::as_str)
                .filter(|title| !title.trim().is_empty())
            {
                None => invalid(),
                Some(title)
                    if self.title_control != TitleControl::Unsupported
                        && self.startup.is_none()
                        && self.pending_mode.is_none()
                        && self.pending_title.is_none() =>
                {
                    if self.writer.event_credit_enabled() {
                        let Some(slot) = self.writer.title_slot() else {
                            self.result(command, Some(&event_backlog()));
                            return Ok(());
                        };
                        self.pending_title_slot = Some(slot);
                    }
                    self.pending_title = Some((command, Some(title.to_owned())));
                    self.idle = None;
                    return Ok(());
                }
                Some(_) => unsupported(),
            },
            "approval_reply" => return self.approval_reply(command, &frame),
            _ => unsupported(),
        };
        self.reset_idle();
        self.result(command, Some(&rejection));
        Ok(())
    }

    fn begin_turn(&mut self, permit: mpsc::Permit<'_, Control>, state: &mut ProviderState) {
        let (command, text) = self.pending_send.take().expect("send is pending");
        let Some(terminal) = self.writer.turn_slot() else {
            self.result(command, Some(&event_backlog()));
            self.reset_idle();
            return;
        };
        let id = self.turn_count + 1;
        state.ledger.turn_opened(id);
        let deadline = self.request.turn.map(|seconds| deadline_after(seconds, Instant::now()));
        if self.request.app_tools.is_some() {
            state.app_turn_deadline = deadline.map(|by| (id, by));
        }
        permit.send(Control::Send { turn: id, text });
        let command_id = command.id.clone();
        self.result(command, None);
        self.emit(
            "turn_started",
            Some(id),
            json!({"command_id": command_id}),
            SessionCapacity::TurnStart,
        );
        self.turn_count = id;
        self.turn = Some(Turn {
            id,
            terminal,
            deadline,
            end: None,
            provider_failure: None,
            usage_summary: None,
            next_mode: None,
        });
    }

    fn reset_idle(&mut self) {
        self.idle = (self.startup.is_none()
            && self.turn.is_none()
            && !self.agents_running
            && self.pending_mode.is_none()
            && self.pending_title.is_none()
            && !self.closing)
            .then(|| {
                self.request
                    .idle
                    .map(|seconds| deadline_after(seconds, Instant::now()))
            })
            .flatten();
    }

    fn reject_send(&mut self, error: &Failure) {
        if let Some((command, _)) = self.pending_send.take() {
            self.result(command, Some(error));
        }
    }

    /// Stop the whole tree: the running turn and every running sub-agent.
    fn interrupt(&mut self, command: Option<Command>) -> Result<()> {
        if let Some(turn) = self.turn.as_mut() {
            turn.deadline = None;
        } else {
            self.reject_send(&Failure::new(
                "cancelled",
                "The send was interrupted before dispatch.",
            ));
            if !self.agents_running {
                if let Some(command) = command {
                    self.result(command, None);
                }
                self.reset_idle();
                return Ok(());
            }
            self.idle = None;
        }
        if self.interrupt.is_none() {
            self.deny(
                if self.closing {
                    "draining"
                } else {
                    "turn_ended"
                },
                |_| true,
            );
            self.interrupt = Some(Interrupt {
                commands: Vec::new(),
                deadline: Instant::now() + CONTROL_TIMEOUT,
                sent: false,
            });
        }
        self.interrupt.as_mut().unwrap().commands.extend(command);
        Ok(())
    }

    async fn drain(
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
        let interrupt_close_on_stop = one_turn::configured_codex()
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
            let eof = self.turn.is_none() || self.interrupt_ack || Instant::now() >= close_input_by;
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
            if self.turn.as_ref().is_some_and(|turn| turn.end.is_none()) && self.interrupt.is_none()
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

    fn control_pending(&self) -> bool {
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
                self.approvals.is_empty() && !self.agents_running && self.interrupt.is_none()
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

    fn pump(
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
        // A start that still waits may belong to the stopped turn.
        let late = state.agents.unresolved && state.agents.stopped(state.ledger.latest());
        let supervised = self.interrupt.is_none() && !self.closing;
        let registry = (supervised && (state.agents.stopping() || late)).then(|| {
            self.agent_stop_by
                .unwrap_or_else(|| control_deadline(hook_label!("session-agent-stop")))
        });
        // The ledger's interrupts may have to wait; the limit counts from the send.
        let sent = state.ledger.interrupted_since().filter(|_| supervised);
        self.agent_stop_by =
            registry.or(sent.map(|at| at + control_timeout(hook_label!("session-agent-stop"))));
        let running = state.agents.busy() || state.ledger.running(now);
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
        let outcome = outcome.and(self.finish_turn());
        if outcome.is_err() && !self.closing {
            return outcome;
        }
        // A mode change restarts the CLI, so running sub-agents stop first.
        if self.pending_mode.is_some()
            && self.agents_running
            && self.interrupt.is_none()
            && !self.closing
        {
            self.interrupt(None)?;
        }
        if self.interrupt.is_some() {
            state.revoke_agents();
            if self.turn.is_none() && !self.agents_running {
                self.resolve_interrupt(None);
                self.reset_idle();
            }
        }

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
                if let Some(turn) = turn.filter(|_| self.request.app_tools.is_none()) {
                    state.stop_grants(turn);
                }
                interrupt.sent = true;
            } else if self.closing
                // Configured Codex needs the drain's verdict deadline before Close.
                && (!one_turn::configured_codex() || state.draining)
                && (eof || self.turn.is_none() || self.interrupt_ack)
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
                    self.begin_turn(permit, &mut state);
                }
            }
        }
        outcome
    }

    fn consume_provider_events(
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
                && crate::hooks::exit_gate_directory("plan-accept-receipt").is_some()
            {
                self.staged_provider_event = Some(event);
                break;
            }
            // A sub-agent's card that the adapter sent after the end of a turn
            // follows the report of that end.
            if !self.closing
                && self.interrupt.is_none()
                && matches!(&event, ProviderEvent::Approval(request) if request.key.detached())
            {
                outcome = outcome.and(self.finish_turn());
            }
            outcome = outcome.and(self.provider_event(event, stop));
            if outcome.is_err() && !self.closing {
                break;
            }
        }
        outcome
    }

    fn finish_provider(&mut self, events: &mut mpsc::Receiver<ProviderEvent>) -> Result<()> {
        // Once the adapter has stopped, this is the last chance to account
        // for its published receipts before declaring the remaining writes lost.
        let outcome = self.consume_provider_events(events, self.stop.reason());
        while !self.approvals.is_empty() {
            self.resolve_approval(0, approval::Outcome::Unwritable("draining"));
        }
        outcome.and(self.finish_turn())
    }

    fn provider_event(&mut self, event: ProviderEvent, stop: Option<StopReason>) -> Result<()> {
        let buffered = self.buffered_at_drain > 0;
        self.buffered_at_drain = self.buffered_at_drain.saturating_sub(1);
        match event {
            ProviderEvent::RunToolInventory(inventory) if one_turn::active() => {
                one_turn::tool_inventory(self.writer, inventory);
            }
            ProviderEvent::StartupControl { id, pending } if self.startup.is_some() => {
                if pending {
                    self.startup_controls
                        .entry(id)
                        .or_insert_with(|| Instant::now() + CONTROL_TIMEOUT);
                } else {
                    self.startup_controls.remove(&id);
                }
            }
            ProviderEvent::Ready(report, mode_changes_after)
                if self.startup.is_some() || self.closing =>
            {
                if self.closing {
                    return Ok(());
                }
                let expected = self
                    .pending_mode
                    .as_ref()
                    .map_or(&self.request.mode, |(_, mode)| mode);
                if report["approval_mode"] != *expected || report["cwd"] != self.request.cwd {
                    return Err(Failure::new(
                        "unsupported_setting",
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
            }
            ProviderEvent::Attested(report, mode_changes_after) => {
                self.native_id = report["native_session_id"].clone();
                if !self.closing {
                    self.mode_changes_after = mode_changes_after;
                    self.emit("session", None, report, SessionCapacity::Report);
                }
            }
            ProviderEvent::RunUsage(summary) if one_turn::active() => {
                one_turn::usage(self.writer, summary);
            }
            ProviderEvent::TurnUsage(id, usage) if self.is_active_turn(id) => {
                self.turn.as_mut().unwrap().usage_summary = usage;
            }
            ProviderEvent::LateUsage(id, data) if !self.closing && !one_turn::active() => {
                self.emit("usage", Some(id), data, SessionCapacity::Event);
            }
            ProviderEvent::Event(turn, kind, mut data) if self.is_active_turn(turn) => {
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
            ProviderEvent::SessionEvent(kind, _) if is_review_event(kind) => {}
            ProviderEvent::SessionEvent("title", data) => {
                self.emit("title", None, data, SessionCapacity::TitleUpdate);
            }
            ProviderEvent::SessionEvent(kind, data) => {
                if !self.emit(kind, None, data, SessionCapacity::Event) && self.turn.is_some() {
                    self.fail_turn_for_backlog()?;
                }
            }
            ProviderEvent::TitleResult(outcome) => {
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
            ProviderEvent::Finished(turn, outcome)
            | ProviderEvent::FinishedAfterInterrupt(turn, outcome)
                if self.is_active_turn(turn) =>
            {
                if matches!(event, ProviderEvent::FinishedAfterInterrupt(..)) {
                    self.interrupt_ack = true;
                    self.resolve_interrupt(None);
                }
                self.deny("turn_ended", |pending| !pending.request.key.detached());
                let (outcome, error) = if self.backlog {
                    ("failed", Some(event_backlog()))
                } else {
                    (
                        outcome,
                        (outcome == "failed")
                            .then(|| Failure::new("provider_error", "The turn failed.")),
                    )
                };
                self.turn.as_mut().unwrap().end = Some((outcome, error));
            }
            ProviderEvent::Interrupted(turn)
                if self.is_current(turn) && self.interrupt.as_ref().is_some_and(|it| it.sent) =>
            {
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
            ProviderEvent::InputClosed => self.input_closed = true,
            ProviderEvent::RunCloseConfirmed(at) => one_turn::record_close_verdict(at),
            // Drain keeps its earlier error when shutdown itself fails.
            ProviderEvent::RunCloseFailed(error) => return Err(error),
            ProviderEvent::Failed(error) => {
                one_turn::complete(Some(&error));
                // A native result may still arrive while the failed connection drains.
                if stop.is_none()
                    && let Some(turn) = &mut self.turn
                    && turn.end.is_none()
                {
                    turn.provider_failure.get_or_insert_with(|| error.clone());
                }
                return Err(error);
            }
            _ => {}
        }
        Ok(())
    }

    fn is_current(&self, id: u64) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.id == id)
    }

    fn is_active_turn(&self, id: u64) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|turn| turn.id == id && turn.end.is_none())
    }

    fn fail_turn_for_backlog(&mut self) -> Result<()> {
        self.backlog = self.turn.is_some();
        self.interrupt(None)
    }

    fn approval(&mut self, request: approval::Request) -> Result<()> {
        if let Some(index) = self
            .approvals
            .iter()
            .position(|old| old.request.key.same_native(&request.key))
        {
            self.resolve_approval(index, approval::Outcome::Replaced);
        }
        let turn = request.key.turn;
        let detached = request.key.detached();
        let mut pending = approval::Pending {
            visible: None,
            deadline: self
                .request
                .approval_timeout
                .map(|seconds| deadline_after(seconds, Instant::now())),
            terminal: None,
            answer: None,
            in_flight: false,
            request,
        };
        if self.closing
            || self.startup.is_some()
            || self.interrupt.is_some()
            || !detached && !self.is_active_turn(turn)
            || detached && self.pending_mode.is_some()
            || self
                .turn
                .as_ref()
                .is_some_and(|turn| turn.next_mode.is_some())
        {
            pending.request.discard_action();
            pending.terminal = Some(if self.closing {
                "draining"
            } else {
                "turn_ended"
            });
            self.approvals.push(pending);
            return Ok(());
        }
        let policy = self.request.approval_policy.as_deref();
        let configured_run = one_turn::active();
        if let Some(policy) = policy {
            pending.request.restrict_policy(policy);
        }
        if configured_run {
            one_turn::restrict_request(&mut pending.request);
        }
        // Without a public refusal choice, settle through the adapter's native denial.
        if (policy.is_some() || configured_run)
            && approval::offered_refusal(&pending.request.preview).is_none()
        {
            pending.terminal = Some("turn_ended");
            self.approvals.push(pending);
            return Ok(());
        }
        if let Err(error) = pending.request.normalize() {
            pending.terminal = Some("draining");
            self.approvals.push(pending);
            return Err(error);
        }
        self.approval_count += 1;
        let id = format!("a{:016x}-{}", self.approval_scope, self.approval_count);
        let mut frame = pending.request.preview.clone();
        frame.as_object_mut().unwrap().remove("_automatic_scope");
        frame["request_id"] = json!(id);
        name_agent(&mut frame, &pending.request.key);
        let frame = self.event_frame("approval_request", Some(turn), frame);
        if let Some(slot) = self.writer.approval_slot() {
            if self.writer.session_event(frame, SessionCapacity::Event) {
                pending.visible = Some((id, slot));
            }
        } else {
            self.writer.count_session_discard(&frame);
        }
        if pending.visible.is_none() {
            pending.terminal = Some("turn_ended");
            self.approvals.push(pending);
            return self.fail_turn_for_backlog();
        }
        self.approvals.push(pending);
        Ok(())
    }

    fn approval_reply(&mut self, command: Command, frame: &Map<String, Value>) -> Result<()> {
        let result = (|| {
            let id = approval::reply_id(frame)?;
            let index = self
                .approvals
                .iter()
                .position(|pending| {
                    pending.terminal.is_none()
                        && pending
                            .visible
                            .as_ref()
                            .is_some_and(|(issued, _)| issued == id)
                })
                .ok_or_else(|| approval::rejected("request_not_pending"))?;
            let reply = self.approvals[index].validate_reply(frame)?;
            if self
                .request
                .approval_policy
                .as_deref()
                .is_some_and(|policy| {
                    approval::policy_decision(policy, &self.approvals[index].request)
                        != Some(reply.decision.as_str())
                })
            {
                return Err(approval::rejected("decision_not_offered"));
            }
            if self.request.ephemeral && reply.plan_exit_mode().is_some() {
                return Err(unsupported());
            }
            Ok((index, reply))
        })();
        match result {
            Ok((index, reply)) => {
                self.approvals[index].terminal = Some("answered");
                self.approvals[index].answer = Some((command, Some(reply)));
            }
            Err(error) => self.result(command, Some(&error)),
        }
        Ok(())
    }

    fn settle_approvals(&mut self, close: &watch::Receiver<Option<String>>) {
        use approval::Outcome;
        let control = self.control.clone();
        let close_before_commit = close.borrow();
        self.stop.with_reason(|stop| {
            let mut index = 0;
            while let Some(pending) = self.approvals.get_mut(index) {
                if pending.in_flight {
                    index += 1;
                    continue;
                }
                let reason = match pending.terminal {
                    _ if self.closing || stop.is_some() || close_before_commit.is_some() => {
                        "draining"
                    }
                    _ if pending.deadline.is_some_and(|at| Instant::now() >= at) => "timed_out",
                    Some(reason) => reason,
                    None => {
                        index += 1;
                        continue;
                    }
                };
                if self.input_closed {
                    self.resolve_approval(index, Outcome::Unwritable(reason));
                    continue;
                }
                match control.try_reserve() {
                    Ok(permit) => {
                        let mut reply = if reason == "answered" {
                            pending
                                .answer
                                .as_mut()
                                .and_then(|(_, reply)| reply.take())
                                .expect("answer is queued once")
                        } else {
                            pending.request.denial()
                        };
                        reply.credit = pending.request.credit.take();
                        permit.send(Control::Approval(approval::Dispatch {
                            reply,
                            reason,
                            deadline: pending.deadline,
                        }));
                        pending.in_flight = true;
                        #[cfg(debug_assertions)]
                        if let Some((command, _)) = &pending.answer {
                            self.observations.send_if_modified(|state| {
                                state
                                    .record(&command.id, scripted::CommandMilestone::DispatchQueued)
                            });
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(())) => {
                        self.resolve_approval(index, Outcome::Unwritable(reason));
                        continue;
                    }
                    Err(mpsc::error::TrySendError::Full(())) => {}
                }
                index += 1;
            }
        });
    }

    fn resolve_approval(&mut self, index: usize, outcome: approval::Outcome) {
        use approval::Outcome;
        let pending = self.approvals.remove(index);
        if let Outcome::PlanAccepted(mode) = outcome
            && let Some(turn) = self
                .turn
                .as_mut()
                .filter(|turn| turn.id == pending.request.key.turn)
        {
            turn.next_mode = Some(mode);
            let deadline = Instant::now() + CONTROL_TIMEOUT;
            turn.deadline = Some(turn.deadline.map_or(deadline, |at| at.min(deadline)));
            self.deny("turn_ended", |_| true);
        }
        let (reason, decision, error) = match outcome {
            Outcome::PlanAccepted(_) => ("answered", Some("accept".into()), None),
            Outcome::Applied(reason, decision) => (
                reason,
                Some(decision),
                (reason != "answered").then(|| approval::rejected("request_not_pending")),
            ),
            Outcome::Gone | Outcome::Replaced => (
                "provider_withdrawn",
                None,
                Some(approval::rejected("request_not_pending")),
            ),
            Outcome::Unwritable(reason) => (
                if reason == "answered" {
                    "draining"
                } else {
                    reason
                },
                None,
                Some(provider_exit()),
            ),
        };
        if let Some((id, slot)) = pending.visible {
            let mut data = json!({"request_id": id, "reason": reason, "decision": decision});
            name_agent(&mut data, &pending.request.key);
            self.emit(
                "approval_resolved",
                Some(pending.request.key.turn),
                data,
                SessionCapacity::ApprovalEnd(slot),
            );
        }
        if let Some((command, _)) = pending.answer {
            self.result(command, error.as_ref());
        }
        // Cancel ends one Codex sub-agent. Claude's interrupt stops the whole tree.
        if decision.as_deref() == Some("cancel")
            && !cancels_one(Some(self.id.provider), &pending.request.key)
        {
            let _ = self.interrupt(None);
        }
    }

    fn deny(&mut self, reason: &'static str, when: impl Fn(&approval::Pending) -> bool) {
        for pending in &mut self.approvals {
            if when(pending) {
                pending.terminal = Some(reason);
            }
        }
    }

    fn finish_turn(&mut self) -> Result<()> {
        // A turn waits for its own requests, not for those of running sub-agents.
        if self.approvals.iter().all(|pending| pending.request.key.detached())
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

    fn resolve_interrupt(&mut self, error: Option<&Failure>) {
        // The stop stays pending, with its limit, until every sub-agent ended.
        if self.agents_running && !self.closing {
            return;
        }
        if let Some(interrupt) = self.interrupt.take() {
            for command in interrupt.commands {
                self.result(command, error);
            }
        }
    }

    fn end_turn(&mut self, outcome: &str, error: Option<&Failure>, next_mode: Option<&str>) {
        self.resolve_interrupt(error);
        self.backlog = false;
        if !self.closing {
            self.interrupt_ack = false;
        }
        if let Some(turn) = self.turn.take() {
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
            self.emit(
                "turn_finished",
                Some(turn.id),
                data,
                SessionCapacity::TurnEnd(turn.terminal),
            );
            #[cfg(debug_assertions)]
            self.observations
                .send_modify(|state| state.finished = turn.id);
        }
        if one_turn::active() {
            self.closing = true;
        }
        self.reset_idle();
    }
}

async fn receive(
    frames: &mut mpsc::Receiver<Inbound>,
    writer: &Writer,
) -> Result<(Option<Inbound>, OwnedSemaphorePermit)> {
    let slot = writer
        .command_slot()
        .await
        .ok_or_else(|| Failure::new("core_error", "The SDK output closed."))?;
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
    use crate::process::stop_channel;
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
                crate::protocol::parse_frame(text.as_bytes(), true)
            else {
                panic!("attributable request");
            };
            let parsed = OpenSession::parse(id.provider, frame);
            assert_eq!(parsed.is_ok(), accepted, "{field}");
        }
    }

    fn with_turn(
        test: impl FnOnce(
            Session<'_>,
            mpsc::Receiver<Control>,
            ProviderEvents,
            mpsc::Receiver<ProviderEvent>,
            crate::process::StopHandle,
        ),
    ) {
        with_policy_turn(None, test);
    }

    fn with_policy_turn(
        policy: Option<&str>,
        test: impl FnOnce(
            Session<'_>,
            mpsc::Receiver<Control>,
            ProviderEvents,
            mpsc::Receiver<ProviderEvent>,
            crate::process::StopHandle,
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
            crate::process::StopHandle,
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
            child_requests: agents::ChildRequests::Detached,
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
        );
        session.startup = None;
        provider.ledger(|ledger| ledger.turn_opened(1));
        session.turn = Some(Turn {
            id: 1,
            terminal: writer.turn_slot().unwrap(),
            deadline: None,
            end: None,
            provider_failure: None,
            usage_summary: None,
            next_mode: None,
        });
        test(session, controls, provider, rx, signal);
    }

    #[test]
    fn a_reported_sign_in_failure_revokes_the_source_before_it_is_consumed() {
        for (code, expected) in [
            ("provider_error", Some(crate::auth::AuthSource::Subscription)),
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
                    session.turn = None;
                    session.pending_send = Some((
                        Command {
                            id: "send".into(),
                            result: session.writer.command_slots_for_test(),
                        },
                        "first".into(),
                    ));
                    let control = session.control.clone();
                    session.begin_turn(control.try_reserve().unwrap(), &mut provider.gate.lock().unwrap());
                    assert!(provider.while_active(Some(1), || ()).is_some());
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
                    assert!(provider.while_active(Some(1), || ()).is_none());
                    assert!(provider.while_active(None, || ()).is_some());
                    assert!(matches!(controls.try_recv(), Ok(Control::Send { turn: 1, .. })));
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
            let summary = crate::run_usage::RunUsage {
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
            agents::ChildRequests::Named
        } else {
            agents::ChildRequests::Detached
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
        native.key.owner = detached.map(|detached| agents::Owner {
            agent_id: "child".into(),
            serial: 0,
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
            assert!(state.agents.enter("child", agents::Parent::Main, 1));
            state.agents.start("child", "one", 1);
            native.key.owner = state.agents.owner("child", true);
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
                        crate::run_rules::POLICY_ELEVATED
                    );
                    assert!(controls.try_recv().is_err());
                    assert!(!session.closing);
                });
            }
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

    fn request(name: &str) -> approval::Request {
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

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn fill_event_lane(session: &Session<'_>) {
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
                    fill_event_lane(&session);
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
            with_turn(|mut session, _controls, provider, mut events, _| {
                runtime().block_on(one_turn::selection_scope(Provider::Codex, async {
                    let (_frames, mut frames) = mpsc::channel(1);
                    let (_close, close) = watch::channel(None);
                    let until = Instant::now() - Duration::from_secs(1);
                    one_turn::set_close_verdict_deadline(until);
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
                    assert!(!one_turn::close_confirmed());
                    session.finish_provider(&mut events).unwrap();
                    assert_eq!(one_turn::close_confirmed(), offset == 0);
                }));
            });
        }
    }

    #[test]
    fn cancel_interrupts_every_close_mode_before_and_after_stdin_cutoff() {
        for mode in [None, Some(false), Some(true)] {
            for (input_closed, already_cancelled) in [(false, false), (true, false), (false, true)] {
                with_turn(|mut session, _controls, provider, mut events, stop| {
                    runtime().block_on(one_turn::selection_scope(Provider::Codex, async {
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
                    }));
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
                    fill_event_lane(&session);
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
