//! Claude Code's persistent stream-json adapter.

pub(crate) mod app_tools;
pub(crate) mod guarded;
pub(crate) mod images;
pub(crate) mod codec;
pub(crate) mod configured;
mod events;
mod file_scope;
mod handoff;
mod replay;

use super::{Launch, Provider, is_session_id, missing_session_failure, recognized_error};
use crate::system::claims::Store;
use crate::base::failure::{Error, Failure, Result};
use crate::run::operation::{Floor, check_executable, check_platform, find_installation_for};
use crate::system::process::{self, ChildOutput, Spec, Stop};
use crate::wire::protocol::ModelSelection;
use crate::session::approval::Owner;
use crate::session::authority::{Asker, ChildRequests};

mod agents;
use crate::session::{
    control_deadline,
    Adapter, CONTROL_QUEUE, CONTROL_TIMEOUT, Control, OpenSession, ProviderEvent, ProviderEvents,
    Replacement, TitleControl, Transport, transport,
};
use codec::Approval;
use super::session_events::PromptIds;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Poll, ready};
use tokio::io::BufReader;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until, timeout_at};

const STORE_FAILURE: &str = "The Claude session store lookup failed.";
const RENAME_NOTICE_IDS: usize = 4096;
const AUTO_REVIEW: &str = "auto_review";
const FULL_ACCESS: &str = "full_access";
const OPT_IN_MODES: &[&str] = &[AUTO_REVIEW, FULL_ACCESS];

fn native_mode(mode: &str) -> &str {
    match mode {
        "ask" => "manual",
        "accept_edits" => "acceptEdits",
        "plan" => "plan",
        AUTO_REVIEW => "auto",
        FULL_ACCESS => "bypassPermissions",
        _ => unreachable!("session validates approval modes"),
    }
}

fn check_mode(requested: &str, effective: &Value) -> Result<()> {
    if effective == native_mode(requested) || (requested == "ask" && effective == "default") {
        return Ok(());
    }
    Err(Failure::new(
        "unsupported_setting",
        "Claude reported a different permission mode.",
    )
    .into())
}

/// The recorded Claude support decision used before probing or opening a session.
pub(crate) fn supported(provider: Provider) -> bool {
    provider == Provider::Claude
        && crate::rules::evidence::supports(provider, crate::rules::evidence::INTERACTIVE)
}

/// Visible options for open and reopen, shared by inventory and launch.
pub(crate) fn requirements() -> Launch {
    requirements_for(false, false)
}

/// Derive capability requirements from the same builder as the real launch.
pub(crate) fn requirements_for(ephemeral: bool, title: bool) -> Launch {
    let selection = ModelSelection {
        model: Some(String::new()),
        effort: Some(String::new()),
    };
    launch("ask", &selection, Some(""), title.then_some(""), ephemeral)
}

/// Required flags for one configured turn, without unrelated chat controls.
pub(crate) fn configured_requirements() -> Launch {
    configured_overlay(launch(
        "ask",
        &ModelSelection {
            model: Some(String::new()),
            effort: Some(String::new()),
        },
        None,
        None,
        true,
    ))
}

/// Keep configured-run lifecycle and main-model selection independent of preferences.
fn configured_overlay(mut launch: Launch) -> Launch {
    launch.args.extend([
        "--settings".to_owned(),
        serde_json::json!({
            "env":{"CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS":"0"},
            "switchModelsOnFlag":false
        })
        .to_string(),
    ]);
    launch
}

fn launch(
    mode: &str,
    selection: &ModelSelection,
    resume: Option<&str>,
    title: Option<&str>,
    ephemeral: bool,
) -> Launch {
    let mut args = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--permission-prompts",
        "host",
        "--permission-mode",
        native_mode(mode),
    ]
    .map(str::to_owned)
    .to_vec();
    if ephemeral {
        args.push("--no-session-persistence".into());
    }
    for (flag, value) in [
        ("--model", selection.model.as_deref()),
        ("--effort", selection.effort.as_deref()),
        ("--resume", resume),
        ("--name", title),
    ] {
        if let Some(value) = value {
            args.extend([flag.to_owned(), value.to_owned()]);
        }
    }
    Launch::new(&[], args)
}

struct Claude {
    executable: Vec<OsString>,
    store: Store,
    /// The managed-model guard of a configured run.
    policy: Option<configured::Policy>,
}

pub(crate) async fn prepare(
    request: &OpenSession,
    policy: Option<configured::Policy>,
    stop: &Stop,
    startup: Instant,
) -> std::result::Result<impl Adapter + use<>, Failure> {
    let platform = check_platform()?;
    let executable = request.executable.as_deref();
    check_executable(executable)?;
    let cwd = Path::new(&request.cwd);
    if let Some(title) = &request.title
        && (!valid_title(title) || title.starts_with('-'))
    {
        return Err(invalid_title());
    }
    let requirements = if policy.is_some() {
        configured_requirements()
    } else {
        requirements_for(request.ephemeral, request.title.is_some())
    };
    let required = [&requirements];
    let find = if policy.is_some() {
        Floor::Configured
    } else {
        Floor::Base
    };
    let discovery = find_installation_for(
        find,
        Provider::Claude,
        platform,
        executable,
        &required,
        cwd,
        stop,
        startup,
    );
    let discovered = if policy.is_some() {
        process::CHILD_ENVIRONMENT
            .scope(request.environment.clone(), discovery)
            .await
    } else {
        discovery.await
    };

    let installation = discovered.map_err(Error::into_failure)?;
    if let Some(problem) = installation.problem {
        return Err(Failure::new("unsupported_setting", problem));
    }
    if let Some(policy) = &policy {
        policy.check().await.map_err(Error::into_failure)?;
        let env = request.environment.clone();
        process::CHILD_ENVIRONMENT
            .scope(
                env,
                crate::account::auth::check_subscription(
                    Provider::Claude,
                    &installation.argv,
                    Path::new(&request.cwd),
                    stop,
                    startup,
                    false,
                ),
            )
            .await
            .map_err(Error::into_failure)?;
        policy.check().await.map_err(Error::into_failure)?;
    }
    if request.ephemeral {
        installation
            .require_ephemeral_session_version()
            .await
            .map_err(Error::into_failure)?;
    }
    let store = Store::new(
        Provider::Claude,
        Provider::Claude.store(&request.environment, cwd),
    );
    #[cfg(test)]
    let store = if policy.is_some() {
        store.with_fixture_namespace(PathBuf::from(&request.cwd))
    } else {
        store
    };
    let resume = request.resume.is_some();
    let bind = process::bounded_fs(
        hook_label!("claude-store-bind"),
        startup,
        STORE_FAILURE,
        move || {
            store.bind(resume, !resume)?;
            Ok(store)
        },
    );
    let store = process::before_stop(bind, stop, startup)
        .await?
        .map_err(Error::into_failure)?;
    Ok(Claude {
        executable: installation.argv,
        store,
        policy,
    })
}

/// One sweep can refuse every request that waits, all at once.
const WRITE_QUEUE: usize = 2 * CONTROL_QUEUE;

struct Settings {
    configured: Option<configured::Policy>,
    child_requests: ChildRequests,
    cwd: String,
    selection: ModelSelection,
    environment: Vec<(OsString, OsString)>,
    mode: String,
    resume: Option<String>,
    title: Option<String>,
    generation: u64,
    ephemeral: bool,
}

impl Settings {
    fn requires_initialize_mode(&self) -> bool {
        if self.configured.is_some() {
            return true;
        }
        self.resume.is_some() || OPT_IN_MODES.contains(&self.mode.as_str())
    }
}

enum Next {
    Close,
    Reopen {
        mode: String,
        deadline: Instant,
        id: String,
        selection: ModelSelection,
        title: Option<String>,
    },
}

