//! Configured one-turn driver, sharing interactive approval dispatch and native adapters.

use super::*;
use crate::wire::protocol::{RunEvent, RunFrame, RunResult};
use crate::providers::EventKind;
use crate::run::run_usage::UsageObservation;
use crate::screening::user_cli::screen::{self, Screen};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::path::PathBuf;

// A 120-second fixture deadline leaves headroom over the observed 71-second
// single test run under extreme Windows load.
#[cfg(test)]
const FIXTURE_BUDGET: Duration = Duration::from_secs(120);

/// Inputs supplied only by the typed `serve` fixture, never by wire fields or environment.
#[cfg(test)]
pub(crate) struct Fixture {
    pub home: PathBuf,
    pub environment: crate::system::platform::Environment,
    pub adapter: PathBuf,
    pub workspace_trusted: bool,
    pub managed: crate::providers::claude_session::configured::Sources,
}

tokio::task_local! {
    #[cfg(test)]
    pub(crate) static FIXTURE: Fixture;
    #[cfg(test)]
    pub(crate) static TEST_CLOSE_DIAGNOSTIC: bool;
}

static CLOSE_DIAGNOSTIC: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[cfg(all(debug_assertions, unix))]
pub(crate) fn enable_close_diagnostic(wrapped: bool) {
    let _ = CLOSE_DIAGNOSTIC.set(wrapped);
}

/// Which operation the session driver runs. Matched without a default arm, so
/// a chat cannot get the behaviour of a run by omission.
pub(crate) enum Mode<'a> {
    Chat,
    OneTurn(&'a mut State),
}

impl Mode<'_> {
    pub(super) fn one_turn(&self) -> Option<&State> {
        match self {
            Self::Chat => None,
            Self::OneTurn(state) => Some(state),
        }
    }

    pub(super) fn one_turn_mut(&mut self) -> Option<&mut State> {
        match self {
            Self::Chat => None,
            Self::OneTurn(state) => Some(state),
        }
    }

    /// Settings of a configured run that a chat does not have.
    pub(super) fn bind_environment(&self, mut request: OpenSession) -> OpenSession {
        if let Some(run) = self.one_turn() {
            request.environment = run.environment.clone().into_iter().collect();
        }
        request
    }

    /// Record a failure of a configured run, which holds its result until
    /// screening, stop and cleanup are done. False for a chat.
    pub(super) fn complete(&mut self, failure: Option<&Failure>) -> bool {
        let Some(run) = self.one_turn_mut() else {
            return false;
        };
        if let Some(failure) = failure {
            run.record_failure(failure);
        }
        true
    }

    pub(super) fn configured_codex(&self) -> bool {
        self.one_turn().is_some_and(State::is_codex)
    }

    pub(super) fn reborrow(&mut self) -> Mode<'_> {
        match self {
            Self::Chat => Mode::Chat,
            Self::OneTurn(state) => Mode::OneTurn(state),
        }
    }
}

/// What the configured Codex adapter takes with it when it is created.
#[derive(Default)]
pub(crate) struct CodexSettings {
    pub(crate) answer_deltas: bool,
    pub(crate) family: Option<FamilySelection>,
    /// Screened ordinary sources, rechecked immediately before the spawn.
    pub(crate) screen: Option<Arc<Screen>>,
    pub(crate) close_diagnostic: Option<bool>,
}

/// The state of one configured run. Only the session driver changes it; the
/// adapters get copies of its settings when they are created.
pub(crate) struct State {
    provider: Provider,
    answer_deltas: bool,
    collect_usage: bool,
    native_adapter: bool,
    auth_source: Option<crate::account::auth::AuthSource>,
    inventory_events: bool,
    tool_inventory: Option<crate::rules::tool_inventory::ToolInventory>,
    usage: Option<UsageObservation>,
    prompt: Option<String>,
    deadline: Instant,
    screen: Option<Arc<Screen>>,
    text: String,
    model: Option<String>,
    family: Option<FamilySelection>,
    bytes: usize,
    completed: bool,
    /// What the scripted child reads when its adapter finishes.
    #[cfg(test)]
    child_completed: Arc<AtomicBool>,
    close_verdict_by: Option<Instant>,
    close_confirmed: bool,
    interrupted: bool,
    failure: Option<Failure>,
    environment: crate::system::platform::Environment,
    policy: Option<crate::providers::claude_session::configured::Policy>,
}

