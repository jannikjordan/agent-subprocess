use super::{
    AttestationRefusal, PermissionMode, SETTINGS_UPDATED, ThreadSettings, answer, approvals,
    attest_requirements, events, file_scope, launch, matches_cwd, reviews, rpc, trust,
};
use crate::claims::Store;
use crate::failure::{Error, Failure, Result};
use crate::operation::{check_executable, check_platform, find_installation};
use crate::process::{self, ChildInput, ChildOutput, Spec, Stop};
use crate::protocol::ModelSelection;
use crate::providers::{Provider, is_session_id, missing_session_failure};
use crate::run_usage::{CumulativeUsage, InteractiveUsage, ThreadUsage, Totals};
use crate::session::agents::{ChildRequests, Owner};
use crate::session::{
    Adapter, CLOSE_GRACE, CONTROL_QUEUE, CONTROL_TIMEOUT, Control, OpenSession, ProviderEvent,
    ProviderEvents, Transport, approval, transport,
};
use approvals::{Kind, Pending};
use rpc::{ExchangeError, Message, Received, RemoteError, RequestId};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::BufReader;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Duration, Instant, timeout_at};

pub(super) struct AppServer {
    argv: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
    store: Store,
    /// A configured one-turn run: ordinary sources, existing trust and stricter attestation.
    configured: bool,
    answer_deltas: bool,
}

pub(crate) async fn prepare(
    request: &OpenSession,
    stop: &Stop,
    startup: Instant,
) -> std::result::Result<impl Adapter + use<>, Failure> {
    prepare_with(request, stop, startup, launch(), false).await
}

/// Prepare the configured route after ordinary-source screening.
pub(crate) async fn prepare_configured(
    request: &OpenSession,
    stop: &Stop,
    startup: Instant,
) -> std::result::Result<impl Adapter + use<>, Failure> {
    if !request.ephemeral || request.resume.is_some() || request.trust_workspace {
        return Err(Failure::invalid_frame());
    }
    prepare_with(request, stop, startup, super::configured_launch(), true).await
}

async fn prepare_with(
    request: &OpenSession,
    stop: &Stop,
    startup: Instant,
    launch: crate::providers::Launch,
    configured: bool,
) -> std::result::Result<AppServer, Failure> {
    let platform = check_platform()?;
    let executable = request.executable.as_deref();
    check_executable(executable)?;
    let installation = find_installation(
        Provider::Codex,
        platform,
        executable,
        &[&launch],
        Path::new(&request.cwd),
        stop,
        startup,
    )
    .await
    .map_err(Error::into_failure)?;
    if let Some(problem) = installation.problem {
        return Err(Failure::new("unsupported_setting", problem));
    }
    if request.ephemeral {
        installation
            .require_ephemeral_session_version()
            .await
            .map_err(Error::into_failure)?;
    }
    if configured {
        installation
            .require_version(crate::compat::CODEX_CONFIGURED_MINIMUM, CONFIGURED_FEATURE)
            .await
            .map_err(Error::into_failure)?;
    }
    let environment = request.environment.clone();
    let store = Store::new(
        Provider::Codex,
        Provider::Codex.store(&environment, Path::new(&request.cwd)),
    );
    #[cfg(test)]
    let store = if configured && crate::session::one_turn::fixture_enabled() {
        store.with_fixture_namespace(PathBuf::from(&request.cwd))
    } else {
        store
    };
    let resume = request.resume.is_some();
    let implicit_home = !environment.iter().any(|(key, value)| {
        key == "CODEX_HOME" && value.to_str().is_some_and(|path| !path.is_empty())
    });
    let binding = tokio::task::spawn_blocking(move || {
        store.bind(resume, !resume && implicit_home)?;
        Ok::<_, Failure>(store)
    });
    let store = process::before_stop(binding, stop, startup)
        .await?
        .map_err(|_| {
            Failure::new(
                "core_error",
                "The Codex session store lookup could not finish.",
            )
        })??;
    Ok(AppServer {
        argv: process::command(&installation.argv, launch.argv()),
        environment,
        store,
        configured,
        answer_deltas: configured && crate::session::one_turn::answer_deltas(),
    })
}

const CONFIGURED_FEATURE: &str = "user configuration (permissions=\"user_cli\")";

/// Who asks for an approval: the running turn, or a sub-agent execution.
struct Asker<'a> {
    turn: u64,
    interrupted: bool,
    patches: &'a approvals::Patches,
    owner: Option<Owner>,
    thread: Option<&'a str>,
}

struct NativeSession {
    cwd: PathBuf,
    selection: ModelSelection,
    family: Option<crate::session::one_turn::FamilySelection>,
    generation: u64,
    trust_workspace: bool,
    mode: String,
    resume: Option<String>,
    title: Option<String>,
    ephemeral: bool,
    child_requests: ChildRequests,
    /// Screened ordinary sources, rechecked immediately before the App Server spawn.
    screen: Option<Arc<crate::user_cli::screen::Screen>>,
    close_diagnostic: Option<bool>,
}

enum Next {
    Close,
    Drained,
    Reopen {
        mode: String,
        deadline: Instant,
        thread: String,
    },
}

impl Adapter for AppServer {
    fn permission_modes(&self) -> &'static [&'static str] {
        PermissionMode::ELEVATED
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
        let requested = NativeSession {
            cwd: PathBuf::from(&request.cwd),
            selection: request.selection.clone(),
            family: self.configured.then(crate::session::one_turn::family_selection).flatten(),
            generation: 1,
            trust_workspace: request.trust_workspace,
            mode: request.mode.clone(),
            resume: request.resume.clone(),
            title: request.title.clone(),
            ephemeral: request.ephemeral,
            child_requests: request.child_requests,
            // The transport task leaves the operation's task-local scope.
            screen: self
                .configured
                .then(crate::session::one_turn::screened)
                .flatten(),
            close_diagnostic: crate::session::one_turn::close_diagnostic(),
        };
        transport::worker(
            events,
            crate::session::TitleControl::Independent,
            move |controls, events, stop| {
                Box::pin(async move { self.run(requested, startup, controls, events, stop).await })
            },
        )
    }
}

impl AppServer {
    async fn run(
        &self,
        mut request: NativeSession,
        mut startup: Instant,
        controls: &mut mpsc::Receiver<Control>,
        events: &Arc<ProviderEvents>,
        stop: &Stop,
    ) -> Result<()> {
        loop {
            events.account(crate::auth::Evidence::restart);
            let store = self.store.clone();
            tokio::select! {
                biased;
                command = controls.recv() => {
                    if !matches!(command, Some(Control::Close) | None) {
                        return Err(unexpected_control().into());
                    }
                    events.close_input(|| {}).await?;
                    return Ok(());
                }
                () = stop.wait() => return Ok(()),
                result = bounded_fs(hook_label!("store-spawn"), startup, move || store.verify()) => result?,
            }
            let mut env = self.environment.clone();
            env.retain(|(key, _)| key != "CODEX_HOME");
            if let Some(home) = self.store.bound_path() {
                env.push(("CODEX_HOME".into(), super::config_path(home)?.into()));
            }
            if let Some(screen) = &request.screen {
                screen
                    .check_async(self.environment.iter().cloned().collect())
                    .await?;
            }
            let spec = Spec {
                argv: self.argv.clone(),
                env,
                cwd: request.cwd.clone(),
                label: hook_label!("session"),
            };
            let context = &mut request;
            let controls = &mut *controls;
            let trace = context.close_diagnostic.map(process::CloseDiagnostic::new);
            let diagnostic = trace.as_ref();
            // A configured close has one deadline for stdout EOF, exit and settlement.
            let close_by = std::sync::OnceLock::new();
            let close_by = &close_by;
            let exchange = |stdin, stdout| async move {
                let opened = Connection::open(stdin, stdout, context, self, events, startup);
                let connection = tokio::select! {
                    biased;
                    control = controls.recv() => return match control {
                        Some(Control::Close) | None => Ok(Next::Close),
                        _ => Err(unexpected_control().into()),
                    },
                    result = opened => result?,
                };
                // Empty threads may lack a rollout, and null effort cannot be pinned.
                let mode_changes_after = context
                    .selection
                    .effort
                    .as_ref()
                    .map(|_| u64::from(context.resume.is_none()));
                events
                    .send(ProviderEvent::Ready(
                        connection.report(context),
                        mode_changes_after,
                    ))
                    .await?;
                connection.drive(controls, &self.store, close_by, diagnostic).await
            };
            let session =
                process::with_session_child(spec, stop, startup, exchange, |next| match next {
                    Next::Close | Next::Drained if self.configured => {
                        Some(*close_by.get_or_init(|| one_turn_close(events, diagnostic)))
                    }
                    Next::Close | Next::Drained => events.graceful_close_deadline(),
                    Next::Reopen { .. } => None,
                }, diagnostic);
            // A configured answer also needs a zero exit and settled descendants. The
            // worker already consumed the close, so a failed verdict is reported here.
            let session = async {
                if !self.configured {
                    return session.await;
                }
                let (next, verdict) = process::one_turn_exit(stop, session).await?;
                let clean = verdict.is_ok() && matches!(next, Next::Drained);
                if let Some(trace) = diagnostic {
                    trace.record("close_verdict", Some(i32::from(!clean)));
                }
                if let Err(error) = verdict {
                    events
                        .send(ProviderEvent::RunCloseFailed(error.into_failure()))
                        .await?;
                } else if clean {
                    events.confirm_run_close().await?;
                }
                Ok(next)
            };
            match session.await? {
                Next::Close | Next::Drained => {
                    events.close_input(|| {}).await?;
                    return Ok(());
                }
                Next::Reopen {
                    mode,
                    deadline,
                    thread,
                } => {
                    request.mode = mode;
                    request.resume = Some(thread);
                    request.generation += 1;
                    startup = deadline;
                }
            }
        }
    }
}

