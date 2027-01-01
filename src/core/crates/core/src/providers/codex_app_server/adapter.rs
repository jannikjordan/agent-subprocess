mod account;
mod child_view;
mod children;
mod close;
mod compact;
mod exchange;
mod failures;
mod messages;
mod open;
mod requests;
mod resume;
mod serve;
mod start;
mod title;
mod turn;

use crate::system::policy::LocalOnly;
pub(super) use account::{account_changed, account_drift};
pub(super) use failures::{
    http_status, remote_failure, turn_failure, turn_outcome, typed_turn_failure, unexpected_response,
};
pub(super) use turn::turn_id;

use crate::system::process::StartGate;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Duration, Instant, timeout_at};
use crate::base::failure::{Error, Failure, Result};
use crate::providers::launch::codex::{CODEX_SUBAGENTS_DISABLED, config_args};
use crate::providers::{Provider, is_session_id, missing_session_failure};
use crate::rules::sub_agents::SubAgents;
use crate::run::operation::{check_executable, check_platform, find_installation};
use crate::run::run_usage::{CumulativeUsage, InteractiveUsage, ThreadUsage, Totals};
use crate::session::approval::Owner;
use crate::session::one_turn::CodexSettings;
use crate::session::{
    Adapter, CLOSE_GRACE, CONTROL_QUEUE, CONTROL_TIMEOUT, Control, OpenSession, ProviderEvent,
    ProviderEvents, Transport, approval, control_deadline, transport,
};
use crate::system::claims::Store;
use crate::system::process::{self, ChildInput, ChildOutput, Spec, Stop};
use crate::wire::protocol::ModelSelection;
use crate::providers::{compaction, context};
use super::{
    AttestationRefusal, PermissionMode, SETTINGS_UPDATED, ThreadSettings, answer, approvals,
    attest_requirements, events, file_scope, launch, matches_cwd, openai_route, reviews, rpc, store,
    trust,
};
use account::ChatAccount;
use approvals::{Kind, Pending};
use close::{Late, drain, one_turn_close};
use failures::*;
use requests::request_key;
use resume::ResumeUsage;
use rpc::{ExchangeError, Message, Received, RemoteError, RequestId};
use title::Rename;
use turn::{Turn, usage_turn_id};
use compact::{KnownTurns, Requested};

pub(super) struct AppServer {
    argv: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
    store: Store,
    /// A configured one-turn run: ordinary sources, existing trust and stricter attestation.
    configured: bool,
    settings: CodexSettings,
    local_only: LocalOnly,
}

pub(crate) async fn prepare(
    request: &OpenSession,
    stop: &Stop,
    startup: Instant,
) -> std::result::Result<impl Adapter + use<>, Failure> {
    let mut launch = launch();
    launch.args.extend(config_args(sub_agent_settings(request.sub_agents)));
    prepare_with(request, stop, startup, launch, None).await
}

/// Prepare the configured route after ordinary-source screening.
pub(crate) async fn prepare_configured(
    request: &OpenSession,
    settings: CodexSettings,
    stop: &Stop,
    startup: Instant,
) -> std::result::Result<impl Adapter + use<>, Failure> {
    if !request.ephemeral || request.resume.is_some() || request.trust_workspace {
        return Err(Failure::invalid_frame());
    }
    prepare_with(request, stop, startup, super::configured_launch(), Some(settings)).await
}

async fn prepare_with(
    request: &OpenSession,
    stop: &Stop,
    startup: Instant,
    launch: crate::providers::Launch,
    settings: Option<CodexSettings>,
) -> std::result::Result<AppServer, Failure> {
    let configured = settings.is_some();
    let platform = check_platform()?;
    let executable = request.executable.as_deref();
    check_executable(executable)?;
    let installation = find_installation(
        configured,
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
        return Err(Failure::unsupported(problem));
    }
    if request.ephemeral {
        installation
            .require_ephemeral_session_version()
            .await
            .map_err(Error::into_failure)?;
    }
    if configured {
        installation
            .require_version(crate::install::compat::CODEX_CONFIGURED_MINIMUM, CONFIGURED_FEATURE)
            .await
            .map_err(Error::into_failure)?;
    }
    let environment = request.environment.clone();
    let store = crate::account::folder::store(Provider::Codex, &environment, Path::new(&request.cwd));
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
        settings: settings.unwrap_or_default(),
        local_only: request.local_only,
    })
}

/// The settings the `sub_agents` setting adds. Codex counts the children of a
/// session. It has no depth limit for current models, and an `agents` key a
/// version does not know stops its start, so the core alone counts the depth.
fn sub_agent_settings(sub_agents: SubAgents) -> Vec<String> {
    match sub_agents {
        SubAgents::Native => Vec::new(),
        SubAgents::Off => CODEX_SUBAGENTS_DISABLED.map(str::to_owned).to_vec(),
        SubAgents::On(limits) => vec![format!(
            "agents.max_concurrent_threads_per_session={}",
            limits.max_active
        )],
    }
}

const CONFIGURED_FEATURE: &str = "user configuration (permissions=\"user_cli\")";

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
    /// Screened ordinary sources, rechecked immediately before the App Server spawn.
    screen: Option<Arc<crate::screening::user_cli::screen::Screen>>,
    close_diagnostic: Option<bool>,
    context_events: bool,
    context_window: Option<u64>,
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
            family: self.settings.family.clone().or_else(|| {
                request.family.clone().map(crate::session::one_turn::FamilySelection::new)
            }),
            generation: 1,
            trust_workspace: request.trust_workspace,
            mode: request.mode.clone(),
            resume: request.resume.clone(),
            title: request.title.clone(),
            ephemeral: request.ephemeral,
            screen: self.settings.screen.clone(),
            close_diagnostic: self.settings.close_diagnostic,
            context_events: request.context_events,
            context_window: request.context_window,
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
            events.account(crate::account::auth::Evidence::restart);
            let store = self.store.clone();
            tokio::select! {
                biased;
                command = controls.recv() => return events.closed_before_spawn(command, unexpected_control()).await,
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
                process::with_session_child((spec, StartGate::never_in_local_only(self.local_only, "A Codex chat")), stop, startup, exchange, |next| match next {
                    Next::Close | Next::Drained if self.configured => {
                        Some(*close_by.get_or_init(|| one_turn_close(events, diagnostic)))
                    }
                    Next::Close | Next::Drained => events.graceful_close_deadline(),
                    Next::Reopen { .. } => None,
                }, diagnostic, self.configured);
            let session = report_close(events, stop, self.configured, diagnostic, session.await);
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

/// A configured answer also needs a zero exit and settled descendants. The
/// worker already consumed the close, so a failed verdict is reported here.
async fn report_close(
    events: &ProviderEvents,
    stop: &Stop,
    configured: bool,
    diagnostic: Option<&process::CloseDiagnostic>,
    session: Result<process::Closed<Next>>,
) -> Result<Next> {
    let (next, verdict) = match session? {
        closed if !configured => return Ok(closed.value),
        closed => closed.verdict(stop),
    };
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
    /// Present when the SDK accepts context and compaction events.
    context: Option<context::Readings>,
    /// The resumed thread was last counted under another window.
    stale_window: bool,
    known: KnownTurns,
    agents: children::Children,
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