impl Adapter for Claude {
    fn permission_modes(&self) -> &'static [&'static str] {
        OPT_IN_MODES
    }

    fn store(&self, _provider: Provider, _cwd: &Path) -> Store {
        self.store.clone()
    }

    fn start(
        self: Box<Self>,
        request: &OpenSession,
        events: ProviderEvents,
        startup: Instant,
    ) -> Transport {
        let settings = Settings {
            configured: self.policy.clone(),
            child_requests: request.child_requests,
            cwd: request.cwd.clone(),
            selection: request.selection.clone(),
            environment: request.environment.clone(),
            mode: request.mode.clone(),
            resume: request.resume.clone(),
            title: request.title.clone(),
            generation: 1,
            ephemeral: request.ephemeral,
        };
        let (probe, cleanup) = settings.resume.as_ref().map_or((None, None), |id| {
            let (probe, cleanup) = handoff::prepare(
                self.executable.clone(),
                PathBuf::from(&settings.cwd),
                self.launch_environment(&settings.environment).0,
                id.clone(),
            );
            (Some(probe), Some(cleanup))
        });
        let transport = transport::worker(
            events,
            TitleControl::Prompt,
            move |controls, events, stop| {
                Box::pin(async move {
                    self.run(settings, startup, controls, events, stop, probe)
                        .await
                })
            },
        );
        if let Some(cleanup) = cleanup {
            transport.with_cleanup(cleanup)
        } else {
            transport
        }
    }
}

impl Claude {
    fn launch_environment(
        &self,
        configured: &[(OsString, OsString)],
    ) -> (Vec<(OsString, OsString)>, bool) {
        let mut environment = configured.to_vec();
        let config = environment
            .iter_mut()
            .rfind(|(key, _)| {
                if cfg!(windows) {
                    key.eq_ignore_ascii_case(OsStr::new("CLAUDE_CONFIG_DIR"))
                } else {
                    key == "CLAUDE_CONFIG_DIR"
                }
            })
            .filter(|(_, path)| !path.is_empty());
        // Explicit stores can be pinned to the identity acquired by the claim.
        let pinned = config
            .zip(self.store.bound_path())
            .is_some_and(|((_, setting), path)| {
                *setting = path.as_os_str().to_owned();
                true
            });
        (environment, pinned)
    }

    async fn run(
        &self,
        mut settings: Settings,
        mut startup: Instant,
        controls: &mut mpsc::Receiver<Control>,
        events: &Arc<ProviderEvents>,
        stop: &Stop,
        mut probe: Option<handoff::Probe>,
    ) -> Result<()> {
        let mut advisory_busy = false;
        loop {
            let store = self.store.clone();
            let stage = hook_label!(if probe.is_some() {
                "claude-store-probe"
            } else if settings.generation == 1 {
                "claude-store-spawn"
            } else {
                "claude-store-reopen"
            });
            tokio::select! {
                biased;
                command = controls.recv() => return closed_before_spawn(command, events).await,
                () = stop.wait() => return Ok(()),
                checked = process::bounded_fs(stage, startup, STORE_FAILURE, move || {
                    store.verify_launch_path()?;
                    #[cfg(debug_assertions)]
                    if stage == "claude-store-reopen" {
                        crate::base::hooks::exit_gate("claude-reopen-config-checked");
                    }
                    Ok(())
                }) => checked?,
            }
            if let Some(probe) = probe.take() {
                let active = tokio::select! {
                    biased;
                    command = controls.recv() => return closed_before_spawn(command, events).await,
                    () = stop.wait() => return Ok(()),
                    active = probe.active(startup) => active,
                };
                advisory_busy = active == Some(true);
                if active.is_none() {
                    events
                        .send(ProviderEvent::SessionEvent(
                            "notice",
                            json!({"reason":"claim_check_unavailable"}),
                        ))
                        .await?;
                }
                continue;
            }
            if advisory_busy {
                return Err(Failure::new(
                    "session_busy",
                    "Claude listed an active writer for the session.",
                )
                .into());
            }
            let selection = if let Some(policy) = &settings.configured {
                policy.check().await?;
                policy.selection(&settings.selection)
            } else {
                settings.selection.clone()
            };

            let mut launch = launch(
                &settings.mode,
                &selection,
                settings.resume.as_deref(),
                settings
                    .title
                    .as_deref()
                    .filter(|_| settings.generation == 1),
                settings.ephemeral,
            );
            if settings.configured.is_some() {
                launch = configured_overlay(launch);
            }
            let mut argv = process::command(&self.executable, launch.argv());
            // S1 C2 established stdio routing for this hidden option.
            argv.extend(["--permission-prompt-tool", "stdio"].map(OsString::from));
            let (env, pinned) = self.launch_environment(&settings.environment);
            let spec = Spec {
                argv,
                env,
                cwd: PathBuf::from(&settings.cwd),
                label: hook_label!("session"),
            };
            let initialized = AtomicBool::new(false);
            if settings.configured.is_some() {
                process::with_one_turn_child(spec, stop, startup, |stdin, stdout| {
                    Connection::new(&settings, events, &self.store, pinned, stdin, stdout).exchange(
                        controls,
                        startup,
                        &initialized,
                    )
                })
                .await?;
                events.close_input(|| {}).await?;
                return Ok(());
            }
            let outcome = process::with_session_child_diagnostics(
                spec,
                stop,
                startup,
                |stdin, stdout| {
                    Connection::new(&settings, events, &self.store, pinned, stdin, stdout).exchange(
                        controls,
                        startup,
                        &initialized,
                    )
                },
                |next| match next {
                    Next::Close => events.graceful_close_deadline(),
                    Next::Reopen { .. } => None,
                },
                None,
                |error, diagnostic| {
                    if initialized.load(Ordering::Relaxed)
                        || !matches!(error.code(), None | Some("provider_error"))
                    {
                        return error;
                    }
                    settings
                        .resume
                        .as_deref()
                        .and_then(|id| missing_session_failure(Provider::Claude, diagnostic, id))
                        .or_else(|| recognized_error(diagnostic))
                        .map_or(error, Error::from)
                },
            )
            .await;
            match outcome? {
                Next::Close => {
                    events.close_input(|| {}).await?;
                    return Ok(());
                }
                Next::Reopen {
                    mode,
                    deadline,
                    id,
                    selection,
                    title,
                } => {
                    settings.mode = mode;
                    settings.resume = Some(id);
                    settings.selection = selection;
                    settings.title = title;
                    settings.generation += 1;
                    startup = deadline;
                }
            }
        }
    }
}

async fn closed_before_spawn(command: Option<Control>, events: &ProviderEvents) -> Result<()> {
    if !matches!(command, Some(Control::Close) | None) {
        return Err(codec::invalid().into());
    }
    events.close_input(|| {}).await?;
    Ok(())
}

struct Turn {
    id: u64,
    prompt_id: String,
    interrupt: Option<String>,
    interrupt_ack: bool,
    outcome: Option<&'static str>,
    pending_usage: Option<crate::run::run_usage::RunUsage>,
}

struct Rename {
    title: String,
    prompt_id: String,
    deadline: Instant,
    notified: bool,
}

fn valid_title(title: &str) -> bool {
    !title.is_empty()
        && title == title.trim()
        && title.len() <= super::session_events::TEXT
        && !title.chars().any(char::is_control)
}

fn rename_unavailable() -> Failure {
    Failure::new(
        "unsupported_operation",
        "Claude did not advertise a local rename command.",
    )
}

fn invalid_title() -> Failure {
    Failure::new(
        "invalid_request",
        "Choose a nonempty single-line Claude session title.",
    )
}

type StoreCheck = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

enum Input {
    Turn(u64, String),
    Rename(String),
}

struct Prompt {
    input: Input,
    deadline: Instant,
    store_check: Option<StoreCheck>,
    policy_check: Option<StoreCheck>,
    write: Option<PromptWrite>,
}

struct PromptWrite {
    receipt: transport::PromptReceipt,
    id: String,
}

enum ExchangeInput {
    Frame(std::result::Result<Option<Value>, transport::ReadError>),
    Checked(Result<()>),
    Written(bool),
}

fn check_prompt_policy(policy: Option<&configured::Policy>) -> Option<StoreCheck> {
    let policy = policy?.clone();
    Some(Box::pin(async move { policy.check_prompt().await }))
}

async fn checked(check: Option<&mut StoreCheck>) -> Result<()> {
    match check {
        Some(check) => check.await,
        None => std::future::pending().await,
    }
}