struct Connection<'a> {
    reader: rpc::Reader<BufReader<ChildOutput>>,
    writer: rpc::Writer,
    home: PathBuf,
    thread: String,
    settings: ThreadSettings,
    early_settings: HashMap<String, AttestationRefusal>,
    model: Value,
    title: Value,
    title_set: bool,
    events: &'a Arc<ProviderEvents>,
    generation: u64,
    pending: HashMap<String, Pending>,
    rename: Option<Rename>,
    command_scope_visible: bool,
    expired_probe: Option<RequestId>,
    configured: bool,
    /// What a configured run may grant without a person. Chat never has one.
    file_scope: Option<file_scope::FileScope>,
    answer_deltas: bool,
    /// The subscription plan this connection proved; later account reports must match it.
    account_plan: Option<String>,
    chat_account: ChatAccount,
    empty_baseline: Totals,
    resume_usage: Option<ResumeUsage>,
    interactive_usage: InteractiveUsage,
    agents: children::Children,
}

struct Rename {
    id: RequestId,
    title: String,
    deadline: Instant,
}

/// Resume notifications can arrive before the open response. Keep only
/// normalized usage evidence and bind it to the last completed turn after
/// the response attests the requested thread.
struct ResumeUsage {
    thread: String,
    early: Vec<(String, BaselineRecord)>,
    confirmed: bool,
    lost_prefix: bool,
    turn: Option<String>,
    totals: CumulativeUsage,
}

enum BaselineRecord {
    Complete,
    Sample(Totals),
}

impl ResumeUsage {
    fn new(thread: &str) -> Self {
        Self {
            thread: thread.to_owned(),
            early: Vec::new(),
            confirmed: false,
            lost_prefix: false,
            turn: None,
            totals: CumulativeUsage::default(),
        }
    }

    fn observe(&mut self, method: &str, params: &Value) {
        if params["threadId"] != self.thread || self.lost_prefix {
            return;
        }
        let (id, record) = match method {
            "turn/completed"
                if params["turn"]["status"] == "completed" && params["turn"]["error"].is_null() =>
            {
                (params["turn"]["id"].as_str(), BaselineRecord::Complete)
            }
            "thread/tokenUsage/updated" => (
                params["turnId"].as_str(),
                BaselineRecord::Sample(Totals::app_server(params)),
            ),
            _ => return,
        };
        let Some(id) = id.filter(|id| crate::protocol::is_wire_id(id)) else {
            return;
        };
        if self.confirmed {
            self.record(id, record);
        } else if self.early.len() < CONTROL_QUEUE {
            self.early.push((id.to_owned(), record));
        } else {
            // Evicting a prefix could hide the order that establishes authority.
            self.early.clear();
            self.lost_prefix = true;
        }
    }

    fn confirm(&mut self, thread: &Value) {
        self.confirmed = true;
        if thread["id"] == self.thread
            && let Some(last) = thread["turns"].as_array().and_then(|turns| turns.last())
            && last["status"] == "completed"
        {
            self.turn = last["id"]
                .as_str()
                .filter(|id| crate::protocol::is_wire_id(id))
                .map(str::to_owned);
        }
        for (id, record) in std::mem::take(&mut self.early) {
            self.record(&id, record);
        }
    }

    fn record(&mut self, id: &str, record: BaselineRecord) {
        if self.turn.as_deref() == Some(id) {
            match record {
                BaselineRecord::Complete => self.totals.complete(),
                BaselineRecord::Sample(total) => {
                    self.totals.observe(total);
                }
            }
        }
    }
}

