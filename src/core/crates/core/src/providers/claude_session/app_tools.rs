//! Claude processes that reach app MCP servers through the core.
//!
//! The core starts each server itself and answers Claude's MCP traffic on the
//! CLI control channel. It verifies the inventory before it releases the prompt.

mod calls;
pub(crate) mod config;
mod exchange;
mod fence;
mod guard;
mod launch;
mod relay;
mod server;
pub(crate) mod session;
#[cfg(test)]
mod tests;
mod turn;

use crate::system::process::StartGate;
use crate::account::local_only::admit_start;
use crate::providers::claude_session::proof::Proof;
use crate::providers::restrict_launch;
use crate::system::policy::LocalOnly;
pub(crate) use calls::ToolEvent;
pub(crate) use config::{Config, config, session_config};
#[cfg(test)]
pub(crate) use launch::discovery;
pub(crate) use launch::{Needs, Route, discovery_in, minimum};

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::future::{Future, poll_fn};
use std::path::Path;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until};
use crate::account::auth::Evidence;
use crate::base::failure::{Failure, Result};
use crate::install::compat::{HelpCache, Installation};
use crate::providers::{
    CLAUDE_READ_TOOLS, Decoder, EventKind, FileOperand, Launch, Permission, Provider, Session,
};
use crate::rules::tool_inventory::ToolInventory;
use crate::session::{CONTROL_QUEUE, CONTROL_TIMEOUT, transport};
use crate::system::claims::Store;
use crate::system::platform;
use crate::system::platform::schema_file::{PrivateFile, SYSTEM_PROMPT_FILE};
use crate::system::process::{self, Spec, Stop};
use crate::wire::protocol::{ModelSelection, RunEvent, RunFrame, Writer};
use super::{STORE_FAILURE, codec, configured, read_failure, result_failure};
use config::{ServerConfig, SystemPrompt, app_name, qualified, require_claude, same_names};
use fence::Fence;
use guard::{Guard, Step};
use launch::{installation, launch};
use relay::Relay;
#[cfg(test)]
use turn::count_informational;
use turn::{
    Control, Turn, carries_turn, check_mode, check_provenance, complete_provenance, contradicts_account, observe_account,
    status_matches,
};

const POLL: Duration = Duration::from_millis(250);
const FIRST_MCP_RETRY: Duration = Duration::from_millis(25);
const INIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Informational records one run can ignore. Each is read and dropped at once.
const MAX_IGNORED: u32 = 65_536;
#[cfg(test)]
tokio::task_local! {
    static TEST_STARTUP_BUDGET: Duration;
    static TEST_MAX_IGNORED: u32;
    static TEST_STATUS_LIMIT: Duration;
}

fn startup_budget() -> Duration {
    #[cfg(test)]
    if let Ok(budget) = TEST_STARTUP_BUDGET.try_with(|budget| *budget) {
        return budget;
    }
    CONTROL_TIMEOUT
}

/// How long Claude may take to report its MCP servers once the prompt is out.
fn status_limit() -> Duration {
    #[cfg(test)]
    if let Ok(limit) = TEST_STATUS_LIMIT.try_with(|limit| *limit) {
        return limit;
    }
    CONTROL_TIMEOUT
}

fn max_ignored() -> u32 {
    #[cfg(test)]
    if let Ok(limit) = TEST_MAX_IGNORED.try_with(|limit| *limit) {
        return limit;
    }
    MAX_IGNORED
}
const SERVER: &str = "app";
pub(crate) const MULTI_SERVER: &str = "app_tools_multi_server";
pub(crate) const SYSTEM_PROMPT: &str = "app_tools_system_prompt";
pub(crate) const MAX_SYSTEM_PROMPT_BYTES: usize = 16 * 1024;
/// Bounds the app command line and the tool list in Claude's arguments.
pub(crate) const MAX_LAUNCH_BYTES: usize = 8192;
/// JSON can spell one byte with six. Any config within the launch limit fits.
const MAX_CONFIG_BYTES: usize = 8 * MAX_LAUNCH_BYTES;