fn verify_child_store(store: &Store, pinned: bool) -> std::result::Result<(), Failure> {
    if pinned {
        store.verify()
    } else {
        store.verify_launch_path()
    }
}

struct Connection<'a> {
    /// The relay checks of an app-only session.
    app: Option<app_tools::session::App<'a>>,
    deferred: Vec<Value>,
    configured_turn: configured::Turn,
    settings: &'a Settings,
    events: &'a Arc<ProviderEvents>,
    store: &'a Store,
    pinned: bool,
    prompt_gate: Arc<transport::PromptGate>,
    writer: transport::Writer,
    reader: transport::Reader<BufReader<ChildOutput>, Value>,
    workspace: Option<crate::session::approval::filesystem::Workspace>,
    native_id: Option<String>,
    model: Option<String>,
    title: Option<String>,
    rename: Option<Rename>,
    rename_builtin: bool,
    pending_commands: Option<(Option<String>, bool)>,
    prompt_ids: PromptIds,
    // At most one terminal result per admitted command.
    result_ids: HashSet<String>,
    rename_notice_ids: HashSet<String>,
    effort: Option<String>,
    turn: Option<Turn>,
    /// The frames of requests that are not shown yet, by their ticket.
    asked: BTreeMap<u64, Value>,
    output: events::Events,
    pending: HashMap<String, Option<Arc<Value>>>,
    attest_by: Option<Instant>,
    verification: Option<StoreCheck>,
    prompt: Option<Prompt>,
    attested: bool,
    ready: bool,
    failed: bool,
}

fn read_failure(error: transport::ReadError) -> Error {
    match error {
        transport::ReadError::Io(error) => error.into(),
        _ => codec::invalid().into(),
    }
}