impl<'a> Connection<'a> {
    async fn open(
        stdin: ChildInput,
        stdout: ChildOutput,
        request: &mut NativeSession,
        server: &AppServer,
        events: &'a Arc<ProviderEvents>,
        startup: Instant,
    ) -> Result<Self> {
        let settings = if server.configured {
            ThreadSettings::configured(&request.cwd)?
        } else {
            let mode = PermissionMode::parse(&request.mode)?;
            ThreadSettings::new(&request.cwd, mode, request.resume.as_deref())?
        };
        let reader = rpc::Reader::new(BufReader::new(stdout));
        let writer = rpc::Writer::new(stdin);
        let mut unsupported = Vec::new();
        let mut chat_account = ChatAccount::default();
        let (reader, writer, initialize) =
            rpc::initialize(reader, writer, startup, true, |event| match event {
                Received::UnsupportedRequest { method } if unsupported.len() < CONTROL_QUEUE => {
                    unsupported.push(method);
                }
                Received::Message(message)
                    if !server.configured && chat_account.consistent(&message, "") == Some(false) =>
                {
                    events.account(crate::auth::Evidence::revoke);
                }
                _ => {}
            })
            .await
            .map_err(|error| {
                if matches!(error, ExchangeError::Timeout) && Instant::now() < startup {
                    control_timeout()
                } else {
                    exchange_failure("initialize", error)
                }
            })?;
        let mut connection = Self {
            reader,
            writer,
            home: initialize.codex_home.into(),
            thread: String::new(),
            settings,
            early_settings: HashMap::new(),
            model: Value::Null,
            title: Value::Null,
            title_set: false,
            events,
            generation: request.generation,
            pending: HashMap::new(),
            rename: None,
            command_scope_visible: false,
            expired_probe: None,
            configured: server.configured,
            file_scope: request
                .screen
                .clone()
                .and_then(|screen| file_scope::FileScope::retain(&request.cwd, screen)),
            answer_deltas: server.answer_deltas,
            account_plan: None,
            chat_account,
            empty_baseline: Totals::default(),
            resume_usage: None,
            interactive_usage: InteractiveUsage::default(),
            agents: children::Children::new(request.child_requests),
        };
        for method in unsupported {
            connection.unsupported(&method, None).await?;
        }
        if server.configured {
            // Same-process proof: this connection, not the scratch probe, opens the thread.
            let account = connection
                .call(
                    "account/read",
                    json!({"refreshToken": false}),
                    startup,
                    None,
                )
                .await?;
            connection.account_plan = Some(crate::auth::codex_account_plan(
                account.as_object().ok_or_else(unexpected_response)?,
            )?);
        }
        Self::verify_store(
            &connection.home,
            &server.store,
            hook_label!("store-initialize"),
            startup,
        )
        .await?;
        let requirements = connection
            .call("configRequirements/read", Value::Null, startup, None)
            .await?;
        attest_requirements(&requirements).map_err(AttestationRefusal::failure)?;
        let command_requirements_allow = command_requirements_allow(&requirements);
        if server.configured && !command_requirements_allow {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex requirements enable approval scopes that configured runs cannot verify.",
            )
            .into());
        }
        let sqlite_home = connection.check_trust(request, server, startup).await?;
        let launch_home = server
            .store
            .bound_path()
            .expect("verified Codex home")
            .to_owned();
        let cwd = request.cwd.clone();
        let environment = server.environment.clone();
        bounded_fs(hook_label!("sqlite-home"), startup, move || {
            super::store::verify_sqlite_home(
                &requirements,
                &sqlite_home,
                &environment,
                &cwd,
                &launch_home,
            )
        })
        .await?;

        if let Some(family) = &request.family {
            let model = connection.resolve_family(&family.name, request.selection.effort.as_deref(), startup).await?;
            let _ = family.resolved.set(model.clone());
            request.selection.model = Some(model);
        }
        let (method, mut params) = connection.settings.request(
            request.selection.model.as_deref(),
            request.selection.effort.as_deref(),
        );
        let guarded_start = request.resume.is_none() && !request.trust_workspace;
        if guarded_start {
            // Codex uses the process directory when cwd is omitted. Its native
            // auto-trust branch requires an explicit request cwd.
            // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/request_processors/thread_processor.rs#L1440-L1477
            params.as_object_mut().expect("thread params").remove("cwd");
        }
        if request.ephemeral {
            params["ephemeral"] = json!(true);
        }
        Self::verify_store(
            &connection.home,
            &server.store,
            hook_label!("store-open"),
            startup,
        )
        .await?;
        if events.collect_usage && let Some(thread) = request.resume.as_deref() {
            connection.resume_usage = Some(ResumeUsage::new(thread));
        }
        let opened = connection
            .call(method, params, startup, request.resume.as_deref())
            .await?;
        connection
            .settings
            .attest(&opened)
            .map_err(AttestationRefusal::failure)?;
        connection.chat_account.openai_route = super::openai_route(&opened);
        connection.confirm_account();
        if request.ephemeral
            && (opened["thread"]["ephemeral"] != true
                || opened["thread"].get("path") != Some(&Value::Null))
        {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex did not attest an ephemeral thread.",
            )
            .with_reason("session_retention_mismatch")
            .into());
        }
        let thread = opened["thread"]["id"]
            .as_str()
            .filter(|id| {
                is_session_id(id) && request.resume.as_deref().is_none_or(|resume| id == &resume)
            })
            .ok_or_else(|| Failure::protocol("Codex returned an invalid session ID."))?;
        connection.thread = thread.to_owned();
        if let Some(baseline) = connection.resume_usage.as_mut() {
            baseline.confirm(&opened["thread"]);
        } else if !connection.configured && request.resume.is_some() {
            connection.interactive_usage.expect_replay();
        } else if (!connection.configured || events.collect_usage)
            && request.resume.is_none()
            && opened["thread"]["turns"].as_array().is_some_and(Vec::is_empty)
        {
            connection.empty_baseline = Totals::EMPTY_THREAD;
            connection.interactive_usage.seed(Totals::EMPTY_THREAD);
        }
        if let Some(error) = connection.early_settings.remove(thread) {
            return Err(error.failure().into());
        }
        connection.early_settings.clear();
        let environments = &opened["thread"]["environments"];
        if !environments.is_null() {
            connection
                .settings
                .attest_locality(environments)
                .map_err(AttestationRefusal::failure)?;
        }
        // The native decision can change while the provider opens the thread.
        connection.check_trust(request, server, startup).await?;
        process::check_deadline(startup)?;
        let effective = ModelSelection {
            model: opened["model"].as_str().map(str::to_owned),
            effort: opened["reasoningEffort"].as_str().map(str::to_owned),
        };
        if request.family.is_some() && (request.selection.model != effective.model
            || request.selection.effort.as_ref().is_some_and(|effort| Some(effort) != effective.effort.as_ref()))
        {
            return Err(Failure::new(crate::model_catalog::MISMATCH, "Codex did not attest the resolved model and requested effort.").into());
        }
        if effective.model.as_deref().is_none_or(str::is_empty) {
            return Err(Failure::protocol("Codex returned an invalid effective model.").into());
        }
        if server.configured
            && request.selection.model.is_some()
            && request.selection.model != effective.model
        {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex reported a different effective model.",
            )
            .with_reason("model_mismatch")
            .into());
        }
        if request.ephemeral
            && request.selection.effort.is_some()
            && request.selection.effort != effective.effort
        {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex reported a different effective effort.",
            )
            .with_reason("effort_mismatch")
            .into());
        }
        if request.generation > 1 && request.selection != effective {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex changed the model or effort during reopen.",
            )
            .into());
        }
        connection.model = json!(effective.model);
        request.selection = effective;
        connection.title = string_value(&opened["thread"]["name"]);
        let experimental = connection.probe_experimental_transport(startup).await?;
        connection.command_scope_visible = command_requirements_allow && experimental;
        if server.configured && !experimental {
            let [major, minor, patch] = crate::compat::CODEX_CONFIGURED_MINIMUM;
            return Err(Failure::new(
                "unsupported_setting",
                format!(
                    "Codex {CONFIGURED_FEATURE} requires experimentalApi on app-server. Use a compatible Codex CLI {major}.{minor}.{patch} or newer.",
                ),
            )
            .into());
        }
        if request.resume.is_some() || environments.is_null() {
            connection
                .attest_loaded_thread(&request.cwd, startup)
                .await?;
        }
        if let Some(title) = request.title.take() {
            let result = connection
                .call(
                    "thread/name/set",
                    connection.name_params(&title),
                    startup,
                    None,
                )
                .await?;
            name_ack(&result)?;
            connection.title = json!(title.trim());
            connection.title_set = true;
        }
        Ok(connection)
    }

    async fn attest_loaded_thread(&mut self, cwd: &Path, startup: Instant) -> Result<()> {
        // A cold resume can return stored metadata without an environment selection.
        // Read the loaded thread on this connection before accepting any prompt.
        let loaded = self
            .call(
                "thread/read",
                json!({"threadId": self.thread, "includeTurns": false}),
                startup,
                None,
            )
            .await?;
        let thread = &loaded["thread"];
        if thread["id"] != self.thread || !matches_cwd(&thread["cwd"], cwd) {
            return Err(AttestationRefusal::Locality.failure().into());
        }
        self.settings
            .attest_locality(&thread["environments"])
            .map_err(|error| error.failure().into())
    }

    async fn verify_store(
        home: &Path,
        store: &Store,
        stage: &'static str,
        until: Instant,
    ) -> Result<()> {
        let home = home.to_owned();
        let store = store.clone();
        bounded_fs(stage, until, move || store.verify_reported(&home)).await
    }

    async fn check_trust(
        &mut self,
        request: &NativeSession,
        server: &AppServer,
        startup: Instant,
    ) -> Result<Value> {
        let (method, params) = trust::config_read(&request.cwd)?;
        let config = self.call(method, params, startup, None).await?;
        let sqlite_home = config["config"]["sqlite_home"].clone();
        let cwd = request.cwd.clone();
        let environment = server.environment.clone();
        let decision = bounded_fs(hook_label!("trust"), startup, move || {
            trust::resolve(&config, &cwd, &environment).map_err(|error| match error {
                trust::TrustReadError::InvalidConfig => {
                    Failure::protocol("Codex returned invalid workspace trust settings.")
                }
                trust::TrustReadError::InspectRoot(error)
                    if error.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    Failure::new(
                        "permission_denied",
                        "The core could not inspect the Codex workspace.",
                    )
                }
                _ => Failure::new(
                    "core_error",
                    "The core could not determine Codex workspace trust.",
                ),
            })
        })
        .await?;
        decision.authorize(request.trust_workspace).map_err(|_| {
            let message = if self.configured {
                "Codex user configuration requires an already trusted workspace. Review workspace trust in Codex before requesting permissions=\"user_cli\"."
            } else {
                "Codex workspace trust is required."
            };
            Failure::new("unsupported_setting", message).with_reason("workspace_untrusted")
        })?;
        Ok(sqlite_home)
    }

    fn report(&self, request: &NativeSession) -> Value {
        json!({
            "native_session_id": self.thread, "state": "attested",
            "approval_mode": request.mode, "model": self.model, "cwd": request.cwd,
            "title": self.title, "title_source": self.title_source(),
        })
    }

    fn title_source(&self) -> &'static str {
        if self.title_set {
            "set"
        } else if self.title.is_null() {
            "unknown"
        } else {
            "provider"
        }
    }

    fn name_params(&self, title: &str) -> Value {
        json!({"threadId":self.thread,"name":title})
    }

    async fn resolve_family(&mut self, family: &str, effort: Option<&str>, startup: Instant) -> Result<String> {
        self.reader.set_budget(Some(crate::model_catalog::REPLY_BUDGET));
        let result = self.read_family_catalog(family, effort, startup).await;
        self.reader.set_budget(None);
        result
    }

    async fn read_family_catalog(&mut self, family: &str, effort: Option<&str>, startup: Instant) -> Result<String> {
        use crate::model_catalog::{CodexCatalog, unavailable};
        let deadline = startup.min(Instant::now() + Duration::from_secs(5));
        let mut catalog = CodexCatalog::default();
        let mut cursor = None;
        loop {
            let page = self.call("model/list", CodexCatalog::params(cursor.as_deref(), false), deadline, None).await
                .map_err(|error| {
                    if matches!(error.code(), Some("cancelled" | "auth_required" | "subscription_required"))
                        || Instant::now() >= startup { error }
                    else { unavailable().into() }
                })?;
            cursor = catalog.page(&page)?;
            if cursor.is_none() {
                return Ok(catalog.resolve(family, effort)?);
            }
        }
    }

    async fn call(
        &mut self,
        method: &'static str,
        params: Value,
        startup: Instant,
        resume: Option<&str>,
    ) -> Result<Value> {
        process::check_deadline(startup)?;
        let deadline = startup.min(Instant::now() + CONTROL_TIMEOUT);
        let pending = self.request(method, params)?;
        timeout_at(deadline, self.wait_for_response(method, &pending))
            .await
            .map_err(|_| {
                if deadline == startup {
                    exchange_failure(method, ExchangeError::Timeout)
                } else {
                    control_timeout()
                }
            })??
            .map_err(|error| {
                if method == "thread/read" {
                    AttestationRefusal::Locality.failure().into()
                } else {
                    remote_failure(&error, resume).into()
                }
            })
    }

    async fn wait_for_response(
        &mut self,
        method: &'static str,
        pending: &RequestId,
    ) -> Result<std::result::Result<Value, RemoteError>> {
        loop {
            let message = self.receive(method).await?;
            self.observe_settings(&message)?;
            match message {
                Message::Response { id, result } if &id == pending => return Ok(Ok(result)),
                Message::Error { id, error } if &id == pending => return Ok(Err(error)),
                Message::Request { id, method, params } => {
                    self.server_request(id, &method, params.unwrap_or(Value::Null), None)
                        .await?;
                }
                Message::Notification { method, params: Some(params) } => {
                    self.observe_idle_usage(&method, &params);
                }
                Message::Notification { .. } => {}
                _ => return Err(exchange_failure(method, ExchangeError::UnexpectedResponse).into()),
            }
        }
    }

    async fn probe_experimental_transport(&mut self, startup: Instant) -> Result<bool> {
        // This read-only catalog RPC checks the initialized connection bit.
        // App Server copies that same bit into the outbound permission filter.
        // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server-protocol/src/protocol/common.rs#L1284-L1289
        // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/message_processor.rs#L1017-L1024
        // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/lib.rs#L1234-L1253
        let method = "collaborationMode/list";
        let id = self.request(method, json!({}))?;
        // Configured launches require this reply, so use their startup budget.
        // Chat can continue with scoped approvals disabled on older servers.
        let until = if self.configured {
            startup
        } else {
            startup.min(Instant::now() + Duration::from_secs(1))
        };
        match timeout_at(until, self.wait_for_response(method, &id)).await {
            Ok(result) => Ok(result?.is_ok_and(|value| value["data"].is_array())),
            Err(_) => {
                // Older servers can leave an unknown RPC unanswered.
                self.expired_probe = Some(id);
                process::check_deadline(startup)?;
                Ok(false)
            }
        }
    }

    fn request(&mut self, method: &'static str, params: Value) -> Result<RequestId> {
        self.writer
            .request(method, params)
            .map_err(|error| exchange_failure(method, ExchangeError::Write(error)).into())
    }

    async fn receive(&mut self, stage: &'static str) -> Result<Message> {
        loop {
            let mut message = rpc::receive_raw(&mut self.reader, &mut self.writer)
                .await
                .and_then(|frame| frame.ok_or(ExchangeError::Eof))
                .map_err(|error| exchange_failure(stage, error))?;
            if matches!(&message, Message::Response { id, .. } | Message::Error { id, .. }
                if self.expired_probe.as_ref() == Some(id))
            {
                self.expired_probe = None;
                continue;
            }
            self.observe_account(&message);
            approvals::cap_permission_request(&mut message);
            return Ok(message);
        }
    }

    /// Collect account evidence for a chat result. A chat accepts any account,
    /// so nothing here refuses or delays it. Configured runs check their own.
    fn observe_account(&mut self, message: &Message) {
        if self.configured {
            return;
        }
        match self.chat_account.consistent(message, &self.thread) {
            Some(true) => self.confirm_account(),
            Some(false) => self.events.account(crate::auth::Evidence::revoke),
            None => {}
        }
    }

    fn confirm_account(&self) {
        if self.chat_account.openai_route && let Some(plan) = &self.chat_account.plan {
            self.events.account(|account| account.confirm(Some(plan)));
        }
    }

    fn observe_settings(&mut self, message: &Message) -> std::result::Result<(), Failure> {
        if let Some(plan) = &self.account_plan {
            account_drift(plan, message)?;
        }
        let expected = self.settings.resume_id.as_deref().unwrap_or(&self.thread);
        if let Message::Notification {
            method,
            params: Some(params),
        } = message
            && method == SETTINGS_UPDATED
            && let Some(thread) = params["threadId"].as_str().filter(|id| is_session_id(id))
            && (expected.is_empty() || expected == thread)
            && let Err(error) = self.settings.attest_update(&params["threadSettings"])
        {
            if !self.thread.is_empty() {
                return Err(error.failure());
            }
            if self.early_settings.len() == 32 && !self.early_settings.contains_key(thread) {
                return Err(Failure::protocol(
                    "Too many Codex settings reports before open.",
                ));
            }
            self.early_settings
                .entry(thread.to_owned())
                .or_insert(error);
        }
        Ok(())
    }

    fn drifted(&self) -> bool {
        self.events.grants_stopped(u64::MAX)
    }

    async fn drive(
        mut self,
        controls: &mut mpsc::Receiver<Control>,
        store: &Store,
        close_by: &std::sync::OnceLock<Instant>,
        diagnostic: Option<&process::CloseDiagnostic>,
    ) -> Result<Next> {
        let mut turn: Option<Turn> = None;
        // A configured turn keeps its authority after it ends, through stdout EOF.
        let mut ended: Option<Turn> = None;
        let mut closing = false;
        let mut approval_changes = self.events.approval_changes();
        #[cfg(debug_assertions)]
        let writer_gate = crate::hooks::exit_gate_directory("codex-approval-write");
        loop {
            if closing {
                if self.events.close_input(|| {}).await? {
                    // The child can observe EOF as soon as the writer shuts down.
                    let until = self
                        .configured
                        .then(|| *close_by.get_or_init(|| one_turn_close(self.events, diagnostic)));
                    self.writer.finish().await.map_err(write_failure)?;
                    if let Some(trace) = diagnostic {
                        trace.record("stdin_eof", None);
                    }
                    if let Some(until) = until {
                        // The worker already consumed this close, so a late failure is
                        // reported here and the connection still closes normally.
                        let late = drain(
                            &mut self.reader,
                            Late {
                                thread: &self.thread,
                                settings: &self.settings,
                                plan: self.account_plan.as_deref(),
                            },
                            ended.as_mut(),
                            self.events,
                            until,
                        );
                        match late.await {
                            Ok(true) => {
                                if let Some(trace) = diagnostic {
                                    trace.record("stdout_eof", None);
                                }
                                return Ok(Next::Drained);
                            }
                            Ok(false) => {}
                            Err(error) => {
                                self.events.send(ProviderEvent::Failed(error.into_failure())).await?;
                            }
                        }
                    }
                    return Ok(Next::Close);
                }
                #[cfg(debug_assertions)]
                if let Some(directory) = &writer_gate {
                    let _ = crate::hooks::touch(&directory.join("cutoff-pending"));
                }
            }
            let control_by = turn
                .as_ref()
                .and_then(|turn| turn.start_by)
                .into_iter()
                .chain(self.rename.as_ref().map(|rename| rename.deadline))
                .min();
            let early_by = self.agents.early.deadline();
            tokio::select! {
                () = tokio::time::sleep_until(early_by.unwrap_or_else(Instant::now)), if early_by.is_some() => {
                    self.expire_early().await?;
                }
                revoked = Turn::revocation(&mut turn) => {
                    if revoked {
                        let id = turn.take().expect("pending start").id;
                        self.events.send(ProviderEvent::FinishedAfterInterrupt(id, "interrupted")).await?;
                    } else {
                        turn.as_mut().expect("pending start").revoked = None;
                    }
                }
                Ok(()) = approval_changes.changed(), if closing => {}
                () = tokio::time::sleep_until(control_by.unwrap_or_else(Instant::now)), if control_by.is_some() => {
                    return Err(control_timeout().into());
                }
                control = controls.recv() => match control {
                    Some(Control::Send { .. } | Control::SetMode { .. } | Control::SetTitle(_))
                        if self.drifted() => {}
                    Some(Control::SetMode { mode, deadline }) if turn.is_none() => {
                        self.writer.finish().await.map_err(write_failure)?;
                        return Ok(Next::Reopen { mode, deadline, thread: self.thread });
                    }
                    Some(Control::Send { turn: id, text }) if turn.is_none() => {
                        let home = self.home.clone();
                        let deadline = Instant::now() + CONTROL_TIMEOUT;
                        let checked = Self::verify_store(&home, store, hook_label!("store-send"), deadline);
                        tokio::pin!(checked);
                        let mut title = None;
                        let send = loop {
                            process::check_deadline(deadline)?;
                            tokio::select! {
                                biased;
                                control = controls.recv() => match control {
                                    Some(Control::Close) | None => {
                                        closing = true;
                                        break false;
                                    }
                                    Some(Control::Interrupt(turn)) if turn == id => {
                                        self.events.send(ProviderEvent::Interrupted(id)).await?;
                                        break false;
                                    }
                                    Some(Control::SetTitle(name)) => title = Some(name),
                                    // A sub-agent can still ask and be stopped.
                                    Some(Control::Approval(dispatch)) => self.reply(dispatch)?,
                                    Some(Control::Interrupt(_)) => self.interrupt_agents().await?,
                                    _ => return Err(unexpected_control().into()),
                                },
                                incoming = self.receive("before turn/start") => {
                                    self.handle(incoming?, None).await?;
                                    if self.drifted() { break false; }
                                },
                                result = &mut checked => {
                                    result?;
                                    break true;
                                }
                            }
                        };
                        if send {
                            let params = json!({
                                "threadId": self.thread,
                                "input": [{"type":"text", "text":text}],
                            });
                            let usage = self.events.collect_usage.then(|| {
                                let baseline = self.resume_usage.take()
                                    .map_or(self.empty_baseline, |resume| resume.totals.final_totals());
                                ThreadUsage::new(baseline)
                            });
                            let (start, revoked) = self.writer.turn_start(params, Arc::clone(self.events), id).map_err(write_failure)?;
                            self.interactive_usage.start();
                            turn = Some(Turn {
                                id, start: Some(start), start_by: Some(Instant::now() + CONTROL_TIMEOUT),
                                revoked: Some(revoked),
                                usage,
                                ..Turn::default()
                            });
                        }
                        if let Some(title) = title.filter(|_| !closing && !self.drifted()) { self.rename(title)?; }
                    }
                    Some(Control::Interrupt(id)) if turn.as_ref().is_some_and(|turn| turn.id == id) => {
                        turn.as_mut().unwrap().interrupt = true;
                        #[cfg(debug_assertions)]
                        if let Some(dir) = crate::hooks::exit_gate_directory("codex-turn-prefix") {
                            let _ = crate::hooks::touch(&dir.join("interrupt-held"));
                        }
                    }
                    Some(Control::Interrupt(id)) if self.drifted() && turn.is_none() => {
                        // Drift can stop a send before there is a native turn to interrupt.
                        self.events.send(ProviderEvent::Interrupted(id)).await?;
                        self.interrupt_agents().await?;
                    }
                    // A stop with no running turn still covers the sub-agents.
                    Some(Control::Interrupt(_)) => self.interrupt_agents().await?,
                    Some(Control::SetTitle(title)) => self.rename(title)?,
                    Some(Control::Approval(dispatch)) => self.reply(dispatch)?,
                    Some(Control::Close) | None => closing = true,
                    _ => return Err(unexpected_control().into()),
                },
                incoming = self.receive("session") => {
                    self.handle(incoming?, turn.as_mut().or(ended.as_mut())).await?;
                },
            }
            if let Some(active) = turn.as_mut() {
                active.interrupt |= self.drifted();
                if active.interrupt
                    && active.interrupt_request.is_none()
                    && let Some(id) = active.native.as_deref()
                {
                    active.interrupt_request = Some(self.request(
                        "turn/interrupt",
                        json!({
                            "threadId": self.thread, "turnId": id,
                        }),
                    )?);
                    #[cfg(debug_assertions)]
                    if let Some(directory) = &writer_gate {
                        let _ = crate::hooks::touch(&directory.join("interrupt-enqueued"));
                    }
                }
                if let Some(event) = active.finished() {
                    let failure = active
                        .failure
                        .take()
                        .filter(|_| active.outcome == Some("failed"));
                    let done = turn.take();
                    if self.configured {
                        ended = done;
                    }
                    self.events.send(event).await?;
                    if let Some(failure) = failure {
                        self.events.send(ProviderEvent::Failed(failure)).await?;
                    }
                }
            }
            // After the parent, so that a stop interrupts it first.
            self.interrupt_agents().await?;
            self.report_unresolved().await?;
        }
    }

    fn reply(&mut self, dispatch: approval::Dispatch) -> Result<()> {
        let pending = self.pending.get(&dispatch.reply.key.request).cloned();
        self.writer
            .approval(Arc::clone(self.events), dispatch, pending)
            .map_err(write_failure)
    }

    fn rename(&mut self, title: String) -> Result<()> {
        let id = self.request("thread/name/set", self.name_params(&title))?;
        self.rename = Some(Rename {
            id,
            title,
            deadline: Instant::now() + CONTROL_TIMEOUT,
        });
        Ok(())
    }

    fn update_title(&mut self, title: Value, set: bool) -> Value {
        self.title = title;
        self.title_set = set;
        json!({"title":self.title,"title_source":self.title_source()})
    }

    async fn handle(&mut self, message: Message, mut turn: Option<&mut Turn>) -> Result<()> {
        if !self.drifted()
            && let Err(error) = self.observe_settings(&message)
        {
            self.events.send(ProviderEvent::Failed(error)).await?;
            #[cfg(debug_assertions)]
            if let Some(dir) = crate::hooks::exit_gate_directory("codex-turn-write") {
                let _ = crate::hooks::touch(&dir.join("revoked"));
            }
            if let Some(turn) = turn {
                for early in std::mem::take(&mut turn.early) {
                    if matches!(early, Message::Request { .. }) {
                        self.handle_confirmed(early, None).await?;
                    } else {
                        turn.early.push(early);
                    }
                }
            }
            return Ok(());
        }
        if self.drifted() && matches!(message, Message::Request { .. }) {
            return self.handle_confirmed(message, None).await;
        }
        if let Some(turn) = turn.as_deref_mut().filter(|turn| turn.start.is_some()) {
            let early = match &message {
                Message::Request {
                    method,
                    params: Some(params),
                    id,
                } if params["threadId"] == self.thread => {
                    Some(params.to_string().len() + method.len() + id.to_json().to_string().len())
                }
                Message::Notification {
                    method,
                    params: Some(params),
                } if params["threadId"] == self.thread
                    && !matches!(
                        method.as_str(),
                        "thread/name/updated" | SETTINGS_UPDATED | reviews::WARNING
                    )
                    && reviews::Phase::from_method(method).is_none_or(|phase| {
                        self.settings.mode == PermissionMode::AutoReview
                            && phase.keep_early(params, &turn.early)
                    }) =>
                {
                    Some(params.to_string().len() + method.len())
                }
                _ => None,
            };
            if let Some(bytes) = early {
                turn.early_bytes += bytes;
                if turn.early_bytes > 2 * 1024 * 1024 || turn.early.len() == 32 {
                    return Err(
                        Failure::protocol("Too many Codex events before turn start.").into(),
                    );
                }
                turn.early.push(message);
                return Ok(());
            }
        }
        self.handle_confirmed(message, turn.as_deref_mut()).await?;
        if let Some(turn) = turn.filter(|turn| turn.start.is_none()) {
            if let Some(native) = turn.native.as_deref() {
                self.agents.remember_turn(native, turn.id);
            }
            for message in std::mem::take(&mut turn.early) {
                self.handle_confirmed(message, Some(turn)).await?;
            }
        }
        Ok(())
    }

    fn observe_idle_usage(&mut self, method: &str, params: &Value) {
        if let Some(resume) = self.resume_usage.as_mut() {
            resume.observe(method, params);
        } else if !self.configured
            && params["threadId"] == self.thread
            && method == "thread/tokenUsage/updated"
            && let Some(native) = usage_turn_id(params)
        {
            // Startup RPCs can read the replay before the session is ready.
            self.interactive_usage.late(native, Totals::app_server(params));
        }
    }

    async fn interactive_sample(&mut self, turn: Option<&Turn>, params: &Value) -> Result<()> {
        let Some(native) = usage_turn_id(params) else {
            return Ok(());
        };
        let total = Totals::app_server(params);
        let active = turn.filter(|turn| !turn.ended());
        if let Some(turn) = active.filter(|turn| turn.matches(params)) {
            let summary = self.interactive_usage.sample(total);
            self.events.send(ProviderEvent::TurnUsage(turn.id, summary)).await?;
        } else if let Some((id, summary)) = self.interactive_usage.late(native, total) {
            let mut data = events::usage(&params["tokenUsage"]["total"]);
            if let Some(summary) = summary {
                data["usage_summary"] = json!(summary);
            }
            self.events.send(ProviderEvent::LateUsage(id, data)).await?;
        } else if let Some(turn) = active {
            let summary = self.interactive_usage.summary(false);
            self.events.send(ProviderEvent::TurnUsage(turn.id, summary)).await?;
        }
        Ok(())
    }

    async fn handle_confirmed(&mut self, message: Message, turn: Option<&mut Turn>) -> Result<()> {
        match message {
            Message::Request { id, method, params } => {
                self.server_request(id, &method, params.unwrap_or(Value::Null), turn.as_deref())
                    .await
            }
            Message::Response { id, result }
                if self.rename.as_ref().is_some_and(|rename| rename.id == id) =>
            {
                name_ack(&result)?;
                let rename = self.rename.take().expect("matching rename");
                let title = self.update_title(json!(rename.title.trim()), true);
                self.events
                    .send(ProviderEvent::TitleResult(Ok(title)))
                    .await?;
                Ok(())
            }
            Message::Error { id, error }
                if self.rename.as_ref().is_some_and(|rename| rename.id == id) =>
            {
                self.rename = None;
                self.events
                    .send(ProviderEvent::TitleResult(Err(remote_failure(
                        &error, None,
                    ))))
                    .await?;
                Ok(())
            }
            Message::Notification {
                method,
                params: Some(params),
            } if params["threadId"] == self.thread => {
                self.observe_spawn(&method, &params, None).await?;
                match method.as_str() {
                    SETTINGS_UPDATED => {}
                    reviews::WARNING
                        if self.settings.mode == PermissionMode::AutoReview && !self.drifted() =>
                    {
                        if let Some(data) = reviews::warning(&params) {
                            self.events
                                .send(ProviderEvent::SessionEvent("notice", data))
                                .await?;
                        }
                    }
                    "serverRequest/resolved" => self.resolved(&params).await?,
                    "thread/name/updated"
                        if params["threadName"].is_null() || params["threadName"].is_string() =>
                    {
                        let title = params["threadName"].clone();
                        // The notification following a successful setter confirms the same name.
                        if title != self.title {
                            let data = self.update_title(title, false);
                            self.events
                                .send(ProviderEvent::SessionEvent("title", data))
                                .await?;
                        }
                    }
                    _ => {
                        let interactive_sample = !self.configured && method == "thread/tokenUsage/updated";
                        if interactive_sample && !self.drifted() {
                            self.interactive_sample(turn.as_deref(), &params).await?;
                        }
                        if let Some(turn) = turn {
                            self.turn_notification(turn, &method, params).await?;
                        } else if !interactive_sample {
                            self.observe_idle_usage(&method, &params);
                        }
                    }
                }
                Ok(())
            }
            Message::Notification {
                method,
                params: Some(params),
            } if self.tracks_agents() && params["threadId"].is_string() => {
                self.child_notification(method, params).await
            }
            Message::Notification { .. } => Ok(()),
            Message::Response { id, .. } | Message::Error { id, .. }
                if self.agents.interrupts.remove(&id) =>
            {
                Ok(())
            }
            message => {
                let turn = turn.ok_or_else(unexpected_response)?;
                turn.receive(message)
            }
        }
    }

    async fn turn_notification(
        &mut self,
        turn: &mut Turn,
        method: &str,
        params: Value,
    ) -> Result<()> {
        if self.configured
            && turn.answer.is_none()
            && let Some(native) = turn.native.as_deref()
        {
            turn.answer = Some(answer::Answer::new(
                &self.thread,
                native,
                self.answer_deltas,
            )?);
        }
        if self.configured && turn.ended() {
            return turn.ended_notification(method, &params, self.events).await;
        }
        if method == "thread/tokenUsage/updated" {
            turn.observe_usage(&params, self.events).await?;
        }
        if method == "turn/completed" {
            if turn.native.as_deref() != Some(turn_id(&params)?) {
                return Ok(());
            }
            let outcome = turn_outcome(&params)?;
            // Interactive turns keep their first outcome while an interrupt is pending.
            if turn.ended() {
                return Ok(());
            }
            if self.configured && outcome == "completed" {
                turn.check_success(&params["turn"]["error"])?;
                if let Some(summary) = turn.usage.as_mut().and_then(ThreadUsage::complete) {
                    self.events.send(ProviderEvent::RunUsage(summary)).await?;
                }
            }
            turn.outcome = Some(outcome);
            self.events.stop_grants(turn.id);
            if !self.configured {
                let completed = outcome == "completed" && params["turn"]["error"].is_null();
                let summary = self.interactive_usage.summary(completed);
                self.interactive_usage.finish(
                    turn.id, turn.native.clone().expect("matching turn"), completed,
                );
                self.events.send(ProviderEvent::TurnUsage(turn.id, summary)).await?;
            }
            if let Some(answer) = turn.answer.as_ref().filter(|_| outcome == "completed") {
                answer.complete(turn.id, self.events).await?;
            }
            // One-turn results carry only failures the adapter reports, so a configured
            // failed outcome is classified here and reported after the bare outcome.
            if self.configured && outcome == "failed" {
                turn.failure = Some(
                    turn_failure(&params["turn"]["error"])
                        .or_else(|| turn.failure.take())
                        .unwrap_or_else(|| {
                            Failure::new("provider_error", "Codex reported a failed turn.")
                        }),
                );
            }
        } else if self.configured && method == "error" {
            // A retried error does not end the turn; a final one explains the failure.
            turn.observe_error(&params)?;
        } else if !self.drifted() && turn.matches(&params) && !turn.ended() {
            if self.settings.mode == PermissionMode::AutoReview
                && let Some(phase) = reviews::Phase::from_method(method)
            {
                if let Some(event) = turn
                    .reviews
                    .project(self.generation, turn.id, phase, &params)
                {
                    self.events.send(event).await?;
                }
                return Ok(());
            }
            if let Some(answer) = turn.answer.as_mut()
                && answer
                    .notification(turn.id, method, &params, self.events, false)
                    .await?
            {
                return Ok(());
            }
            if !self.configured
                && matches!(method, "item/started" | "item/completed")
                && params["item"]["type"] == "contextCompaction"
            {
                self.interactive_usage.ambiguous();
                self.events.send(ProviderEvent::TurnUsage(turn.id, None)).await?;
            }
            self.patch_notification(&mut turn.patches, None, method, &params)
                .await?;
            turn.events
                .notification(turn.id, method, &params, self.events)
                .await?;
        }
        Ok(())
    }

    async fn server_request(
        &mut self,
        id: RequestId,
        method: &str,
        params: Value,
        turn: Option<&Turn>,
    ) -> Result<()> {
        let kind = Kind::from_method(method);
        let key = request_key(&id);
        self.discard_held_request(&id);
        if self.tracks_agents()
            && params["threadId"].as_str().is_some_and(|thread| thread != self.thread)
        {
            return self.child_request(id, method, params, turn, false).await;
        }
        let Some(turn) = turn.filter(|turn| {
            params["threadId"] == self.thread && turn.matches(&params) && !turn.ended()
        }) else {
            // A response containing only a recycled ID can settle the live
            // request. Leave that ID under the confirmed turn's control.
            if self.pending.contains_key(&key) {
                return Ok(());
            }
            return self.refuse_request(&id, method, kind, None).await;
        };
        if self.refuse_drift(&id, method, kind, &params, Some(turn)).await? {
            return Ok(());
        }
        let old = self.events.replace_request(self.generation, &key).await?;
        self.pending.remove(&key);
        let Some(kind) = kind.filter(|kind| {
            // Configured runs forward only command and file approvals.
            !self.configured || matches!(kind, Kind::Command | Kind::File)
        }) else {
            return self.refuse_request(&id, method, kind, Some(turn)).await;
        };
        let asker = Asker {
            turn: turn.id,
            interrupted: turn.interrupt,
            patches: &turn.patches,
            owner: None,
            thread: None,
        };
        self.publish_approval(id, kind, params, old, asker, Some(turn))
            .await
    }

    /// Full access asks only questions. Any other request, of the main agent
    /// or of a sub-agent, shows that the CLI left the mode: refuse and fail.
    async fn refuse_drift(
        &mut self,
        id: &RequestId,
        method: &str,
        kind: Option<Kind>,
        params: &Value,
        turn: Option<&Turn>,
    ) -> Result<bool> {
        let drift = self.settings.mode == PermissionMode::FullAccess
            && (kind.is_some_and(|kind| kind != Kind::Question)
                || approvals::mcp_tool_approval(method, params));
        if !drift {
            return Ok(false);
        }
        // Revoke before waiting for a recycled RPC ID's pending write.
        self.events.stop_grants(u64::MAX);
        let key = request_key(id);
        self.events.replace_request(self.generation, &key).await?;
        self.pending.remove(&key);
        self.refuse_request(id, method, kind, turn).await?;
        self.events
            .send(ProviderEvent::Failed(
                AttestationRefusal::ActionApproval.failure(),
            ))
            .await?;
        Ok(true)
    }

    /// Put one native approval request before the caller, or refuse it.
    async fn publish_approval(
        &mut self,
        id: RequestId,
        kind: Kind,
        params: Value,
        old: crate::session::Replacement,
        asker: Asker<'_>,
        notice_turn: Option<&Turn>,
    ) -> Result<()> {
        let key = request_key(&id);
        if kind == Kind::Command && params.get("kind").is_some_and(|kind| kind != "command") {
            self.writer
                .respond(&id, kind.refusal())
                .map_err(write_failure)?;
            return self.unsupported(kind.method(), notice_turn).await;
        }
        if old != crate::session::Replacement::Vacant {
            // A duplicate RPC identity cannot safely refer to either action.
            return self
                .writer
                .respond(&id, kind.refusal())
                .map_err(write_failure);
        }
        let item = params["itemId"]
            .as_str()
            .filter(|id| crate::protocol::is_wire_id(id));
        let Some(item) = item.filter(|_| !asker.interrupted) else {
            return self
                .writer
                .respond(&id, kind.refusal())
                .map_err(write_failure);
        };
        let preview = kind.preview(&params, asker.patches.get(item), self.command_scope_visible);
        let item = item.to_owned();
        let mut request = approval::Request {
            evidence: None,
            key: approval::Key {
                instance: 0,
                generation: self.generation,
                turn: asker.turn,
                request: key.clone(),
                item: Some(item.clone()),
                owner: asker.owner,
                ticket: None,
            },
            preview,
            credit: None,
        };
        request.evidence = (!approval::over_preview_cap(&params)).then(|| {
            let evidence =
                approval::Evidence::decode("codex", &request.key, params.clone(), &request.preview);
            let proof = self
                .file_scope
                .as_ref()
                .filter(|_| kind == Kind::File)
                .zip(asker.patches.closed(&item))
                .and_then(|(scope, patch)| {
                    scope.qualify(&params, patch, self.generation, asker.turn)
                });
            match proof {
                Some(proof) => evidence.with_qualification(proof),
                None => evidence,
            }
        });
        request.normalize()?;
        self.events.retain_live(self.generation, &mut self.pending);
        let thread = asker.thread.map(str::to_owned);
        self.pending.insert(key, Pending { id, item, kind, thread });
        self.events.send(ProviderEvent::Approval(request)).await?;
        Ok(())
    }

    async fn refuse_request(
        &mut self,
        id: &RequestId,
        method: &str,
        kind: Option<Kind>,
        turn: Option<&Turn>,
    ) -> Result<()> {
        if let Some(kind) = kind {
            return self
                .writer
                .respond(id, kind.refusal())
                .map_err(write_failure);
        }
        match method {
            approvals::ELICITATION => self.writer.respond(id, json!({"action":"decline"})),
            approvals::DYNAMIC => self
                .writer
                .respond(id, json!({"contentItems":[],"success":false})),
            _ => self.writer.method_not_found(id),
        }
        .map_err(write_failure)?;
        self.unsupported(method, turn).await
    }

    async fn withdraw(&mut self, key: &str) -> Result<bool> {
        if self.pending.remove(key).is_none() {
            return Ok(false);
        }
        Ok(!self
            .events
            .withdraw_requests(self.generation, |request| request == key)
            .await?
            .is_empty())
    }

    async fn unsupported(&mut self, method: &str, turn: Option<&Turn>) -> Result<()> {
        let data = json!({"reason":"unsupported_request","method":method});
        let event = match turn {
            Some(turn) => ProviderEvent::Event(turn.id, "notice".into(), data),
            None => ProviderEvent::SessionEvent("notice", data),
        };
        self.events.send(event).await?;
        Ok(())
    }

    async fn patch_notification(
        &mut self,
        patches: &mut approvals::Patches,
        thread: Option<&str>,
        method: &str,
        params: &Value,
    ) -> Result<()> {
        let Some((id, patch)) = approvals::patch_frame(method, params) else {
            return Ok(());
        };
        let Some(id) = id.as_str().filter(|id| crate::protocol::is_wire_id(id)) else {
            return Ok(());
        };
        if method == "item/started" {
            patches.start(id, patch, file_scope::is_closed(params));
        } else {
            patches.update(id, method, patch);
        }
        // A later patch cannot be authorized by an approval for the old preview.
        let changed = self
            .events
            .withdraw_requests(self.generation, |key| {
                self.pending
                    .get(key)
                    .is_some_and(|pending| {
                        pending.item == id
                            && pending.kind == Kind::File
                            && pending.thread.as_deref() == thread
                    })
            })
            .await?;
        for key in changed {
            let pending = self.pending.remove(&key).expect("live native patch");
            self.writer
                .respond(&pending.id, Kind::File.refusal())
                .map_err(write_failure)?;
        }
        Ok(())
    }
}