/// Where the relay reports what happened to app calls.
trait Events: Sync {
    fn app_tool(&self, event: ToolEvent);
}

impl Events for Writer {
    fn app_tool(&self, event: ToolEvent) {
        self.event(RunEvent::AppTool(event));
    }
}

fn startup_unattested() -> Failure {
    Failure::unsupported("Claude did not attest app_tools before the startup deadline.")
}

fn policy_failure(reason: &'static str, message: &'static str) -> Failure {
    Failure::unsupported(message).with_reason(reason)
}

fn mismatch(message: &'static str) -> Failure {
    Failure::new("permission_denied", message)
}

fn app_failure(reason: &'static str, message: &'static str) -> Failure {
    Failure::new("provider_error", message).with_reason(reason)
}

fn server_error(active: bool) -> Failure {
    if active {
        app_failure(
            "app_server_lost",
            "Claude lost the app MCP server during the run.",
        )
    } else {
        app_failure(
            "app_server_startup",
            "The app MCP server could not be started.",
        )
    }
}

/// The command of a checked CLI and its bound store for one app process.
struct Prepared {
    command: Vec<OsString>,
    store: Store,
    /// The command names this file. Keep it until Claude has exited.
    system_prompt: Option<PrivateFile>,
}

/// Check the CLI, the store and the subscription before anything starts.
#[allow(clippy::too_many_arguments)]
async fn prepare(
    provider: Provider,
    route: Route,
    selection: &ModelSelection,
    (executable, local_only): (Option<&[String]>, LocalOnly),
    config: &Config,
    window: Option<u64>,
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<Prepared> {
    let platform = crate::run::operation::check_platform()?;
    let (model, effort) = (selection.model.as_deref(), selection.effort.as_deref());
    crate::providers::validate_model_effort(provider, model, effort)?;
    let (mut launch, operand) = launch(config, model, effort);
    super::add_window(&mut launch, window);
    restrict_launch(&mut launch, local_only);
    let probe = crate::run::operation::probe_directory(Provider::Claude)?;
    let installation = installation(
        provider,
        config.needs(route),
        platform,
        (executable, local_only),
        (&launch, None),
        probe.path(),
        stop,
        deadline,
    )
    .await?;
    let env = process::restricted_environment();
    let store = crate::account::folder::bound_store(Provider::Claude)
        .unwrap_or_else(|| Store::new(Provider::Claude, Provider::Claude.store(&env, cwd)));
    let binding = store.clone();
    let bind = process::bounded_fs(
        hook_label!("app-tools-store-bind"),
        deadline,
        STORE_FAILURE,
        // A first-use store may not exist yet: macOS keeps the login in the
        // Keychain. Pin where it will appear, as host sign-in does.
        move || binding.bind_claude_auth(true, true),
    );
    process::before_stop(bind, stop, deadline).await??;
    crate::account::auth::check_app_tools_subscription(
        &installation.argv,
        probe.path(),
        stop,
        deadline,
        &store,
        local_only,
    )
    .await?;
    let mut command = process::command(&installation.argv, launch.argv());
    let system_prompt = match (&config.system_prompt, operand) {
        (Some(prompt), Some(operand)) => {
            let file = PrivateFile::new(&SYSTEM_PROMPT_FILE, cwd, prompt.0.as_bytes())?;
            let path = file.path_for_launch()?.as_os_str();
            operand.bind(&mut command[installation.argv.len()..], path);
            Some(file)
        }
        _ => None,
    };
    Ok(Prepared {
        command,
        store,
        system_prompt,
    })
}

/// Run Claude beside the app servers, with a common startup deadline and stop.
async fn beside_servers<T, Fut: Future<Output = Result<T>>>(
    config: &Config,
    cwd: &Path,
    fence: &Fence,
    events: &dyn Events,
    startup: Instant,
    claude: impl FnOnce(Vec<server::Link>) -> Fut,
) -> (Result<()>, Result<T>) {
    let (halt, halted) = process::stop_channel();
    let mut links = Vec::new();
    let mut servers = Vec::new();
    for (_, config) in &config.servers {
        let (link, port) = server::channel();
        links.push(link);
        let app = Spec {
            argv: process::command(&[OsString::from(&config.command)], &config.args),
            cwd: cwd.to_owned(),
            // Claude's private profile variables are not the app's business.
            env: crate::providers::child_environment(),
            label: hook_label!("app-server"),
        };
        let revoke = server::Revoke(fence);
        servers.push(Some(Box::pin(process::with_server_child(
            (app, StartGate::not_a_provider()),
            &halted,
            startup,
            move |input, output| async move {
                let _revoke = revoke;
                port.serve(input, output, fence, config, events).await
            },
        ))));
    }
    let mut outcome = Ok(());
    let serving = poll_fn(|cx| {
        let mut pending = false;
        for server in &mut servers {
            if let Some(worker) = server {
                match worker.as_mut().poll(cx) {
                    Poll::Ready(result) => {
                        outcome = std::mem::replace(&mut outcome, Ok(())).and(result);
                        *server = None;
                    }
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(std::mem::replace(&mut outcome, Ok(())))
        }
    });
    let claude = async {
        let outcome = Box::pin(claude(links)).await;
        halt.request(process::StopReason::Cancel);
        outcome
    };
    tokio::join!(serving, claude)
}

async fn connect<'a>(
    config: &'a Config,
    fence: &'a Fence,
    links: Vec<server::Link>,
    stop: &Stop,
    startup: Instant,
) -> Result<(Relay<'a>, server::Replies)> {
    let mut offers = Vec::with_capacity(links.len());
    let mut jobs = Vec::with_capacity(links.len());
    let mut replies = Vec::with_capacity(links.len());
    for link in links {
        offers.push((Box::pin(catalog(link.catalog, stop, startup)), None));
        jobs.push(link.jobs);
        replies.push(link.replies);
    }
    // A failed server ends the shared fence, so its peers cannot finish their
    // startup. Report its failure at once instead of their missing one. This
    // also covers a server that exits after it has offered its tools.
    let mut over = Box::pin(fence.over());
    poll_fn(|cx| {
        for (offer, catalog) in &mut offers {
            if catalog.is_none()
                && let Poll::Ready(offered) = offer.as_mut().poll(cx)
            {
                match offered {
                    Ok(offered) => *catalog = Some(offered),
                    Err(failure) => return Poll::Ready(Err(failure)),
                }
            }
        }
        if offers.iter().all(|(_, catalog)| catalog.is_some()) {
            Poll::Ready(Ok(()))
        } else {
            // Polled last, so a server's own failure takes precedence.
            over.as_mut().poll(cx).map(|()| Err(server_error(false).into()))
        }
    })
    .await?;
    let catalogs = offers.into_iter().filter_map(|(_, catalog)| catalog);
    let peers = catalogs.zip(jobs).collect();
    let replies = server::Replies(replies);
    if replies.is_closed() {
        return Err(server_error(false).into());
    }
    Ok((Relay::new(config, fence, peers), replies))
}

/// Wait for the tool list of a server that finished its own startup.
async fn catalog(
    offer: oneshot::Receiver<std::result::Result<server::Catalog, Failure>>,
    stop: &Stop,
    startup: Instant,
) -> Result<server::Catalog> {
    Ok(process::before_stop(offer, stop, startup)
        .await
        .map_err(|failure| {
            if failure.code == "timeout" {
                server_error(false)
            } else {
                failure
            }
        })?
        .map_err(|_| server_error(false))?
        .map_err(|failure| failure.with_reason("app_server_startup"))?)
}

pub(crate) async fn run(
    request: &RunFrame,
    config: &Config,
    cwd: &Path,
    // The caller drops the file after it has settled every process of the run.
    (decoder, auth_source, private_file): (
        &mut Decoder,
        &mut Option<crate::account::auth::AuthSource>,
        &mut Option<PrivateFile>,
    ),
    writer: &Writer,
    (local_only, stop): (LocalOnly, &Stop),
    deadline: Instant,
) -> Result<()> {
    let Prepared {
        command,
        store,
        system_prompt,
    } = prepare(
        request.provider,
        Route::Run,
        &request.selection,
        (request.executable.as_deref(), local_only),
        config,
        None,
        cwd,
        stop,
        deadline,
    )
    .await?;
    *private_file = system_prompt;
    let startup = deadline.min(Instant::now() + startup_budget());
    let fence = Fence::new(stop.clone(), deadline);
    // Whether the server was already lost when Claude's exchange ended.
    let lost = Cell::new(false);
    let mut account = Evidence::default();
    let evidence = &mut account;
    let (command, store, fence, lost) = (&command, &store, &fence, &lost);
    let claude = |links| async move {
        let (relay, replies) = connect(config, fence, links, stop, startup).await?;
        verify_store(store, startup).await?;
        let admitted = admit_start(local_only, "This app tools run", cwd, stop, deadline).await?;
        let mut turn = Turn {
            request,
            writer,
            decoder,
            account: evidence,
            stop,
            deadline,
            startup,
            store: store.clone(),
            guard: Guard::new(
                config,
                &request.selection,
                cwd,
                writer,
                relay,
                startup,
                Some(deadline),
            )
            .proving((local_only != LocalOnly::Off).then(|| Proof::for_app_tools(command))),
            replies,
        };
        let spec = Spec {
            argv: command.clone(),
            cwd: cwd.to_owned(),
            env: process::restricted_environment(),
            label: hook_label!("run"),
        };
        let run = process::with_one_turn_child_diagnostics(
            (spec, admitted),
            stop,
            deadline,
            |input, output| async {
                let outcome = turn.exchange(input, output).await;
                lost.set(turn.replies.is_closed());
                outcome
            },
            classify_policy_conflict,
        );
        run.await
    };
    let ended = beside_servers(config, cwd, fence, writer, startup, claude).await;
    *auth_source = account.source();
    match ended {
        // The app must survive until Claude settled, also after the final answer.
        (Err(_), Ok(())) => Err(server_error(true).into()),
        // Claude's later complaint is then only a consequence. A server that
        // exits while Claude is cleaned up does not replace Claude's failure.
        (Err(_), Err(crate::base::failure::Error::Fail(failure)))
            if lost.get()
                && failure.reason().is_none()
                && !failure.contradicts_the_proof()
                && matches!(failure.code, "provider_error" | "protocol_error") =>
        {
            Err(server_error(true).into())
        }
        (_, outcome) => outcome,
    }
}

/// Recheck the store path that Claude resolves itself.
async fn verify_store(store: &Store, deadline: Instant) -> Result<()> {
    let store = store.clone();
    process::bounded_fs(
        hook_label!("app-tools-store-verify"),
        deadline,
        STORE_FAILURE,
        move || store.verify_launch_path(),
    )
    .await
}

fn classify_policy_conflict(error: crate::base::failure::Error, stderr: &str) -> crate::base::failure::Error {
    if !matches!(
        error.code(),
        Some("unsupported_setting" | "provider_error" | "protocol_error")
    ) {
        return error;
    }
    for line in stderr
        .lines()
        .filter_map(|line| line.strip_prefix("Error: "))
    {
        let line = line.to_ascii_lowercase();
        let reason = if line.contains("managed-mcp.json") && line.contains("--mcp-config") {
            "managed_mcp_conflict"
        } else if line.contains("disablesideloadflags") && line.contains("--mcp-config") {
            "mcp_sideload_disabled"
        } else if line.contains("allowedmcpservers") || line.contains("deniedmcpservers") {
            "mcp_server_filtered"
        } else {
            continue;
        };
        return policy_failure(
            reason,
            "Claude reported a managed policy conflict with the app MCP launch.",
        )
        .into();
    }
    error
}