/// Classify the diagnostics of an error result.
fn result_failure(frame: &Value) -> Option<Failure> {
    frame["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(frame["result"].as_str())
        .find_map(recognized_error)
}

fn connection_closed() -> Failure {
    Failure::new("provider_error", "The Claude session connection closed.")
}

impl<'a> Connection<'a> {
    fn new(
        settings: &'a Settings,
        events: &'a Arc<ProviderEvents>,
        store: &'a Store,
        pinned: bool,
        stdin: impl transport::Input,
        stdout: ChildOutput,
    ) -> Self {
        Self {
            app: None,
            deferred: Vec::new(),
            configured_turn: configured::Turn::default(),
            settings,
            events,
            store,
            pinned,
            writer: transport::Writer::new(stdin, WRITE_QUEUE, "Claude", "claude-approval-write"),
            prompt_gate: Arc::new(transport::PromptGate::new(settings.resume.as_deref())),
            reader: transport::Reader::new(BufReader::new(stdout)),
            workspace: crate::session::approval::filesystem::Workspace::retain(Path::new(
                &settings.cwd,
            ))
            .ok(),
            native_id: settings.resume.clone(),
            model: None,
            title: settings.title.clone(),
            rename: None,
            rename_builtin: false,
            pending_commands: None,
            prompt_ids: PromptIds::default(),
            result_ids: HashSet::new(),
            rename_notice_ids: HashSet::new(),
            effort: if settings.configured.is_some() {
                None
            } else {
                settings.selection.effort.clone()
            },
            turn: None,
            output: events::Events::default(),
            asked: BTreeMap::new(),
            pending: HashMap::new(),
            attest_by: None,
            verification: None,
            prompt: None,
            attested: false,
            ready: false,
            failed: false,
        }
    }

    async fn exchange(
        mut self,
        controls: &mut mpsc::Receiver<Control>,
        startup: Instant,
        initialized: &AtomicBool,
    ) -> Result<Next> {
        // Nothing is granted to a new process before it is verified.
        self.events.ledger(|ledger| ledger.verifying());
        let deadline = startup.min(control_deadline(hook_label!("claude-initialize")));
        let initialization = tokio::select! {
            biased;
            command = controls.recv() => {
                if !matches!(command, Some(Control::Close) | None) {
                    return Err(codec::invalid().into());
                }
                self.writer.finish().await?;
                return Ok(Next::Close);
            }
            result = timeout_at(deadline, async {
                if self.app.is_some() {
                    self.initialize_app().await
                } else {
                    self.initialize(startup).await
                }
            }) => match result {
                Ok(result) => result,
                Err(_) if Instant::now() >= startup => return Err(Failure::timeout().into()),
                Err(_) => return Err(Failure::new("provider_error", "Claude did not answer initialize.")
                    .into()),
            }
        };
        match initialization {
            Ok(()) => {
                process::check_deadline(startup)?;
                initialized.store(true, Ordering::Relaxed);
            }
            // Startup control refusals already queued on a writable child must flush.
            Err(error) if error.code() == Some("unsupported_setting") => self.fail(error).await?,
            Err(error) => return Err(error),
        }
        self.drive(controls).await
    }

    fn send(&self, frame: Value) -> Result<()> {
        self.writer
            .send(frame)
            .map_err(|_| connection_closed().into())
    }

    async fn read(&mut self) -> Result<Value> {
        tokio::select! {
            biased;
            error = self.writer.failure() => Err(error.into()),
            frame = self.reader.next() => frame.map_err(read_failure)?.ok_or_else(|| connection_closed().into()),
        }
    }

    async fn initialize(&mut self, startup: Instant) -> Result<()> {
        self.send(codec::control("initialize", "initialize"))?;
        loop {
            let frame = self.read().await?;
            match frame["type"].as_str() {
                Some("control_response") => {
                    let response = &frame["response"];
                    if response["request_id"] != "initialize" {
                        return Err(codec::invalid().into());
                    }
                    if response["subtype"] == "error" {
                        let failure = response["error"]
                            .as_str()
                            .and_then(recognized_error)
                            .unwrap_or_else(|| {
                                Failure::new("provider_error", "Claude rejected initialization.")
                            });
                        return Err(failure.into());
                    }
                    let body = response["response"]
                        .as_object()
                        .filter(|_| response["subtype"] == "success")
                        .ok_or_else(codec::invalid)?;
                    let mode = body.get("current_permission_mode");
                    if self.settings.requires_initialize_mode() || mode.is_some() {
                        check_mode(&self.settings.mode, mode.unwrap_or(&Value::Null))?;
                    }
                    self.rename_builtin = body.get("commands").is_some_and(codec::supports_rename);
                    return Ok(());
                }
                Some("control_request") => self.approval(frame, false).await?,
                Some("system") if frame["subtype"] == "commands_changed" => {
                    self.observe_commands(&frame)
                }
                Some("system") if frame["subtype"] == "init" => {
                    self.observe_init(&frame, startup)?;
                    self.publish_inventory(&frame).await?;
                }
                Some("system") if frame["subtype"] == "status" => {
                    self.observe_status(&frame)?;
                }
                _ => {}
            }
        }
    }

    fn report(&self, state: &str) -> Value {
        json!({
            "native_session_id":self.native_id, "state":state, "approval_mode":self.settings.mode,
            "model":self.model, "cwd":self.settings.cwd, "title":self.title,
            "title_source":if self.title.is_some() { "set" } else { "unknown" },
        })
    }

    fn can_reopen(&self) -> Option<u64> {
        // Claude's stdio init may omit effort. With no explicit or reported
        // value, reopen delegates the choice to Claude as the first launch did.
        (self.attested && self.model.is_some()).then_some(0)
    }

    async fn report_ready(&mut self) -> Result<()> {
        let state = if self.attested {
            "attested"
        } else {
            "awaiting_attestation"
        };
        self.events
            .send(ProviderEvent::Ready(self.report(state), self.can_reopen()))
            .await?;
        self.ready = true;
        Ok(())
    }

    async fn drive(mut self, controls: &mut mpsc::Receiver<Control>) -> Result<Next> {
        if !self.failed && self.verification.is_none() {
            self.report_ready().await?;
        }
        let mut changed = self.events.approval_changes();
        let mut closing = false;
        let mut stdout_ended = false;
        loop {
            if let Err(error) = self.sweep().await {
                self.fail(error).await?;
            }
            if stdout_ended && self.verification.is_none() {
                return self.stdout_closed().await;
            }
            if closing && self.events.close_input(|| {}).await? {
                self.writer.finish().await?;
                if self.settings.configured.is_some() {
                    configured::drain(
                        &mut self.reader,
                        &mut self.configured_turn,
                        self.native_id.as_deref(),
                        self.model.as_deref(),
                        configured::UsageAuthority::new(
                            self.attested, self.native_id.as_deref(), self.events, &self.result_ids,
                        ),
                        self.events
                            .graceful_close_deadline()
                            .unwrap_or_else(|| Instant::now() + CONTROL_TIMEOUT),
                    )
                    .await?;
                }
                return Ok(Next::Close);
            }
            let place_by = self.events.ledger(|ledger| ledger.deadline());
            let attest_by = self.attest_by;
            let prompt_by = self.prompt.as_ref().map(|prompt| prompt.deadline);
            let rename_by = self.rename.as_ref().map(|rename| rename.deadline);
            if self.verification.is_none()
                && self.prompt.as_ref().is_some_and(|prompt| {
                    prompt.store_check.is_none() && prompt.policy_check.is_none()
                })
            {
                self.dispatch_prompt().await?;
            }
            let verifying = self.verification.is_some();
            let io = std::future::poll_fn(|cx| {
                if !stdout_ended
                    && let Poll::Ready(frame) = self.prompt_gate.poll_stdout(&mut self.reader, cx)
                {
                    return Poll::Ready(ExchangeInput::Frame(frame));
                }
                let Some(prompt) = &mut self.prompt else {
                    return Poll::Pending;
                };
                if let Some(write) = &mut prompt.write
                    && let Poll::Ready(started) = write.receipt.started(cx)
                {
                    return Poll::Ready(ExchangeInput::Written(started));
                }
                if let Some(check) = &mut prompt.store_check {
                    let result = ready!(check.as_mut().poll(cx));
                    prompt.store_check = None;
                    return Poll::Ready(ExchangeInput::Checked(result));
                }
                if !verifying && let Some(check) = &mut prompt.policy_check {
                    let result = ready!(check.as_mut().poll(cx));
                    prompt.policy_check = None;
                    return Poll::Ready(ExchangeInput::Checked(result));
                }
                Poll::Pending
            });
            tokio::select! {
                biased;
                error = self.writer.failure() => return Err(error.into()),
                command = controls.recv() => match command {
                    Some(Control::Send { turn, text }) if !self.failed && !closing && self.turn.is_none()
                        && self.rename.is_none() && self.prompt.is_none() => {
                        self.queue_input(Input::Turn(turn, text), hook_label!("claude-first-prompt-store"), hook_label!("claude-attestation"));
                    }
                    Some(Control::SetMode { mode, deadline }) if !self.failed && !closing && self.turn.is_none() => {
                        // Also a run reported since an accepted plan.
                        self.events.ledger(|ledger| ledger.process_ended());
                        self.sweep().await?;
                        let id = self.native_id.ok_or_else(codec::invalid)?;
                        let selection = ModelSelection { model: self.model, effort: self.effort };
                        self.prompt = None;
                        self.writer.finish().await?;
                        return Ok(Next::Reopen { mode, deadline, id, selection, title: self.title });
                    }
                    Some(Control::SetTitle(title)) if !self.failed && !closing => self.rename(title).await?,
                    Some(Control::Interrupt(id)) => {
                        if let Err(error) = self.interrupt(id).await {
                            self.fail(error).await?;
                        }
                    }
                    Some(Control::Approval(dispatch)) => {
                        let input = self.pending.get(&dispatch.reply.key.request).cloned();
                        self.writer.approval(Arc::clone(self.events), dispatch, move |reply| {
                            input.as_ref().map(|input| codec::reply(input.as_deref(), reply))
                        })?;
                    }
                    Some(Control::Close) | None => {
                        self.prompt_gate.attest(transport::Attestation::Failed, None);
                        self.observe_prompt_start().await?;
                        self.verification = None;
                        self.prompt = None;
                        self.refuse_all().await?;
                        self.refuse_asked();
                        self.close_app().await?;
                        closing = true;
                    }
                    _ => return Err(codec::invalid().into()),
                },
                Ok(()) = changed.changed() => self.events.retain_live(self.settings.generation, &mut self.pending),
                result = checked(self.verification.as_mut()) => {
                    self.verification = None;
                    if let Err(error) = result {
                        self.fail(error).await?;
                    } else if let Err(error) = self.complete_verification().await {
                        // Not `?`: `fail` refuses what still waits.
                        self.fail(error).await?;
                    } else {
                        if let Some(prompt) = &mut self.prompt {
                            prompt.policy_check = check_prompt_policy(self.settings.configured.as_ref());
                        }
                        self.prompt_gate.attest(transport::Attestation::Verified, self.native_id.as_deref());
                        self.finish_turn().await?;
                    }
                }
                // The sweep at the top of the loop does the rest.
                () = sleep_until(place_by.unwrap_or_else(Instant::now)), if place_by.is_some() => {}
                () = sleep_until(attest_by.unwrap_or_else(Instant::now)), if attest_by.is_some() => {
                    self.fail(Failure::new("unsupported_setting", "Claude did not attest the workspace.").into()).await?;
                }
                () = sleep_until(prompt_by.unwrap_or_else(Instant::now)), if prompt_by.is_some() => {
                    self.fail(Failure::timeout().into()).await?;
                }
                () = sleep_until(rename_by.unwrap_or_else(Instant::now)), if rename_by.is_some() => {
                    self.fail(Failure::new("provider_error", "Claude did not confirm the title change.").into()).await?;
                }
                input = async { self.app.as_mut().unwrap().input().await }, if self.app.is_some() => {
                    if let Err(error) = self.app_input(input).await {
                        self.fail(error).await?;
                    }
                }
                input = io => match input {
                    ExchangeInput::Checked(Ok(())) => {}
                    ExchangeInput::Checked(Err(error)) => self.fail(error).await?,
                    ExchangeInput::Written(written) => self.input_written(written).await?,
                    ExchangeInput::Frame(frame) => {
                    self.observe_prompt_start().await?;
                    let Some(frame) = frame.map_err(read_failure)? else {
                        if self.settings.configured.is_some() && !self.failed
                            && self.verification.is_some()
                        {
                            // Terminal frames may still be deferred behind the bounded
                            // writer check. Remember EOF without accepting an unverified answer.
                            stdout_ended = true;
                            continue;
                        }
                        return self.stdout_closed().await;
                    };
                    let received = async {
                        if self.app.is_none() || self.app_frame(&frame).await? {
                            self.receive(frame, closing).await?;
                        }
                        Ok(())
                    };
                    if let Err(error) = received.await {
                        self.fail(error).await?;
                    }
                    }
                },
            }
        }
    }

    async fn stdout_closed(mut self) -> Result<Next> {
        self.prompt = None;
        if self.settings.configured.is_some()
            && !self.failed
            && self.attested
            && self.turn.is_none()
            && self.verification.is_none()
            && self.configured_turn.failure.is_none()
            && self
                .configured_turn
                .terminal
                .as_ref()
                .is_some_and(|frame| frame["subtype"] == "success" && frame["is_error"] == false)
        {
            // EOF can beat the worker's Close after a completed turn.
            // Use the bounded exit verdict instead of a connection error.
            self.writer.finish().await?;
            return Ok(Next::Close);
        }
        if self.failed {
            // Stdout EOF leaves stdin writable for queued refusals.
            self.writer.finish().await?;
        }
        Err(connection_closed().into())
    }

    fn queue_input(&mut self, input: Input, stage: &'static str, timer: &str) {
        let deadline = control_deadline(timer);
        let store = self.store.clone();
        let pinned = self.pinned;
        let store_check = Box::pin(process::bounded_fs(
            stage,
            deadline,
            STORE_FAILURE,
            move || verify_child_store(&store, pinned),
        ));
        self.prompt = Some(Prompt {
            input,
            deadline,
            store_check: Some(store_check),
            policy_check: check_prompt_policy(self.settings.configured.as_ref()),
            write: None,
        });
    }

    async fn dispatch_prompt(&mut self) -> Result<()> {
        let prompt = self.prompt.as_mut().expect("checked prompt");
        if matches!(prompt.input, Input::Rename(_)) && !self.rename_builtin {
            // A commands-changed report can withdraw rename while it is queued.
            let started = prompt
                .write
                .as_mut()
                .is_some_and(|write| write.receipt.cancel());
            return self.input_written(started).await;
        }
        if prompt.write.is_none() {
            let id = self.prompt_ids.next();
            let (turn, text) = match &mut prompt.input {
                Input::Turn(id, text) => (Some(*id), std::mem::take(text)),
                Input::Rename(title) => (None, format!("/rename {title}")),
            };
            let frame = codec::user(text, self.native_id.as_deref(), &id);
            let receipt = self
                .writer
                .guarded_prompt(
                    frame,
                    Arc::clone(&self.prompt_gate),
                    Arc::clone(self.events),
                    turn,
                )
                .map_err(|_| connection_closed())?;
            prompt.write = Some(PromptWrite { receipt, id });
        }
        self.prompt_gate.set_deadline(prompt.deadline);
        Ok(())
    }

    async fn observe_prompt_start(&mut self) -> Result<()> {
        if let Some(write) = self
            .prompt
            .as_mut()
            .and_then(|prompt| prompt.write.as_mut())
            && let Some(started) = write.receipt.try_started()
        {
            self.input_written(started).await?;
        }
        Ok(())
    }

    async fn input_written(&mut self, written: bool) -> Result<()> {
        let Prompt {
            input,
            deadline,
            write,
            ..
        } = self.prompt.take().expect("ready prompt");
        if !written {
            if matches!(input, Input::Rename(_)) && !self.rename_builtin {
                self.events
                    .send(ProviderEvent::TitleResult(Err(rename_unavailable())))
                    .await?;
            }
            return Ok(());
        }
        let prompt_id = write.expect("written prompt").id;
        let id = match input {
            Input::Turn(id, _) => id,
            Input::Rename(title) => {
                self.rename = Some(Rename {
                    title,
                    prompt_id,
                    deadline,
                    notified: false,
                });
                return Ok(());
            }
        };
        if self.settings.configured.is_some() {
            self.configured_turn.prompt = Some(prompt_id.clone());
            if !self.attested && self.verification.is_none() {
                self.attest_by = Some(deadline);
            }
        }
        self.app_prompted(id, &prompt_id)?;
        self.output.start_turn();
        self.turn = Some(Turn {
            id,
            prompt_id,
            interrupt: None,
            interrupt_ack: false,
            outcome: None,
            pending_usage: None,
        });
        Ok(())
    }

    async fn fail(&mut self, error: Error) -> Result<()> {
        let error = if self.settings.configured.is_some() {
            let first = self
                .configured_turn
                .failure
                .get_or_insert_with(|| error.into_failure());
            Error::from(first.clone())
        } else {
            error
        };
        self.prompt_gate
            .attest(transport::Attestation::Failed, None);
        // Before any await: no queued allow may be written from here on.
        self.events.stop_grants(u64::MAX);
        self.observe_prompt_start().await?;
        #[cfg(debug_assertions)]
        if let Some(directory) = crate::base::hooks::exit_gate_directory("claude-prompt-write") {
            let _ = crate::base::hooks::touch(&directory.join("prompt-revoked"));
        }
        if self.settings.configured.is_some() && !self.failed {
            self.deferred.clear();
            if let Some(turn) = &self.turn {
                self.interrupt(turn.id).await?;
            }
        }
        self.close_app().await?;
        self.failed = true;
        self.verification = None;
        self.prompt = None;
        self.rename = None;
        let refusals = self.refuse_all().await;
        // Also what a sweep that stopped half way left behind.
        self.refuse_asked();
        self.events
            .send(ProviderEvent::Failed(error.into_failure()))
            .await?;
        refusals
    }

    async fn interrupt(&mut self, id: u64) -> Result<()> {
        if self
            .prompt
            .as_ref()
            .is_some_and(|prompt| matches!(prompt.input, Input::Turn(turn, _) if turn == id))
        {
            let started = self
                .prompt
                .as_mut()
                .and_then(|prompt| prompt.write.as_mut())
                .is_some_and(|write| write.receipt.cancel());
            self.input_written(started).await?;
        }
        // The driver closed or stopped what this turn covers.
        self.attest_by = None;
        self.sweep().await?;
        if let Some(turn) = self.turn.as_mut().filter(|turn| turn.id == id) {
            if turn.interrupt.is_some() {
                return Ok(());
            }
            let request = format!("interrupt-{id}");
            turn.interrupt = Some(request.clone());
            // The interrupt covers the sub-agents too.
            let withdrawn = self.app_interrupted(&request);
            self.send(codec::control(&request, "interrupt"))?;
            let awaited = self
                .events
                .ledger(|ledger| ledger.interrupt_sent(None, Instant::now()));
            self.send_all(withdrawn)?;
            if awaited {
                self.events.send(ProviderEvent::AgentsChanged).await?;
            }
        } else {
            self.events.send(ProviderEvent::Interrupted(id)).await?;
        }
        Ok(())
    }

    async fn refuse_unsupported(&mut self, id: &str, method: &str) -> Result<()> {
        self.send(codec::deny(id, None, false))?;
        self.report_unsupported(method).await
    }

    async fn report_unsupported(&mut self, method: &str) -> Result<()> {
        let notice = json!({"reason":"unsupported_request", "method":method});
        let event = self.turn.as_ref().map_or_else(
            || ProviderEvent::SessionEvent("notice", notice.clone()),
            |turn| ProviderEvent::Event(turn.id, "notice".into(), notice.clone()),
        );
        self.events.send(event).await?;
        Ok(())
    }

    /// This process ends or interrupts: refuse what is not shown.
    async fn refuse_all(&mut self) -> Result<()> {
        self.attest_by = None;
        self.events.ledger(|ledger| ledger.refuse_unshown());
        self.sweep().await
    }

    /// Answer every request that got neither a card nor an answer yet.
    fn refuse_asked(&mut self) {
        for frame in std::mem::take(&mut self.asked).into_values() {
            if let Some(id) = frame["request_id"].as_str() {
                // A closed pipe leaves nothing to answer.
                let _ = self.send(codec::deny(id, None, false));
            }
        }
    }

    fn observe_commands(&mut self, frame: &Value) {
        let id = frame["session_id"].as_str().filter(|id| is_session_id(id));
        let builtin = codec::supports_rename(&frame["commands"]);
        if self.attested {
            if id.is_some() && id == self.native_id.as_deref() {
                self.rename_builtin &= builtin;
            }
        } else {
            // Reconcile the latest list at attestation and retain any conflict.
            let consistent = self
                .pending_commands
                .as_ref()
                .is_none_or(|(previous, builtin)| previous.as_deref() == id && *builtin);
            self.pending_commands = Some((id.map(str::to_owned), builtin && consistent));
        }
    }

    fn observe_title(&mut self, frame: &Value) {
        let Ok(id) = codec::id(&frame["uuid"]) else {
            return;
        };
        if self.rename_notice_ids.contains(id) {
            return;
        }
        let can_record = self.rename_notice_ids.len() < RENAME_NOTICE_IDS;
        if can_record {
            self.rename_notice_ids.insert(id.to_owned());
        }
        // A full history cannot vouch for a later notice.
        self.rename_builtin &= self.rename_notice_ids.len() < RENAME_NOTICE_IDS;
        if let Some(rename) = &mut self.rename
            && codec::prompt_match(frame, &rename.prompt_id) != Some(false)
        {
            rename.notified = can_record && frame["title"] == rename.title;
        }
    }

    async fn receive(&mut self, frame: Value, closing: bool) -> Result<()> {
        // Only startup and control traffic may bypass verification. Keep every
        // other frame in native order, including user frames with tool results.
        if self.settings.configured.is_some()
            && !self.failed
            && !closing
            && (!self.attested || self.verification.is_some())
            && !matches!(
                frame["type"].as_str(),
                Some("system" | "control_request" | "control_response" | "control_cancel_request")
            )
        {
            if self.deferred.len() >= CONTROL_QUEUE {
                return Err(codec::invalid().into());
            }
            self.deferred.push(frame);
            return Ok(());
        }
        if self.settings.configured.is_some() {
            if let Some(usage) = configured::UsageAuthority::new(
                self.attested, self.native_id.as_deref(), self.events, &self.result_ids,
            ) {
                usage.observe(&mut self.configured_turn, &frame).await?;
            }
            if self.configured_turn.observe(
                &frame, self.native_id.as_deref(), self.model.as_deref(),
            )? {
                return Ok(());
            }
        }
        if self.tracks_agents() && frame["type"] == "assistant" {
            self.observe_spawns(&frame);
        }
        match frame["type"].as_str() {
            Some("system") if frame["subtype"] == "commands_changed" => {
                self.observe_commands(&frame)
            }
            Some("system")
                if frame["subtype"] == "session_title_changed"
                    && self.native_id.is_some()
                    && frame["session_id"].as_str() == self.native_id.as_deref() =>
            {
                self.observe_title(&frame);
            }
            Some("system")
                if matches!(
                    frame["subtype"].as_str(),
                    Some("task_started" | "task_updated" | "task_notification")
                ) && self.tracks_agents()
                    && self.native_id.is_some()
                    && frame["session_id"].as_str() == self.native_id.as_deref() =>
            {
                self.observe_task(&frame).await?;
            }
            Some("control_request") => self.approval(frame, closing).await?,
            Some("control_cancel_request") => {
                let id = codec::id(&frame["request_id"])?;
                self.events.ledger(|ledger| ledger.cancelled(id, None));
                // Also a card the ledger already took back.
                self.withdraw(id).await?;
            }
            Some("system") if frame["subtype"] == "init" && !self.failed && !closing => {
                let deadline = self
                    .attest_by
                    .unwrap_or_else(|| control_deadline(hook_label!("claude-attestation")));
                self.observe_init(&frame, deadline)?;
                self.publish_inventory(&frame).await?;
            }
            Some("system") if frame["subtype"] == "status" && !self.failed && !closing => {
                self.observe_status(&frame)?;
            }
            Some("control_response") => {
                if let Some(turn) = &mut self.turn
                    && turn.interrupt.is_some()
                    && turn.interrupt.as_deref() == frame["response"]["request_id"].as_str()
                {
                    if frame["response"]["subtype"] != "success" {
                        return Err(Failure::new(
                            "provider_error",
                            "Claude rejected the interrupt.",
                        )
                        .into());
                    }
                    turn.interrupt_ack = true;
                }
            }
            Some("result")
                if self.app.is_none()
                    && (frame["session_id"].as_str() == self.native_id.as_deref()
                        && codec::id(&frame["uuid"]).is_ok_and(|id| self.result_ids.contains(id))
                        || self.settings.configured.is_none()
                            && frame.as_object().is_some_and(|result| !crate::run::run_usage::claude_invocation(result))) => {}
            Some("result") if self.rename.is_some() => self.finish_rename(&frame).await?,
            Some("result")
                if self.turn.as_ref().is_some_and(|turn| {
                    turn.outcome.is_none()
                        && codec::prompt_match(&frame, &turn.prompt_id) != Some(false)
                }) =>
            {
                self.attest_by = None;
                if self
                    .native_id
                    .as_deref()
                    .is_some_and(|id| frame["session_id"] != id)
                {
                    return Err(codec::invalid().into());
                }
                if self.app.is_none() && let Ok(id) = codec::id(&frame["uuid"]) {
                    self.result_ids.insert(id.to_owned());
                }
                if self.settings.configured.is_some() && frame["is_error"] == true {
                    if let Some(failure) = result_failure(&frame) {
                        return Err(failure.into());
                    }
                }
                let outcome = match (frame["subtype"].as_str(), frame["is_error"].as_bool()) {
                    (Some("success"), Some(false))
                        if !self.failed && (self.attested || self.verification.is_some()) =>
                    {
                        "completed"
                    }
                    (Some(_), Some(true))
                        if matches!(
                            frame["terminal_reason"].as_str(),
                            Some("aborted_tools" | "aborted_streaming")
                        ) =>
                    {
                        "interrupted"
                    }
                    (Some(_), Some(true)) => "failed",
                    _ if self.failed => "failed",
                    _ => return Err(codec::invalid().into()),
                };
                // What waits for a record of this turn is shown or refused
                // while the turn is still open.
                let id = self.turn.as_ref().unwrap().id;
                self.events
                    .ledger(|ledger| ledger.turn_ending(id, Instant::now()));
                self.sweep().await?;
                self.events.stop_grants(id);
                let turn = self.turn.as_mut().unwrap();
                turn.outcome = Some(outcome);
                let summary = if self.settings.configured.is_none()
                    && !self.failed
                    && self.native_id.is_some()
                    && codec::id(&frame["uuid"]).is_ok()
                    && codec::prompt_match(&frame, &turn.prompt_id) == Some(true)
                {
                    frame.as_object()
                        .filter(|result| crate::run::run_usage::claude_invocation(result))
                        .and_then(crate::run::run_usage::RunUsage::claude_turn)
                } else {
                    None
                };
                if let Some(summary) = summary {
                    if self.attested && self.verification.is_none() {
                        self.events.send(ProviderEvent::TurnUsage(turn.id, Some(summary))).await?;
                    } else {
                        turn.pending_usage = Some(summary);
                    }
                }
                if !closing && let Some(usage) = super::usage(frame.get("usage")) {
                    super::session_events::emit(self.events, turn.id, "usage", json!({"usage":usage})).await?;
                }
            }
            _ if !closing
                && !self.failed
                && let Some(turn) = self.turn.as_ref().filter(|turn| turn.outcome.is_none())
                && self.native_id.is_some()
                && frame["session_id"].as_str() == self.native_id.as_deref() =>
            {
                self.output
                    .receive(self.events, turn.id, &turn.prompt_id, &frame)
                    .await?;
            }
            _ => {}
        }
        self.finish_turn().await
    }

    async fn rename(&mut self, title: String) -> Result<()> {
        let failure = if self.turn.is_some() || self.prompt.is_some() {
            Failure::new(
                "turn_active",
                "Wait for the Claude turn to finish before renaming.",
            )
        } else if !self.attested || self.verification.is_some() {
            Failure::new(
                "unsupported_operation",
                "Claude has not attested the session.",
            )
        } else if !self.rename_builtin {
            rename_unavailable()
        } else if !valid_title(&title) {
            invalid_title()
        } else {
            self.queue_input(
                Input::Rename(title),
                hook_label!("claude-rename-store"),
                hook_label!("claude-title"),
            );
            return Ok(());
        };
        self.events
            .send(ProviderEvent::TitleResult(Err(failure)))
            .await?;
        Ok(())
    }

    async fn finish_rename(&mut self, frame: &Value) -> Result<()> {
        let Ok(id) = codec::id(&frame["uuid"]) else {
            return Ok(());
        };
        if frame["session_id"].as_str() != self.native_id.as_deref()
            || frame
                .get("local_command")
                .is_some_and(|name| !matches!(name.as_str(), Some("rename" | "/rename")))
        {
            return Ok(());
        }
        let rename = self.rename.as_ref().expect("pending rename");
        let confirmed = rename.notified
            && frame["subtype"] == "success"
            && frame["is_error"] == false
            && frame["result"]
                .as_str()
                .and_then(|text| text.strip_prefix("Session renamed to: "))
                == Some(&rename.title);
        let local =
            frame["duration_api_ms"].as_u64() == Some(0) && frame["num_turns"].as_u64() == Some(0);
        match codec::prompt_match(frame, &rename.prompt_id) {
            Some(false) => return Ok(()),
            Some(true) if !local => return Err(codec::invalid().into()),
            Some(true) => {}
            // Older versions can confirm a title with both native signals.
            // A refusal without an input echo leaves the stream fenced.
            None if !(confirmed && local && frame["origin"].is_null()) => return Ok(()),
            None => {}
        }
        let rename = self.rename.take().expect("pending rename");
        self.result_ids.insert(id.to_owned());
        let outcome = if confirmed {
            let data = json!({"title":rename.title,"title_source":"set"});
            self.title = Some(rename.title);
            Ok(data)
        } else {
            Err(Failure::new(
                "provider_error",
                "Claude did not confirm the title change.",
            ))
        };
        self.events
            .send(ProviderEvent::TitleResult(outcome))
            .await?;
        Ok(())
    }

    async fn finish_turn(&mut self) -> Result<()> {
        if let Some(turn) = self.turn.as_mut().filter(|turn| {
            turn.outcome.is_some()
                && (turn.interrupt.is_none() || turn.interrupt_ack)
                && (turn.outcome != Some("completed") || self.verification.is_none())
        }) {
            let outcome = turn.outcome.unwrap();
            if outcome == "completed"
                && let Some(text) = self.configured_turn.answer_update.take()
            {
                super::session_events::emit(
                    self.events,
                    turn.id,
                    "answer_snapshot",
                    json!({"text":text, "final":true}),
                )
                .await?;
            }
            if self.attested && self.verification.is_none()
                && let Some(summary) = turn.pending_usage.take()
            {
                self.events.send(ProviderEvent::TurnUsage(turn.id, Some(summary))).await?;
            }
            let event = if turn.interrupt_ack {
                ProviderEvent::FinishedAfterInterrupt(turn.id, outcome)
            } else {
                ProviderEvent::Finished(turn.id, outcome)
            };
            self.turn = None;
            self.events.send(event).await?;
        }
        Ok(())
    }

    fn observe_effort(&mut self, value: &Value) -> Result<()> {
        // A provider report cannot replace the effort already pinned for this launch.
        let pinned = self.settings.selection.effort.as_deref().or_else(|| {
            self.effort
                .as_deref()
                .filter(|_| self.settings.generation > 1)
        });
        if !value.is_null() && pinned.is_some_and(|pinned| value.as_str() != Some(pinned)) {
            return Err(selection_mismatch().into());
        }
        if let Some(effort) = value.as_str().filter(|effort| super::is_token(effort)) {
            self.effort = Some(effort.to_owned());
        }
        Ok(())
    }

    fn reported_session_id<'f>(&self, frame: &'f Value) -> Result<&'f str> {
        let id = frame["session_id"]
            .as_str()
            .filter(|id| is_session_id(id))
            .ok_or_else(codec::invalid)?;
        if self
            .native_id
            .as_deref()
            .is_some_and(|expected| id != expected)
        {
            return Err(Failure::new(
                "unsupported_setting",
                "Claude reported a different session ID.",
            )
            .into());
        }
        Ok(id)
    }

    fn observe_status(&self, frame: &Value) -> Result<()> {
        // The status stream also carries compaction updates without a mode.
        // The guard of an app-only session checks its own mode.
        if self.app.is_none()
            && let Some(mode) = frame.get("permissionMode")
        {
            check_mode(&self.settings.mode, mode)?;
            self.reported_session_id(frame)?;
        }
        Ok(())
    }

    async fn publish_inventory(&mut self, frame: &Value) -> Result<()> {
        if self.settings.configured.is_some()
            && let Some(inventory) = crate::rules::tool_inventory::ToolInventory::from_init(frame)
        {
            self.events
                .send(ProviderEvent::RunToolInventory(inventory))
                .await?;
        }
        Ok(())
    }

    fn observe_init(&mut self, frame: &Value, deadline: Instant) -> Result<()> {
        if self.app.is_none() {
            check_mode(&self.settings.mode, &frame["permissionMode"])?;
        }
        if let Some(policy) = &self.settings.configured {
            policy.model(&frame["model"], &self.settings.selection)?;
            if frame["apiKeySource"] != "none" {
                return Err(Failure::new("subscription_required", "Claude configured runs require subscription authentication without an API key.").into());
            }
            if let Some(previous) = self.model.as_deref()
                && !frame["model"]
                    .as_str()
                    .is_some_and(|actual| configured::model_matches(previous, actual))
            {
                return Err(configured::model_mismatch(
                    previous,
                    frame["model"].as_str().unwrap_or("<invalid>"),
                )
                .into());
            }
            configured::init_metadata(frame)?;
        }
        if frame["cwd"].as_str().is_none_or(|cwd| {
            crate::system::platform::simplify(cwd.into()) != Path::new(&self.settings.cwd)
        }) {
            return Err(Failure::new(
                "unsupported_setting",
                "Claude reported a different working directory.",
            )
            .into());
        }
        let id = self.reported_session_id(frame).map_err(|error| {
            if error.code() == Some("protocol_error") {
                codec::invalid_field("system/init.session_id").into()
            } else {
                error
            }
        })?;
        let model = frame["model"]
            .as_str()
            .filter(|model| super::is_model_token(crate::providers::Provider::Claude, model));
        if self.settings.generation > 1 && self.settings.selection.model.as_deref() != model {
            return Err(selection_mismatch().into());
        }
        self.observe_effort(&frame["effort"])?;
        if self.verification.is_none() {
            self.prompt_gate
                .attest(transport::Attestation::Pending, None);
            self.events.ledger(|ledger| ledger.verifying());
            let store = self.store.clone();
            let events = Arc::clone(self.events);
            let id = id.to_owned();
            let claim_id = id.clone();
            let pinned = self.pinned;
            self.verification = Some(Box::pin(async move {
                let bind = store.clone();
                process::bounded_fs(
                    hook_label!("claude-store-attest"),
                    deadline,
                    STORE_FAILURE,
                    move || bind.bind(false, false),
                )
                .await?;
                events.confirm_writer_claim(&claim_id, deadline).await?;
                process::bounded_fs(
                    hook_label!("claude-store-confirmed"),
                    deadline,
                    STORE_FAILURE,
                    move || verify_child_store(&store, pinned),
                )
                .await?;
                process::check_deadline(deadline)?;
                Ok(())
            }));
            self.native_id = Some(id);
            if !self.attested {
                self.model = model.map(str::to_owned);
            }
            // The verification future now owns the timeout while approval input stays live.
            self.attest_by = None;
        }
        Ok(())
    }

    async fn complete_verification(&mut self) -> Result<()> {
        // An early report claims the native ID before any user frame. A strict
        // startup still needs a first-turn report before exposing approvals.
        let configured = self.settings.configured.is_some();

        if !configured
            && self.settings.requires_initialize_mode()
            && !self.attested
            && self.turn.is_none()
        {
            return if self.ready {
                Ok(())
            } else {
                self.report_ready().await
            };
        }
        let first = !self.attested;
        if let Some((id, builtin)) = self.pending_commands.take() {
            self.rename_builtin &= id.is_some() && id == self.native_id && builtin;
        }
        self.attested = true;
        for frame in std::mem::take(&mut self.deferred) {
            Box::pin(self.receive(frame, false)).await?;
        }
        if !self.ready {
            self.report_ready().await?;
        } else if first {
            self.events
                .send(ProviderEvent::Attested(
                    self.report("attested"),
                    self.can_reopen(),
                ))
                .await?;
        }
        self.attest_by = None;
        self.events.ledger(|ledger| ledger.verified());
        // Held cards appear before the turn can be reported as finished.
        self.sweep().await
    }

    async fn publish(&mut self, id: String, mut approval: Approval) -> Result<()> {
        if approval.request.preview["kind"] == "plan_exit" && self.can_reopen().is_none() {
            approval.request.preview["decisions"] = json!(["deny"]);
        }
        if self.attested
            && self.verification.is_none()
            && let (Some(workspace), Some(policy), Some(thread), Some(turn)) = (
                self.workspace.as_ref(),
                self.settings.configured.as_ref(),
                self.native_id.as_deref(),
                self.turn.as_ref(),
            )
        {
            approval.qualify(&file_scope::Context {
                workspace,
                screen: &policy.screen,
                thread,
                prompt: &turn.prompt_id,
                mode: &self.settings.mode,
                generation: self.settings.generation,
                turn: turn.id,
            });
        }
        let ticket = approval.request.key.ticket;
        match self.events.publish(approval.request).await {
            Ok(true) => {
                self.pending.insert(id, approval.input);
                Ok(())
            }
            Ok(false) => {
                if let Some(ticket) = ticket {
                    self.events.ledger(|ledger| ledger.answered(ticket, false));
                }
                self.deny_asked(ticket, &id)
            }
            Err(error) => {
                self.deny_asked(ticket, &id)?;
                Err(error.into())
            }
        }
    }

    /// Refuse a request taken out of `asked`. It goes back when its answer
    /// cannot be queued.
    fn deny_asked(&mut self, ticket: Option<u64>, id: &str) -> Result<()> {
        let queued = self.send(codec::deny(id, None, false));
        if let Some(ticket) = ticket.filter(|_| queued.is_err()) {
            self.asked.insert(ticket, json!({"request_id": id}));
        }
        queued
    }

    /// Show the request behind a ticket as a card.
    async fn show(
        &mut self,
        id: String,
        ticket: u64,
        turn: u64,
        owner: Option<Owner>,
    ) -> Result<()> {
        let Some(mut frame) = self.asked.remove(&ticket) else {
            return Ok(());
        };
        let data = &mut frame["request"];
        let tool = data["tool_name"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_default();
        let generation = self.settings.generation;
        let approval = Approval::new(generation, turn, &id, owner, Some(ticket), data, &tool)
            .or_else(|error| {
                self.deny_asked(Some(ticket), &id)?;
                Err(error)
            })?;
        self.publish(id, approval).await
    }

    async fn withdraw(&mut self, id: &str) -> Result<()> {
        for id in self
            .events
            .withdraw_requests(self.settings.generation, |request| request == id)
            .await?
        {
            self.pending.remove(&id);
        }
        Ok(())
    }

    /// Check a new request and hand it to the ledger; the next sweep shows or
    /// refuses it.
    async fn approval(&mut self, mut frame: Value, closing: bool) -> Result<()> {
        let id = codec::id(&frame["request_id"])?.to_owned();
        let replacement = self
            .events
            .replace_request(self.settings.generation, &id)
            .await?;
        self.pending.remove(&id);
        // Before any refusal below: no earlier request of this ID is left.
        self.events.ledger(|ledger| ledger.dropped(&id));
        let data = &mut frame["request"];
        let method = data["subtype"]
            .as_str()
            .filter(|name| crate::wire::protocol::is_wire_id(name))
            .unwrap_or("control_request")
            .to_owned();
        let tool = data["tool_name"].as_str().filter(|tool| {
            !tool.is_empty() && (*tool != "ExitPlanMode" || self.settings.mode == "plan")
        });
        let Some(tool) = tool.filter(|_| method == "can_use_tool").map(str::to_owned) else {
            return self.refuse_unsupported(&id, &method).await;
        };
        let tracked = data["agent_id"]
            .as_str()
            .filter(|_| self.tracks_agents())
            .map(str::to_owned);
        // Only the main agent can leave plan mode.
        if tracked.is_some()
            && self.settings.child_requests != ChildRequests::AsBefore
            && tool == "ExitPlanMode"
        {
            return self.refuse_unsupported(&id, "can_use_tool").await;
        }
        // Only a sub-agent the app can tell apart outlives the running turn.
        let apart = tracked.is_some() && self.settings.child_requests != ChildRequests::AsBefore;
        let running = self
            .turn
            .as_ref()
            .is_some_and(|turn| turn.outcome.is_none() && turn.interrupt.is_none());
        if self.failed || closing || !(apart || running) {
            return self.send(codec::deny(&id, None, false));
        }
        let asker = tracked.as_deref().map(|agent| Asker {
            agent,
            execution: None,
        });
        // A committed reply on the same ID makes the replacement ambiguous.
        let answered = replacement == Replacement::Delivered;
        let ticket = self
            .events
            .ledger(|ledger| ledger.asked(&id, asker, answered, Instant::now()));
        let ticket = match ticket {
            Ok(ticket) => {
                self.asked.insert(ticket, frame);
                Ok(())
            }
            Err(failure) => {
                self.send(codec::deny(&id, None, false))?;
                Err(failure)
            }
        };
        // Also after an error: an earlier request of this ID still gets its end.
        self.sweep().await?;
        Ok(ticket?)
    }
}