async fn bounded_fs<T: Send + 'static>(
    stage: &'static str,
    deadline: Instant,
    check: impl FnOnce() -> std::result::Result<T, Failure> + Send + 'static,
) -> Result<T> {
    process::bounded_fs(
        stage,
        deadline,
        "The Codex filesystem lookup could not finish.",
        check,
    )
    .await
}

mod children;

#[derive(Default)]
struct Turn {
    id: u64,
    start: Option<RequestId>,
    start_by: Option<Instant>,
    revoked: Option<oneshot::Receiver<()>>,
    native: Option<String>,
    outcome: Option<&'static str>,
    interrupt: bool,
    interrupt_request: Option<RequestId>,
    interrupt_ack: bool,
    patches: approvals::Patches,
    events: events::TurnEvents,
    reviews: reviews::Reviews,
    answer: Option<answer::Answer>,
    /// A configured turn's classified failure: from a final `error` notification,
    /// then from the failed outcome itself.
    failure: Option<Failure>,
    early: Vec<Message>,
    early_bytes: usize,
    usage: Option<ThreadUsage>,
}

impl Turn {
    async fn observe_usage(&mut self, params: &Value, events: &ProviderEvents) -> Result<()> {
        if self.matches(params)
            && let Some(summary) = self.usage.as_mut().and_then(|usage| usage.observe(Totals::app_server(params)))
        {
            events.send(ProviderEvent::RunUsage(summary)).await?;
        }
        Ok(())
    }