impl State {
    /// Driver tests run a configured session without the screening around it.
    #[cfg(test)]
    pub(super) fn for_test(provider: Provider) -> Self {
        Self::new(provider, None, Instant::now() + FIXTURE_BUDGET)
    }

    pub(super) fn is_codex(&self) -> bool {
        self.provider == Provider::Codex
    }

    #[cfg(test)]
    pub(super) fn failure_code(&self) -> Option<&'static str> {
        self.failure.as_ref().map(|failure| failure.code)
    }

    pub(super) fn collect_usage(&self) -> bool {
        self.collect_usage
    }

    pub(super) fn claude_policy(&self) -> Option<crate::providers::claude_session::configured::Policy> {
        self.policy.clone()
    }

    pub(super) fn codex_settings(&self) -> CodexSettings {
        CodexSettings {
            answer_deltas: self.answer_deltas,
            family: self.family.clone(),
            screen: self.screen.clone(),
            close_diagnostic: self.close_diagnostic(),
        }
    }

    /// Record that this run uses a native subscription-admitting adapter.
    pub(super) fn native_adapter_selected(&mut self) {
        self.native_adapter = true;
    }

    pub(super) fn close_diagnostic(&self) -> Option<bool> {
        if !self.is_codex() {
            return None;
        }
        #[cfg(test)]
        if let Ok(wrapped) = TEST_CLOSE_DIAGNOSTIC.try_with(|wrapped| *wrapped) {
            return Some(wrapped);
        }
        CLOSE_DIAGNOSTIC.get().copied()
    }

    pub(super) fn set_close_verdict_deadline(&mut self, until: Instant) {
        self.close_verdict_by = Some(until);
    }

    #[cfg(test)]
    pub(super) fn close_confirmed(&self) -> bool {
        self.close_confirmed
    }

    pub(super) fn codex_drain_deadline(&self, now: Instant) -> Option<Instant> {
        if !self.is_codex() {
            return None;
        }
        if self.close_diagnostic().is_none() {
            // Leave the run deadline to the enclosing cancellation guard.
            return Some(now + crate::system::process::CODEX_ONE_TURN_CLOSE + CLOSE_GRACE);
        }
        // Let the worker publish its verdict before the session's drain ends.
        Some((now + crate::system::process::CODEX_CLOSE_OBSERVATION + CLOSE_GRACE).min(self.deadline))
    }

    pub(super) fn initial_send(&mut self, writer: &Writer) -> Option<(Command, String)> {
        self.prompt.take().map(|text| {
            (
                Command {
                    // Empty IDs cannot arrive over the wire, so callers cannot lose a receipt.
                    id: String::new(),
                    result: writer.reserve_command_slot(),
                },
                text,
            )
        })
    }

    /// What only a configured run keeps of the provider events. Native readings
    /// are retained even when presentation frames overflow.
    pub(super) fn observe(&mut self, writer: &Writer, event: ProviderEvent) {
        match event {
            ProviderEvent::RunToolInventory(inventory) => {
                if self.inventory_events && self.tool_inventory.as_ref() != Some(&inventory) {
                    writer.event(RunEvent::ToolInventory(inventory.clone()));
                }
                self.tool_inventory = Some(inventory);
            }
            ProviderEvent::RunUsage(observation) => {
                if self.collect_usage
                    && self.usage.replace(observation).map(|previous| previous.current)
                        != Some(observation.current)
                {
                    writer.event(RunEvent::Usage(observation.current));
                }
            }
            ProviderEvent::RunCloseConfirmed(observed) => {
                self.close_confirmed |= self.close_verdict_by.is_some_and(|until| observed <= until);
            }
            _ => {}
        }
    }

    pub(super) fn event(&mut self, writer: &Writer, frame: Value, capacity: SessionCapacity) -> bool {
        match frame["kind"].as_str() {
            Some("session") => {
                self.model = frame["data"]["model"].as_str().map(str::to_owned);
                // Native readiness follows Codex account/read or the Claude
                // scoped status check and the provider's no-key init attestation.
                if self.native_adapter
                    && self.failure.is_none()
                    && frame["data"]["state"] == "attested"
                {
                    self.auth_source = Some(crate::account::auth::AuthSource::Subscription);
                }
            }
            Some("turn_started") => writer.event(RunEvent::Plain(EventKind::Started, None)),
            Some(kind @ ("answer_snapshot" | "answer_delta")) => {
                let Some(text) = frame["data"]["text"].as_str() else {
                    return false;
                };
                let final_answer = kind == "answer_snapshot" && frame["data"]["final"] == true;
                let limit = crate::run::operation::MAX_ANSWER_BYTES;
                // A final reconciliation replaces streamed previews, which have their own budget.
                let remaining = if final_answer {
                    limit
                } else {
                    limit - self.bytes
                };
                if let Err(failure) = crate::run::operation::check_answer_bytes(text.len(), remaining) {
                    self.record_failure(&failure);
                    return false;
                }
                if !final_answer {
                    self.bytes += text.len();
                }
                // Snapshots are authoritative; forward only native deltas explicitly requested.
                if kind == "answer_snapshot" {
                    self.text = text.to_owned();
                    writer.event(RunEvent::Plain(
                        EventKind::AnswerSnapshot,
                        Some(text.to_owned()),
                    ));
                } else if self.answer_deltas {
                    return writer.session_event(json!({
                        "type":"event", "run_id":frame["session_ref"], "provider":frame["provider"],
                        "kind":"answer_delta", "text":text,
                    }), SessionCapacity::Event);
                }
            }
            Some("turn_finished") => {
                self.completed = frame["data"]["outcome"] == "completed";
                #[cfg(test)]
                self.child_completed.store(self.completed, Ordering::Relaxed);
                self.interrupted = frame["data"]["outcome"] == "interrupted";
            }
            Some("approval_request" | "approval_resolved") => {
                // Reuse the session writer's protected permits and A1 receipts.
                return writer.session_event(frame, capacity);
            }
            _ => {}
        }
        true
    }

    pub(super) fn record_failure(&mut self, failure: &Failure) {
        if crate::account::auth::invalidates_source(failure.code) {
            self.auth_source = None;
        }
        self.failure.get_or_insert_with(|| failure.clone());
    }

    fn new(provider: Provider, prompt: Option<String>, deadline: Instant) -> Self {
        Self {
            provider,
            answer_deltas: false,
            collect_usage: false,
            native_adapter: false,
            auth_source: None,
            inventory_events: false,
            tool_inventory: None,
            usage: None,
            prompt,
            deadline,
            screen: None,
            text: String::new(),
            model: None,
            family: None,
            bytes: 0,
            completed: false,
            #[cfg(test)]
            child_completed: Arc::default(),
            close_verdict_by: None,
            close_confirmed: false,
            interrupted: false,
            failure: None,
            policy: None,
            environment: crate::system::platform::Environment::default(),
        }
    }
}