fn selection_mismatch() -> Failure {
    Failure::new(
        "unsupported_setting",
        "Claude reported a model or effort that differs from the session's selection.",
    )
}

/// The driver sends a mode change once no run is open. A record read at the
/// same time can still report one, which the new process would never end.
#[cfg(all(test, unix))]
#[tokio::test]
async fn a_run_reported_before_the_reopen_ends_with_the_old_process() {
    let settings = Settings {
        configured: None,
        child_requests: ChildRequests::Detached,
        cwd: String::new(),
        selection: ModelSelection {
            model: None,
            effort: None,
        },
        environment: Vec::new(),
        mode: "plan".into(),
        resume: Some("00000000-0000-4000-8000-000000000001".into()),
        title: None,
        generation: 1,
        ephemeral: false,
    };
    let (input, _peer) = tokio::io::duplex(1024);
    // A reopened process claims its session in this store.
    let sessions = std::env::temp_dir().join(format!("reopen-{}", std::process::id()));
    std::fs::create_dir_all(&sessions).unwrap();
    let sessions = sessions.canonicalize().unwrap();
    let store = Store::new(Provider::Claude, Some(sessions.clone()));
    let (events, _received) = ProviderEvents::for_test_with_store(store.clone());
    let (control, mut controls) = mpsc::channel(1);
    // The accepted plan stopped the tree; its child is reported only now.
    events.ledger(|ledger| {
        ledger.stop();
        ledger.close_turns();
        ledger.started(
            "task",
            "run",
            crate::session::authority::Origin::Call(None),
            Instant::now(),
        );
    });
    let deadline = Instant::now() + CONTROL_TIMEOUT;
    let change = Control::SetMode {
        mode: "ask".into(),
        deadline,
    };
    assert!(control.send(change).await.is_ok());
    let output = Box::new(std::io::Cursor::new(Vec::new()));
    let next = Connection::new(&settings, &events, &store, false, input, output)
        .drive(&mut controls)
        .await;
    assert!(matches!(next, Ok(Next::Reopen { .. })));
    assert!(!events.ledger(|ledger| ledger.holds_new_turn()));
    let _ = std::fs::remove_dir_all(sessions);
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn stdout_eof_drains_a_queued_startup_refusal() {
    use tokio::io::AsyncReadExt;

    let settings = Settings {
        configured: None,
        child_requests: ChildRequests::AsBefore,
        cwd: String::new(),
        selection: ModelSelection {
            model: None,
            effort: None,
        },
        environment: Vec::new(),
        mode: "ask".into(),
        resume: None,
        title: None,
        generation: 1,
        ephemeral: false,
    };
    let approval = json!({"type":"control_request","request_id":"startup-tool",
        "request":{"subtype":"can_use_tool","tool_name":"Write"}});
    let mismatch = json!({"type":"system","subtype":"status","permissionMode":"auto"});
    // Both frames and EOF are ready before the writer task can be polled.
    let output = std::io::Cursor::new(format!("{approval}\n{mismatch}\n").into_bytes());
    let (input, mut peer) = tokio::io::duplex(1024);
    let (events, mut received) = ProviderEvents::for_test();
    let store = Store::new(Provider::Claude, None);
    let (_control, mut controls) = mpsc::channel(1);
    let result = Connection::new(&settings, &events, &store, false, input, Box::new(output))
        .exchange(
            &mut controls,
            Instant::now() + CONTROL_TIMEOUT,
            &AtomicBool::new(false),
        )
        .await;
    assert!(matches!(result, Err(error) if error.code() == Some("provider_error")));
    assert!(
        matches!(received.try_recv(), Ok(ProviderEvent::Failed(error)) if error.code == "unsupported_setting")
    );

    let mut wire = String::new();
    peer.read_to_string(&mut wire).await.unwrap();
    let frames: Vec<Value> = wire
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        frames,
        [
            codec::control("initialize", "initialize"),
            codec::deny("startup-tool", None, false)
        ]
    );
}

#[cfg(test)]
mod verification_tests;

#[cfg(test)]
mod configured_tests;