    fn observe_error(&mut self, params: &Value) -> Result<()> {
        if !self.matches(params) {
            return Ok(());
        }
        let retry = params["willRetry"]
            .as_bool()
            .filter(|_| params["error"].is_object())
            .ok_or_else(|| Failure::protocol("Codex returned an invalid turn error."))?;
        if !retry {
            self.failure.get_or_insert_with(|| {
                turn_failure(&params["error"]).unwrap_or_else(|| {
                    Failure::new(
                        "provider_error",
                        "Codex reported a nonretryable turn error.",
                    )
                })
            });
            if self.outcome == Some("completed") {
                return self.check_success(&Value::Null);
            }
        }
        Ok(())
    }

    fn check_success(&self, error: &Value) -> Result<()> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone().into());
        }
        if !error.is_null() {
            return Err(Failure::protocol("Codex reported an error on a completed turn.").into());
        }
        Ok(())
    }
    async fn revocation(turn: &mut Option<Self>) -> bool {
        match turn.as_mut().and_then(|turn| turn.revoked.as_mut()) {
            Some(revoked) => revoked.await.is_ok(),
            None => std::future::pending().await,
        }
    }

    fn matches(&self, params: &Value) -> bool {
        self.native
            .as_ref()
            .is_some_and(|id| params["turnId"] == *id)
    }

    fn ended(&self) -> bool {
        self.outcome.is_some()
    }

    fn receive(&mut self, message: Message) -> Result<()> {
        match message {
            Message::Response { id, result } if self.start.as_ref() == Some(&id) => {
                self.start = None;
                self.start_by = None;
                let native = turn_id(&result)?;
                self.native = Some(native.to_owned());
            }
            Message::Response { id, .. } if self.interrupt_request.as_ref() == Some(&id) => {
                self.interrupt_ack = true;
            }
            Message::Error { id, error }
                if self.interrupt_request.as_ref() == Some(&id)
                    && error.code == -32600
                    && error.message == "no active turn to interrupt" =>
            {
                self.interrupt_ack = true;
            }
            Message::Error { id, error }
                if self.start.as_ref() == Some(&id)
                    || self.interrupt_request.as_ref() == Some(&id) =>
            {
                return Err(remote_failure(&error, None).into());
            }
            _ => return Err(unexpected_response().into()),
        }
        Ok(())
    }

    /// After a configured turn ends, only identical reports are harmless: another
    /// outcome, a changed completed item or a new assistant item fails the run.
    async fn ended_notification(
        &mut self,
        method: &str,
        params: &Value,
        events: &ProviderEvents,
    ) -> Result<()> {
        if method == "turn/completed" {
            if self.native.as_deref() == Some(turn_id(params)?) {
                let outcome = turn_outcome(params)?;
                if self.outcome != Some(outcome) {
                    return Err(
                        Failure::protocol("Codex reported conflicting turn completions.").into(),
                    );
                }
                if outcome == "completed" {
                    self.check_success(&params["turn"]["error"])?;
                }
            }
        } else if method == "thread/tokenUsage/updated" {
            self.observe_usage(params, events).await?;
        } else if method == "error" {
            self.observe_error(params)?;
        } else if self.matches(params)
            && let Some(answer) = self.answer.as_mut()
        {
            answer
                .notification(self.id, method, params, events, true)
                .await?;
        }
        Ok(())
    }

    fn finished(&self) -> Option<ProviderEvent> {
        if self.interrupt && !self.interrupt_ack {
            return None;
        }
        Some(ProviderEvent::Finished(self.id, self.outcome?))
    }
}