pub(crate) fn fixture_enabled() -> bool {
    #[cfg(test)]
    if FIXTURE.try_with(|_| ()).is_ok() {
        return true;
    }
    false
}
#[derive(Clone)]
pub(crate) struct FamilySelection {
    pub(crate) name: String,
    pub(crate) resolved: Arc<std::sync::OnceLock<String>>,
}

impl FamilySelection {
    pub(crate) fn new(name: String) -> Self {
        Self { name, resolved: Arc::default() }
    }
}

/// A scripted fixture path keeps the scripted adapter; an empty path selects the
/// Claude configured adapter. Codex always uses its configured App Server adapter.
#[cfg(test)]
pub(super) fn adapter_path(provider: Provider) -> Option<PathBuf> {
    (provider != Provider::Codex)
        .then(|| FIXTURE.with(|fixture| fixture.adapter.clone()))
        .filter(|p| !p.as_os_str().is_empty())
}
fn scripted_adapter(_provider: Provider) -> bool {
    #[cfg(test)]
    if adapter_path(_provider).is_some() {
        return true;
    }
    false
}

/// Keep manual choices for complete previews and remove grants lasting beyond this turn.
pub(super) fn restrict_request(request: &mut approval::Request) {
    let action = &request.preview["action"];
    // Automatic policies enforce their stricter scope separately from manual consent.
    let refusal_only = request.preview["preview_complete"] != true
        || request.preview["kind"] == "plan_exit"
        || !action["grant_root"].is_null()
        || !action["network"].is_null();
    if let Some(decisions) = request.preview["decisions"].as_array_mut() {
        decisions.retain(|decision| {
            matches!(decision.as_str(), Some("deny" | "decline" | "cancel"))
                || (!refusal_only
                    && !matches!(
                        decision.as_str(),
                        Some("allow_for_session" | "accept_for_session")
                    ))
        });
    }
}