fn usage_turn_id(params: &Value) -> Option<&str> {
    params["turnId"].as_str().filter(|id| crate::protocol::is_wire_id(id))
}

pub(super) fn turn_id(value: &Value) -> Result<&str> {
    value["turn"]["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .ok_or_else(|| Failure::protocol("Codex returned an invalid turn ID.").into())
}

/// Configured runs settle within the one-turn close budget, so the exit and
/// settlement verdict lands before the session's own drain deadline.
fn one_turn_close(events: &ProviderEvents, diagnostic: Option<&process::CloseDiagnostic>) -> Instant {
    if let Some(trace) = diagnostic {
        trace.record("close_started", None);
    }
    close_deadline(Instant::now(), events.graceful_close_deadline(), diagnostic.is_some())
}

fn close_deadline(now: Instant, graceful: Option<Instant>, diagnostic: bool) -> Instant {
    if diagnostic {
        let budget = now + process::CODEX_CLOSE_OBSERVATION;
        return graceful.map_or(budget, |until| until.min(budget));
    }
    let Some(until) = graceful else {
        return now + process::ONE_TURN_CLOSE;
    };
    // A late worker still needs time to clean up and publish its verdict.
    (now + process::CODEX_ONE_TURN_CLOSE).min(until - CLOSE_GRACE / 2)
}

#[cfg(test)]
#[test]
fn configured_codex_close_deadline_reserves_verdict_time() {
    let now = Instant::now();
    let until = now + process::CODEX_ONE_TURN_CLOSE + CLOSE_GRACE;
    assert_eq!(close_deadline(now, Some(until), false), now + process::CODEX_ONE_TURN_CLOSE);
    assert_eq!(close_deadline(now + CLOSE_GRACE, Some(until), false), until - CLOSE_GRACE / 2);
    assert_eq!(close_deadline(now, None, false), now + process::ONE_TURN_CLOSE);
    assert_eq!(close_deadline(now, Some(until), true), until);
    assert_eq!(close_deadline(now, None, true), now + process::CODEX_CLOSE_OBSERVATION);
}

/// What Codex tells a chat about its account, which the chat never asks for.
#[derive(Default)]
struct ChatAccount {
    plan: Option<String>,
    /// The opened thread uses the OpenAI provider that the account belongs to.
    openai_route: bool,
}

impl ChatAccount {
    /// Whether `message` agrees with one subscription, or `None` if it says
    /// nothing about the account.
    fn consistent(&mut self, message: &Message, thread: &str) -> Option<bool> {
        let accepted = |failure: Option<Failure>| {
            failure.is_none_or(|failure| !crate::auth::invalidates_source(failure.code))
        };
        let (method, params) = match message {
            Message::Notification { method, params } => {
                (method.as_str(), params.as_ref().unwrap_or(&Value::Null))
            }
            // The session can stop before it reports a rejected request.
            Message::Error { error, .. } => {
                return (!accepted(Some(remote_failure(error, None)))).then_some(false);
            }
            _ => return None,
        };
        match method {
            "account/updated" | "account/login/completed" => Some(match &self.plan {
                Some(plan) => account_drift(plan, message).is_ok(),
                None => {
                    self.plan = (method == "account/updated")
                        .then(|| crate::auth::codex_reported_plan(params))
                        .flatten();
                    self.plan.is_some()
                }
            }),
            _ if params["threadId"] != thread => None,
            SETTINGS_UPDATED => Some(
                params["threadSettings"]
                    .get("modelProvider")
                    .is_none_or(|provider| provider == "openai"),
            ),
            "turn/completed" => Some(accepted(turn_failure(&params["turn"]["error"]))),
            "error" if params["willRetry"] != true => Some(accepted(turn_failure(&params["error"]))),
            _ => None,
        }
    }
}

/// Configured runs keep the account `account/read` proved. Any other account
/// report fails closed, through the same path as settings drift.
pub(super) fn account_drift(plan: &str, message: &Message) -> std::result::Result<(), Failure> {
    let Message::Notification { method, params } = message else {
        return Ok(());
    };
    let params = params.as_ref().unwrap_or(&Value::Null);
    match method.as_str() {
        "account/updated"
            if params["authMode"] == "chatgpt"
                && params["planType"]
                    .as_str()
                    .is_some_and(|reported| reported.eq_ignore_ascii_case(plan)) =>
        {
            Ok(())
        }
        "account/updated" if params["authMode"].is_null() => Err(Failure::new(
            "auth_required",
            "Codex signed out during this run. Sign in using the provider CLI and retry.",
        )),
        "account/updated" | "account/login/completed" => Err(account_changed()),
        _ => Ok(()),
    }
}

pub(super) fn account_changed() -> Failure {
    Failure::new(
        "subscription_required",
        "Codex reported a different account during this run.",
    )
}

/// The connection checks a configured drain still applies after stdin closed.
struct Late<'a> {
    thread: &'a str,
    settings: &'a ThreadSettings,
    plan: Option<&'a str>,
}