/// Capture owned child inputs before the scripted adapter starts its task.
#[cfg(test)]
pub(super) struct Child {
    spec: crate::system::process::Spec,
    deadline: Instant,
    screen: Arc<Screen>,
    environment: crate::system::platform::Environment,
    pub(super) completed: Arc<AtomicBool>,
}

/// What the scripted adapter keeps of its configured run.
#[cfg(test)]
#[derive(Clone)]
pub(super) struct ChildInputs {
    deadline: Instant,
    screen: Option<Arc<Screen>>,
    completed: Arc<AtomicBool>,
}

#[cfg(test)]
impl State {
    pub(super) fn child_inputs(&self) -> ChildInputs {
        ChildInputs {
            deadline: self.deadline,
            screen: self.screen.clone(),
            completed: self.child_completed.clone(),
        }
    }
}

#[cfg(test)]
pub(super) fn child_spec(run: ChildInputs, request: &OpenSession) -> Option<Child> {
    let mut argv: Vec<OsString> = request
        .executable
        .as_ref()?
        .iter()
        .map(OsString::from)
        .collect();
    argv.push("exec".into());
    Some(Child {
        spec: crate::system::process::Spec {
            argv,
            cwd: PathBuf::from(&request.cwd),
            env: request.environment.clone(),
            label: "configured",
        },
        deadline: run.deadline,
        screen: run.screen?,
        environment: request.environment.iter().cloned().collect(),
        completed: run.completed,
    })
}

/// Retain the native task beyond scripted-reader teardown.
#[derive(Clone)]
#[cfg(test)]
pub(super) struct Native {
    task: Arc<Mutex<Option<JoinHandle<Result<()>>>>>,
    cancel: crate::system::process::StopHandle,
    stop: Stop,
}
#[cfg(test)]
impl Native {
    pub fn new() -> Self {
        let (cancel, stop) = crate::system::process::stop_channel();
        Self {
            task: Arc::new(Mutex::new(None)),
            cancel,
            stop,
        }
    }
    pub fn start(&self, child: Child, text: String, events: &ProviderEvents) {
        let stop = self.stop.clone();
        let outer = events.stop.clone();
        let cancel = self.cancel.clone();
        let failures = events.events.clone();
        let gate = events.gate.clone();
        *self.task.lock().unwrap() = Some(tokio::spawn(async move {
            let run = native_child(child, &stop, &text);
            tokio::pin!(run);
            let result = tokio::select! {
                biased;
                () = outer.wait() => { cancel.request(StopReason::Cancel); run.await },
                result = &mut run => result,
            };
            if let Err(failure) = &result {
                gate.lock().unwrap().stop_grants(u64::MAX);
                if failure.code != "cancelled" {
                    let _ = failures.try_send(ProviderEvent::Failed(failure.clone()));
                }
            }
            result
        }));
    }
    pub fn interrupt(&self) {
        self.cancel.request(StopReason::Cancel);
    }
    pub async fn finish(&self, completed: &AtomicBool) -> Result<()> {
        if !completed.load(Ordering::Relaxed) {
            self.interrupt();
        }
        let task = self.task.lock().unwrap().take();
        match task {
            Some(task) => task
                .await
                .map_err(|_| Failure::protocol("The native fixture task failed."))?,
            None => Ok(()),
        }
    }
}