/// Read stdout after a configured run closed stdin, through EOF before the close
/// deadline. Account and settings reports keep their live checks; other reports
/// must agree with the ended turn; a request can no longer be refused.
/// Return true on EOF and false after reporting close budget expiry.
async fn drain(
    reader: &mut rpc::Reader<BufReader<ChildOutput>>,
    late: Late<'_>,
    mut ended: Option<&mut Turn>,
    events: &ProviderEvents,
    until: Instant,
) -> Result<bool> {
    loop {
        let Ok(frame) = timeout_at(until, reader.next()).await else {
            // Unvalidated output, even an unfinished frame, cannot end in success.
            events.send(ProviderEvent::RunCloseFailed(Failure::protocol(
                "Codex App Server output did not end within the close budget.",
            ))).await?;
            return Ok(false);
        };
        let message =
            frame.map_err(|error| exchange_failure("drain", ExchangeError::Read(error)))?;
        let Some(message) = message else {
            return Ok(true);
        };
        if let Some(plan) = late.plan {
            account_drift(plan, &message)?;
        }
        match message {
            Message::Request { .. } => {
                return Err(
                    Failure::protocol("Codex sent a request after its input closed.").into(),
                );
            }
            Message::Notification {
                method,
                params: Some(params),
            } if params["threadId"] == late.thread => {
                if method == SETTINGS_UPDATED {
                    late.settings
                        .attest_update(&params["threadSettings"])
                        .map_err(AttestationRefusal::failure)?;
                } else if let Some(turn) = ended.as_deref_mut() {
                    turn.ended_notification(&method, &params, events).await?;
                }
            }
            _ => {}
        }
    }
}