/// Poll a fixture condition without adding CPU load while a child is scheduled.
#[cfg(test)]
pub(super) async fn poll_fixture<T>(mut poll: impl FnMut() -> Option<T>) -> Result<T> {
    tokio::time::timeout(FIXTURE_BUDGET, async {
        loop {
            if let Some(value) = poll() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| Failure::timeout())
}

/// Await a fixture-owned file barrier within the same finite test budget.
#[cfg(test)]
pub(super) async fn wait_file(path: &Path) -> Result<()> {
    poll_fixture(|| path.exists().then_some(())).await
}

/// The shared fake runner feeds exactly one prompt and retains the actual child exit.
#[cfg(test)]
pub(super) async fn native_child(child: Child, stop: &Stop, text: &str) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    child.screen.check_async(child.environment).await?;
    if stop.is_set() {
        return Err(cancelled());
    }
    let Child { spec, deadline, .. } = child;
    crate::system::process::CHECK_RUN_ARGUMENTS
        .scope(
            (),
            crate::system::process::with_one_turn_child(
                spec,
                stop,
                deadline,
                |mut input, output| async move {
                    input.write_all(text.as_bytes()).await?;
                    input.shutdown().await?;
                    drop(input);
                    let mut output = BufReader::new(output);
                    loop {
                        let mut record = Vec::new();
                        (&mut output)
                            .take((TEXT_LIMIT + 1) as u64)
                            .read_until(b'\n', &mut record)
                            .await?;
                        if record.len() > TEXT_LIMIT {
                            return Err(Failure::protocol(
                                "The CLI exceeded the 1 MiB native record limit.",
                            )
                            .into());
                        }
                        if record.is_empty() {
                            break;
                        }
                        if record.last() != Some(&b'\n') {
                            return Err(Failure::protocol(
                                "The CLI ended with an unterminated record.",
                            )
                            .into());
                        }
                    }
                    Ok(())
                },
            ),
        )
        .await
        .map_err(crate::base::failure::Error::into_failure)
}

fn configured_run_environment(
    source: &crate::system::platform::Environment,
    provider: Provider,
) -> Result<crate::system::platform::Environment> {
    let mut environment = crate::account::auth::configured_environment(source)?;
    if provider == Provider::Claude {
        for name in ["ANTHROPIC_CONFIG_DIR", "ANTHROPIC_PROFILE"] {
            if let Some(value) = source.get(std::ffi::OsStr::new(name)) {
                environment.insert(name.into(), value.clone());
            }
        }
    }
    Ok(environment)
}

type Screened = (Screen, crate::system::platform::Environment, Option<Option<String>>);

/// Screen a configured run. A Claude effort limit that depends on a short name
/// reads the CLI's model list once and screens again; a list that cannot be read
/// leaves the refusal.
async fn screened(request: &RunFrame, stop: &Stop, deadline: Instant) -> Result<Screened> {
    let names = screen::claude::ShortNames::default();
    let refusal = match screen(request, &names, deadline) {
        Err(refusal) if names.wanted() => refusal,
        result => return result,
    };
    let (environment, ..) = places(request.provider)?;
    let executable = request.executable.as_deref();
    match crate::providers::claude_session::configured::short_names(executable, &environment, stop, deadline).await {
        Ok(names) => screen(request, &names, deadline),
        Err(error) if matches!(error.code(), Some("cancelled" | "timeout")) => Err(error.into_failure()),
        Err(_) => Err(refusal),
    }
}

/// The environment, home folder and Codex system folder to screen. Fixtures
/// isolate the system root under home.
fn places(provider: Provider) -> Result<(crate::system::platform::Environment, std::path::PathBuf, Option<std::path::PathBuf>)> {
    let environment =
        configured_run_environment(&crate::system::platform::environment(), provider)?;
    let home = crate::system::platform::home_directory().ok_or_else(invalid)?;
    // Only a Codex run has a system folder to screen, so only it can fail to find one.
    let system: Option<std::path::PathBuf> = None;
    #[cfg(test)]
    let (environment, home, system) = FIXTURE
        .try_with(|f| (f.environment.clone(), f.home.clone(), Some(f.home.join("system"))))
        .unwrap_or((environment, home, system));
    Ok((environment, home, system))
}

/// The single screening seam for configured runs, before any provider help,
/// account or inference child.
fn screen(request: &RunFrame, names: &screen::claude::ShortNames, deadline: Instant) -> Result<Screened> {
    let (environment, home, system) = places(request.provider)?;
    let mut selected = {
        match request.provider {
            Provider::Claude => screen::claude::discover(
                Path::new(&request.cwd),
                &home,
                environment.clone(),
                request.selection.model.as_deref(),
                request.selection.effort.as_deref(),
                names,
                deadline,
            )?,
            Provider::Codex => screen::codex::discover(
                Path::new(&request.cwd),
                &home,
                &match system {
                    Some(fixture) => fixture,
                    None => screen::codex::system_root(crate::run::operation::check_platform()?)?,
                },
                environment.clone(),
                screen::codex::Selection {
                    model: request.selection.model.as_deref(),
                },
                deadline,
            )?,
        }
    };
    // The managed-model guard belongs to the Claude configured adapter only.
    let policy = if request.provider == Provider::Claude && !scripted_adapter(request.provider) {
        let sources = crate::providers::claude_session::configured::Sources::default();
        #[cfg(test)]
        let sources = FIXTURE.try_with(|f| f.managed.clone()).unwrap_or(sources);
        Some(crate::providers::claude_session::configured::Policy::resolve(&mut selected, &sources, &request.selection, &environment, names)?)
    } else { None };
    Ok((selected, environment, policy))
}



/// Why the run failed, in the order of the checks. None when it succeeded.
fn final_failure(
    stop: &Stop,
    execution: std::result::Result<(), Failure>,
    state: &mut State,
    diagnostic: bool,
) -> Option<Failure> {
    if stop.reason() == Some(StopReason::Invalid) {
        Some(invalid())
    } else if stop.is_set() {
        Some(cancelled())
    } else {
        execution.err().or_else(|| state.failure.take()).or_else(|| {
            if state.interrupted {
                Some(cancelled())
            } else if !state.completed {
                Some(Failure::protocol("The CLI ended without a completed turn."))
            } else if state.provider == Provider::Codex && !state.close_confirmed {
                Some(Failure::protocol("Codex did not confirm a clean configured close."))
            } else if state.provider == Provider::Codex && diagnostic {
                Some(Failure::protocol("The Codex close diagnostic finished. See core stderr for timing."))
            } else {
                None
            }
        })
    }
}

/// The result frame of a finished run.
/// It only takes from `request` and `state`: what they still hold, the screening
/// sources included, is released by the caller after the result is published.
fn run_result(request: &mut RunFrame, state: &mut State, failure: Option<Failure>) -> RunResult {
    let usage_summary = state.usage.take().and_then(|usage| {
        if failure.is_some() { usage.on_failure } else { usage.current }.known()
    });
    RunResult {
        run_id: std::mem::take(&mut request.run_id), provider: request.provider.name(),
        status: match failure.as_ref().map(|f| f.code) { None => "succeeded", Some("timeout") => "timed_out", Some("cancelled") => "cancelled", _ => "failed" },
        text: failure.is_none().then(|| std::mem::take(&mut state.text)),
        error: failure.map(|f| {
            if f.code == "limit_unsupported" || crate::rules::model_catalog::is_error(f.code) {
                return f.to_json();
            }
            let mut error = json!({"code": f.code, "message": f.message});
            if request.provider == Provider::Codex
                && f.code == "unsupported_setting"
                && f.reason() == Some("workspace_untrusted")
            {
                error["reason"] = json!("workspace_untrusted");
            }
            error
        }), native_session_id: None,
        actual_model: state.model.take(), usage: None,
        resolved_model: request.selection.model.take().or_else(|| {
            state.family.as_ref()?.resolved.get().cloned()
        }),
        usage_summary,
        auth_source: state.auth_source,
        tool_inventory: state.tool_inventory.take().filter(|_| request.inventory_events),
        structured_output: None,
        artifacts: Vec::new(),
        partial_text: None,
        usage_readings: Vec::new(),
        image_cleanup_error: None,
    }
}

pub(crate) async fn run(
    mut request: RunFrame,
    writer: &Writer,
    frames: mpsc::Receiver<Inbound>,
    close: watch::Receiver<Option<String>>,
    stop: &Stop,
    start: Instant,
) {
    let deadline = deadline_after(request.deadline_seconds, start);
    let mut state = State::new(request.provider, Some(request.prompt.clone()), deadline);
    let diagnostic = state.close_diagnostic().is_some();
    let execution = async {
        crate::system::process::check_deadline(deadline)?;
        if stop.is_set() { return Err(cancelled()); }
        let consent = request.workspace_trusted;
        #[cfg(test)]
        let consent = FIXTURE.try_with(|fixture| fixture.workspace_trusted).unwrap_or(consent);
        if let Some(failure) = &request.selector_failure
            && (request.max_turns.is_none() || failure.code != "unsupported_setting")
        {
            return Err((**failure).clone());
        }
        if request.max_turns.is_some() {
            return Err(crate::rules::turn_limit::unsupported("Configured runs cannot enforce max_turns."));
        }
        let route = crate::providers::RunLaunch::select(&request, consent)?;
        if !crate::rules::evidence::configured(request.provider, crate::run::operation::check_platform()?) {
            return Err(Failure::unsupported(crate::rules::evidence::CONFIGURED_UNAVAILABLE));
        }
        if !matches!(route, crate::providers::RunLaunch::Configured) { return Err(invalid()); }
        if request.prompt.len() > TEXT_LIMIT || request.prompt.trim().is_empty() || request.prompt.contains('\0') {
            return Err(Failure::invalid_request("Supply a nonempty prompt within the 1 MiB limit without NUL characters."));
        }
        crate::run::operation::check_executable(request.executable.as_deref())?;
        // This happens before adapter preparation, including help/version and account probes.
        let (screen, environment, policy) = screened(&request, stop, deadline).await?;
        screen.check_async(environment.clone()).await?;
        let screen = Arc::new(screen);
        #[cfg(test)]
        let _ = crate::run_test_hooks::SCREENED.try_with(|probe| *probe.screen.borrow_mut() = Arc::downgrade(&screen));
        state.family = request.model_family.clone().map(FamilySelection::new);
        state.answer_deltas = request.answer_deltas;
        state.collect_usage = request.run_usage;
        state.inventory_events = request.inventory_events;
        state.environment = environment.clone();
        state.screen = Some(screen.clone());
        state.policy = policy.map(|model| crate::providers::claude_session::configured::Policy::new(model, screen.clone(), &environment));
        let id = RunIdentity { run_id: request.run_id.clone(), provider: request.provider };
        let mut frame = json!({
            "permissions":"user_cli", "workspace_trusted":true, "approval_mode":"ask",
            "cwd":request.cwd, "session":"ephemeral",
            "startup_timeout_seconds":request.deadline_seconds,
            "approval_timeout_seconds":request.approval_timeout_seconds.unwrap_or(CONTROL_TIMEOUT.as_secs_f64()).min(request.deadline_seconds),
        }).as_object().unwrap().clone();
        if let Some(policy) = &request.approval_policy { frame.insert("approval_policy".into(), json!(policy)); }
        frame.insert(approval::POLICY_DECISION.into(), json!(request.policy_decision));
        if let Some(argv) = &request.executable { frame.insert("executable".into(), json!(argv)); }
        if let Some(model) = &request.selection.model { frame.insert("model".into(), json!(model)); }
        if let Some(effort) = &request.selection.effort { frame.insert("effort".into(), json!(effort)); }
        let (cancel, local_stop) = crate::system::process::stop_channel();
        // Keep the session driver's large parser future off the caller's stack.
        let operation = Box::pin(crate::system::process::CHILD_ENVIRONMENT.scope(environment.clone().into_iter().collect(), super::run(id, Some(frame), writer, frames, close, &local_stop, start, Mode::OneTurn(&mut state))));
        tokio::pin!(operation);
        let failure = tokio::select! {
            biased;
            () = stop.wait() => Some(if stop.reason() == Some(StopReason::Invalid) { invalid() } else { cancelled() }),
            () = sleep_until(deadline) => Some(Failure::timeout()),
            failure = screen.watch(|| environment.clone()) => Some(failure),
            () = &mut operation => None,
        };
        if let Some(failure) = failure {
            cancel.request(StopReason::Cancel);
            operation.await;
            return Err(failure);
        }
        screen.check_async(environment).await?;
        Ok(())
    }.await;
    let cleanup = crate::system::process::settle_orphans(deadline).await;
    let execution = execution.and(cleanup);
    let failure = final_failure(stop, execution, &mut state, diagnostic);
    writer.finish_run(run_result(&mut request, &mut state, failure));
}

#[cfg(test)]
mod tests;