/// Classify a native turn error by its structured kind, then by its message.
/// Only fixed public messages leave; the provider's text stays private.
pub(super) fn turn_failure(error: &Value) -> Option<Failure> {
    typed_turn_failure(error)
        .or_else(|| error["message"].as_str().and_then(super::super::recognized_error))
}

/// The half of a turn error that Codex types, without reading its prose.
pub(super) fn typed_turn_failure(error: &Value) -> Option<Failure> {
    let info = &error["codexErrorInfo"];
    let status = info
        .as_object()
        .and_then(|kinds| kinds.values().next())
        .and_then(|kind| kind["httpStatusCode"].as_u64());
    let phrase = match (info.as_str(), status) {
        (
            Some(
                "usageLimitExceeded"
                | "rateLimitExceeded"
                | "apiKeySpendLimitExceeded"
                | "projectSpendLimitExceeded"
                | "organizationSpendLimitExceeded"
                | "gatewaySpendLimitExceeded",
            ),
            _,
        )
        | (_, Some(429)) => Some("usage limit"),
        (Some("unauthorized"), _) | (_, Some(401)) => Some("unauthorized"),
        _ => None,
    };
    phrase.and_then(super::super::recognized_error)
}

pub(super) fn turn_outcome(params: &Value) -> Result<&'static str> {
    match params["turn"]["status"].as_str() {
        Some("completed") => Ok("completed"),
        Some("interrupted") => Ok("interrupted"),
        Some("failed") => Ok("failed"),
        _ => Err(Failure::protocol("Codex returned an invalid turn outcome.").into()),
    }
}

fn string_value(value: &Value) -> Value {
    value.as_str().map_or(Value::Null, |value| json!(value))
}

fn request_key(id: &RequestId) -> String {
    id.to_json().to_string()
}

fn command_requirements_allow(result: &Value) -> bool {
    // Managed requirements can override either flag pinned by launch().
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/core/src/config/managed_features.rs#L193-L205
    // This RPC loads fresh config, so the request itself must also expose
    // its scope even when the requirements here appear safe.
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/config_manager_service.rs#L203-L215
    let Some(requirements) = result.get("requirements") else {
        return false;
    };
    if requirements.is_null() {
        return true;
    }
    match requirements.get("featureRequirements") {
        Some(Value::Null) => true,
        Some(Value::Object(features)) => features.iter().all(|(feature, enabled)| {
            enabled.is_boolean()
                && !(matches!(
                    feature.as_str(),
                    "exec_permission_approvals" | "request_permissions_tool"
                ) && *enabled == true)
        }),
        _ => false,
    }
}

fn name_ack(result: &Value) -> Result<()> {
    if !result.is_object() {
        return Err(unexpected_response().into());
    }
    Ok(())
}

fn write_failure(error: std::io::Error) -> Error {
    exchange_failure("session", ExchangeError::Write(error)).into()
}

fn unexpected_control() -> Failure {
    Failure::new(
        "core_error",
        "Codex received an unexpected session control.",
    )
}

pub(super) fn unexpected_response() -> Failure {
    Failure::protocol("Codex returned an unexpected App Server response.")
}

fn control_timeout() -> Failure {
    Failure::new("provider_error", "A Codex App Server request timed out.")
}

fn exchange_failure(stage: &'static str, error: ExchangeError) -> Failure {
    let (code, problem) = match error {
        ExchangeError::Timeout => ("timeout", "timed out"),
        ExchangeError::Read(rpc::ReadError::Io(..)) => ("provider_error", "could not read stdout"),
        ExchangeError::Write(..) => ("provider_error", "could not write stdin"),
        ExchangeError::Eof => ("provider_error", "reached end of stdout"),
        ExchangeError::InitializeRejected(..) => ("provider_error", "was rejected"),
        ExchangeError::Read(rpc::ReadError::InvalidMessage) => {
            ("protocol_error", "returned an invalid JSON-RPC frame")
        }
        ExchangeError::Read(rpc::ReadError::LineTooLong) => {
            ("protocol_error", "returned an oversized JSON-RPC frame")
        }
        ExchangeError::Read(rpc::ReadError::UnterminatedLine) => {
            ("protocol_error", "returned an unterminated JSON-RPC frame")
        }
        ExchangeError::InvalidInitializeResult => {
            ("protocol_error", "returned invalid handshake fields")
        }
        ExchangeError::UnexpectedResponse => ("protocol_error", "returned an unexpected response"),
    };
    Failure::new(code, format!("Codex App Server {stage} {problem}."))
}

pub(super) fn remote_failure(error: &RemoteError, resume: Option<&str>) -> Failure {
    if error.code == -32600
        && resume
            .is_some_and(|id| error.message == format!("thread {id} already has an active writer"))
    {
        return Failure::new(
            "session_busy",
            "Another Codex process is writing to this session.",
        );
    }
    resume
        .filter(|_| error.code == -32600)
        .and_then(|id| missing_session_failure(Provider::Codex, &error.message, id))
        .or_else(|| super::super::recognized_error(&error.message))
        .unwrap_or_else(|| Failure::new("provider_error", "Codex rejected an App Server request."))
}

#[cfg(test)]
mod chat_account_tests {
    use super::*;

    #[test]
    fn a_rejected_request_contradicts_the_account_only_for_its_sign_in() {
        for (text, expected) in [
            ("401 Unauthorized", Some(false)),
            ("no active turn to interrupt", None),
        ] {
            let frame = json!({"id":7,"error":{"code":-32603,"message":text}}).to_string();
            let message = Message::decode(frame.as_bytes()).unwrap();
            assert_eq!(ChatAccount::default().consistent(&message, "thread"), expected, "{text}");
        }
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn resumed_baseline_requires_ordered_evidence_before_or_after_confirmation() {
        let sample = |thread, turn, input| {
            json!({
                "threadId":thread, "turnId":turn, "tokenUsage":{"total":{"inputTokens":input}},
            })
        };
        let done = json!({"threadId":"thread","turn":{"id":"previous","status":"completed"}});
        let resumed = json!({"id":"thread","turns":[{"id":"previous","status":"completed"}]});
        let update = "thread/tokenUsage/updated";
        for early in [false, true] {
            let mut resume = ResumeUsage::new("thread");
            resume.observe(update, &sample("thread", "previous", 90));
            if !early {
                resume.confirm(&resumed);
            }
            resume.observe(update, &json!({
                "threadId":"thread","turnId":"previous",
                "tokenUsage":{"total":{"inputTokens":100,"outputTokens":2}},
            }));
            assert_eq!(resume.totals.final_totals(), Totals::default());
            resume.observe("turn/completed", &done);
            resume.observe(update, &sample("thread", "previous", 100));
            let regressing = json!({
                "threadId":"thread","turnId":"previous",
                "tokenUsage":{"total":{"inputTokens":100,"outputTokens":1}},
            });
            resume.observe(update, &regressing);
            resume.observe(update, &sample("wrong-thread", "previous", 999));
            resume.observe(update, &sample("thread", "wrong-turn", 999));
            assert_eq!(resume.totals.final_totals(), Totals::default());
            resume.observe(update, &sample("thread", "previous", 110));
            resume.observe(update, &json!({
                "threadId":"thread","turnId":"previous",
                "tokenUsage":{"total":{"inputTokens":111,"outputTokens":3}},
            }));
            let output_only = json!({
                "threadId":"thread","turnId":"previous",
                "tokenUsage":{"total":{"outputTokens":3}},
            });
            resume.observe(update, &output_only);
            for input in 112..=150 {
                resume.observe(update, &json!({
                    "threadId":"thread","turnId":"previous",
                    "tokenUsage":{"total":{"inputTokens":input,"outputTokens":3}},
                }));
            }
            resume.observe(update, &output_only);
            if !early {
                assert_eq!(resume.totals.final_totals(), Totals::app_server(&json!({
                    "tokenUsage":{"total":{"inputTokens":150,"outputTokens":3}},
                })));
            }
            resume.observe(update, &sample("thread", "previous", 151));
            resume.observe(update, &output_only);
            if early {
                resume.confirm(&resumed);
            }
            let baseline = resume.totals.final_totals();
            assert_eq!(
                baseline,
                Totals::app_server(&sample("thread", "previous", 151))
            );
            let current = ThreadUsage::new(baseline)
                .observe(Totals::app_server(&json!({
                    "tokenUsage":{"total":{"inputTokens":153,"outputTokens":4}},
                })))
                .unwrap();
            assert_eq!(current.current.input_tokens, Some(2));
            assert_eq!(current.current.output_tokens, None);
        }
    }
}
