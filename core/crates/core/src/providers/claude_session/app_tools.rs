//! Claude processes that reach one app MCP server through the core.
//!
//! The core starts the server itself and answers Claude's MCP traffic on the
//! CLI control channel. It verifies the inventory before it releases the prompt.

mod calls;
mod fence;
mod guard;
mod relay;
mod server;
pub(crate) mod session;

pub(crate) use calls::ToolEvent;
use fence::Fence;
use guard::{Guard, Step};
use relay::Relay;

use super::{STORE_FAILURE, codec, configured, read_failure, result_failure};
use crate::auth::Evidence;
use crate::claims::Store;
use crate::compat::{HelpCache, Installation};
use crate::failure::{Failure, Result};
use crate::platform;
use crate::process::{self, Spec, Stop};
use crate::protocol::{ModelSelection, RunEvent, RunFrame, Writer};
use crate::providers::{
    CLAUDE_READ_TOOLS, Decoder, EventKind, Launch, Permission, Provider, Session,
};
use crate::session::{CONTROL_QUEUE, CONTROL_TIMEOUT, transport};
use crate::tool_inventory::ToolInventory;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::future::{Future, poll_fn};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until};

const POLL: Duration = Duration::from_millis(250);
const FIRST_MCP_RETRY: Duration = Duration::from_millis(25);
const INIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Informational records one run can ignore. Each is read and dropped at once.
const MAX_IGNORED: u32 = 65_536;
#[cfg(test)]
tokio::task_local! {
    static TEST_STARTUP_BUDGET: Duration;
    static TEST_MAX_IGNORED: u32;
}

fn startup_budget() -> Duration {
    #[cfg(test)]
    if let Ok(budget) = TEST_STARTUP_BUDGET.try_with(|budget| *budget) {
        return budget;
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
const APP_PREFIX: &str = "mcp__app__";
/// Bounds the app command line and the tool list in Claude's arguments.
const MAX_LAUNCH_BYTES: usize = 8192;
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    allowed_tools: Vec<String>,
    #[serde(default)]
    native_tools: Vec<String>,
}

impl Config {
    fn allows(&self, name: &str) -> bool {
        self.allowed_tools.iter().any(|allowed| allowed == name)
    }

    fn launch_bytes(&self) -> usize {
        std::iter::once(&self.command)
            .chain(&self.args)
            .chain(&self.allowed_tools)
            .map(String::len)
            .sum()
    }

    fn qualified(&self) -> impl Iterator<Item = String> + '_ {
        self.allowed_tools
            .iter()
            .map(|name| format!("{APP_PREFIX}{name}"))
    }
}

fn app_name(name: &str) -> bool {
    name.len() <= 64
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

pub(crate) fn unsupported(message: &'static str) -> Failure {
    Failure::new("unsupported_setting", message)
}

fn policy_failure(reason: &'static str, message: &'static str) -> Failure {
    unsupported(message).with_reason(reason)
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

pub(crate) fn config(frame: &Map<String, Value>) -> std::result::Result<Option<Config>, Failure> {
    if frame.get("permissions").and_then(Value::as_str) != Some("app_tools") {
        return if frame.contains_key("app_tools") {
            Err(unsupported(
                "app_tools config requires permissions=\"app_tools\".",
            ))
        } else {
            Ok(None)
        };
    }
    if frame.contains_key(crate::turn_limit::FEATURE) {
        return Err(crate::turn_limit::unsupported(
            "Claude app_tools cannot be combined with max_turns.",
        ));
    }
    require_claude(
        (frame.get("provider").and_then(Value::as_str) == Some("claude"))
            .then_some(Provider::Claude),
    )?;
    let incompatible = [
        "resume_session_id",
        "artifact_dir",
        "workspace_trusted",
        "approval_policy",
        "approval_timeout_seconds",
        "approval_mode",
        "acknowledge_unrestricted",
        "env_passthrough",
        "trust_workspace",
        "output_schema",
        "reports",
    ];
    if incompatible.iter().any(|key| frame.contains_key(*key))
        || frame
            .get("session")
            .is_some_and(|session| session != "ephemeral")
        || frame
            .get("native_tools")
            .is_some_and(|tools| !tools.as_array().is_some_and(Vec::is_empty))
        || frame
            .get("answer_deltas")
            .is_some_and(|deltas| deltas != false)
    {
        return Err(unsupported(
            "Claude app_tools requires a fresh ephemeral run and its own tool allowlists.",
        ));
    }
    server_config(frame).map(Some)
}

/// Read the app config of a session, or `None` for the other profile.
pub(crate) fn session_config(
    provider: Provider,
    frame: &Map<String, Value>,
) -> std::result::Result<Option<Config>, Failure> {
    if frame.get("permissions").and_then(Value::as_str) != Some("app_tools") {
        return if frame.contains_key("app_tools") {
            Err(unsupported(
                "app_tools config requires permissions=\"app_tools\".",
            ))
        } else {
            Ok(None)
        };
    }
    require_claude(Some(provider))?;
    let incompatible = [
        "resume_session_id",
        "title",
        "workspace_trusted",
        "trust_workspace",
        "approval_mode",
        "acknowledge_unrestricted",
        "approval_policy",
        "approval_timeout_seconds",
        "env_passthrough",
        "native_tools",
    ];
    if incompatible.iter().any(|key| frame.contains_key(*key))
        || frame.get("session").and_then(Value::as_str) != Some("ephemeral")
    {
        return Err(unsupported(
            "A Claude app_tools session has to be fresh and ephemeral, without trust, approval, environment or native tool settings.",
        ));
    }
    let config = server_config(frame)?;
    if !config.native_tools.is_empty() {
        return Err(unsupported(
            "A Claude app_tools session offers only app tools. Omit native_tools.",
        ));
    }
    Ok(Some(config))
}

fn require_claude(provider: Option<Provider>) -> std::result::Result<(), Failure> {
    if provider != Some(Provider::Claude) {
        return Err(unsupported(
            "The app_tools permission profile is available only with Claude.",
        ));
    }
    Ok(())
}

fn server_config(frame: &Map<String, Value>) -> std::result::Result<Config, Failure> {
    let bad_config = || {
        Failure::new(
            "invalid_request",
            "Supply a valid app_tools config with an absolute command and distinct app tool names.",
        )
    };
    let raw = frame
        .get("app_tools")
        .and_then(Value::as_str)
        .ok_or_else(bad_config)?;
    if raw.len() > MAX_CONFIG_BYTES {
        return Err(bad_config());
    }
    let config: Config = serde_json::from_str(raw).map_err(|_| bad_config())?;
    if !Path::new(&config.command).is_absolute()
        || config.args.len() > 64
        || std::iter::once(&config.command)
            .chain(&config.args)
            .any(|s| s.contains('\0') || s.contains("${"))
        || !(1..=32).contains(&config.allowed_tools.len())
        || !config.allowed_tools.iter().all(|name| app_name(name))
        || !distinct(&config.allowed_tools)
    {
        return Err(bad_config());
    }
    if !config
        .native_tools
        .iter()
        .all(|name| CLAUDE_READ_TOOLS.contains(&name.as_str()))
        || !distinct(&config.native_tools)
    {
        return Err(unsupported(
            "Claude app_tools native tools must be distinct names from Read, Grep and Glob.",
        ));
    }
    if config.launch_bytes() > MAX_LAUNCH_BYTES {
        return Err(bad_config());
    }
    Ok(config)
}

fn distinct(items: &[String]) -> bool {
    items.iter().collect::<HashSet<_>>().len() == items.len()
}

fn same_names(actual: &[String], expected: &[String]) -> bool {
    actual.len() == expected.len()
        && actual.iter().all(|name| expected.contains(name))
        && distinct(actual)
}

fn launch(config: &Config, model: Option<&str>, effort: Option<&str>) -> Launch {
    let base = crate::providers::claude_launch(
        Permission::PromptOnly,
        model,
        effort,
        "stream-json",
        Session::Ephemeral,
    );
    let mut args = Vec::new();
    let mut remaining = base.args.into_iter();
    while let Some(arg) = remaining.next() {
        match arg.as_str() {
            "--safe-mode" => {}
            "--disable-slash-commands" => {
                args.push(arg);
                args.extend(["--setting-sources".to_owned(), String::new()]);
            }
            "--mcp-config" | "--settings" | "--tools" => {
                let value = match arg.as_str() {
                    "--mcp-config" => {
                        json!({"mcpServers":{SERVER:{"type":"sdk", "name":SERVER}}}).to_string()
                    }
                    "--tools" => config.native_tools.join(","),
                    _ => r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true,"fastMode":false,"autoMemoryEnabled":false}"#.to_owned(),
                };
                remaining.next();
                let tools = arg == "--tools";
                args.extend([arg, value]);
                if tools {
                    args.extend([
                        "--allowedTools".into(),
                        config.qualified().collect::<Vec<_>>().join(","),
                    ]);
                }
            }
            _ => args.push(arg),
        }
    }
    Launch::new(&[], args)
}

/// A run and a session qualify with their own live evidence.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Run,
    Session,
}

fn minimum(
    provider: Provider,
    platform: platform::Platform,
    machine: &str,
    route: Route,
) -> std::result::Result<[u32; 3], Failure> {
    require_claude(Some(provider))?;
    crate::evidence::app_tools_minimum(platform, machine, route == Route::Session)
        .ok_or_else(|| {
            unsupported(match route {
                Route::Run => {
                    "Claude app_tools is pending live qualification on this worker platform."
                }
                Route::Session => {
                    "Claude app_tools sessions are pending live qualification on this worker platform."
                }
            })
        })
}

pub(crate) fn requirements() -> Launch {
    let example = Config {
        command: String::new(),
        args: Vec::new(),
        allowed_tools: vec!["ping".into()],
        native_tools: Vec::new(),
    };
    launch(&example, Some("haiku"), Some("low"))
}

/// Select a CLI that supports the whole launch and meets the minimum version.
#[allow(clippy::too_many_arguments)]
async fn installation<'a>(
    provider: Provider,
    route: Route,
    platform: platform::Platform,
    executable: Option<&[String]>,
    (run, inventory_help): (&Launch, Option<HelpCache>),
    probe: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
) -> Result<Installation<'a>> {
    let minimum = minimum(provider, platform, platform::machine(), route)?;
    let account = crate::auth::account_launch(provider, probe)?;
    let inventory = inventory_help.is_some();
    let installation = crate::operation::select_installation(
        provider,
        platform,
        executable,
        (&[&account, run], inventory_help.unwrap_or_default()),
        probe,
        stop,
        deadline,
    )
    .await?;
    if let Some(problem) = installation.problem {
        return Err(Failure::new("unsupported_setting", problem).into());
    }
    if inventory {
        installation.inventory_version_floor(minimum, "app_tools").await?;
    } else {
        installation.require_version(minimum, "app_tools").await?;
    }
    Ok(installation)
}

pub(crate) async fn discovery(
    provider: Provider,
    route: Route,
    platform: platform::Platform,
    executable: Option<&[String]>,
    help: HelpCache,
    stop: &Stop,
    deadline: Instant,
) -> Value {
    let minimum = minimum(provider, platform, platform::machine(), route);
    let probe = async {
        minimum.clone()?;
        let profiles = crate::platform::schema_file::profile_directory::ProfileDirectory::new()?;
        let result = process::CHILD_ENVIRONMENT
            .scope(
                crate::operation::isolated_claude_environment(&profiles),
                async {
                    let probe = crate::operation::probe_directory(provider)?;
                    installation(
                        provider,
                        route,
                        platform,
                        executable,
                        (&requirements(), Some(help)),
                        probe.path(),
                        stop,
                        deadline,
                    )
                    .await
                    .map(drop)
                },
            )
            .await;
        result.and(profiles.cleanup().map_err(crate::failure::Error::from))
    };
    json!({
        "problem": probe.await.err().map(|error| error.into_failure().message),
        "minimum_version": minimum.ok().map(|[a, b, c]| format!("{a}.{b}.{c}")),
    })
}

/// A checked CLI, its bound store and the launch for one app process.
struct Prepared {
    executable: Vec<OsString>,
    store: Store,
    launch: Launch,
}

/// Check the CLI, the store and the subscription before anything starts.
#[allow(clippy::too_many_arguments)]
async fn prepare(
    provider: Provider,
    route: Route,
    selection: &ModelSelection,
    executable: Option<&[String]>,
    config: &Config,
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<Prepared> {
    let platform = crate::operation::check_platform()?;
    let (model, effort) = (selection.model.as_deref(), selection.effort.as_deref());
    crate::providers::validate_model_effort(provider, model, effort)?;
    let launch = launch(config, model, effort);
    let probe = crate::operation::probe_directory(Provider::Claude)?;
    let installation = installation(
        provider,
        route,
        platform,
        executable,
        (&launch, None),
        probe.path(),
        stop,
        deadline,
    )
    .await?;
    let env = process::restricted_environment();
    let store = Store::new(Provider::Claude, Provider::Claude.store(&env, cwd));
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
    crate::auth::check_app_tools_subscription(
        &installation.argv,
        probe.path(),
        stop,
        deadline,
        &store,
    )
    .await?;
    Ok(Prepared {
        executable: installation.argv,
        store,
        launch,
    })
}

/// Run `claude` beside the app server. The server gets its stop once `claude`
/// is done. Return how the server ended and what `claude` returned.
async fn beside_server<T, Fut: Future<Output = Result<T>>>(
    config: &Config,
    cwd: &Path,
    fence: &Fence,
    events: &dyn Events,
    startup: Instant,
    claude: impl FnOnce(server::Link) -> Fut,
) -> (Result<()>, Result<T>) {
    let (link, port) = server::channel();
    let (halt, halted) = process::stop_channel();
    let app = Spec {
        argv: process::command(&[OsString::from(&config.command)], &config.args),
        cwd: cwd.to_owned(),
        // Claude's private profile variables are not the app's business.
        env: crate::providers::child_environment(),
        label: hook_label!("app-server"),
    };
    let serving = process::with_server_child(app, &halted, startup, |input, output| {
        port.serve(input, output, fence, config, events)
    });
    let claude = async {
        let outcome = claude(link).await;
        halt.request(process::StopReason::Cancel);
        outcome
    };
    tokio::join!(serving, claude)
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
    decoder: &mut Decoder,
    auth_source: &mut Option<crate::auth::AuthSource>,
    writer: &Writer,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    let Prepared {
        executable,
        store,
        launch,
    } = prepare(
        request.provider,
        Route::Run,
        &request.selection,
        request.executable.as_deref(),
        config,
        cwd,
        stop,
        deadline,
    )
    .await?;
    let startup = deadline.min(Instant::now() + startup_budget());
    let fence = Fence::new(stop.clone(), deadline);
    // Whether the server was already lost when Claude's exchange ended.
    let lost = Cell::new(false);
    let mut account = Evidence::default();
    let evidence = &mut account;
    let (executable, launch, store, fence, lost) = (&executable, &launch, &store, &fence, &lost);
    let claude = |link: server::Link| async move {
        let catalog = catalog(link.catalog, stop, startup).await?;
        verify_store(store, startup).await?;
        let relay = Relay::new(config, fence, catalog, link.jobs);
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
            ),
            replies: link.replies,
        };
        let spec = Spec {
            argv: process::command(executable, launch.argv()),
            cwd: cwd.to_owned(),
            env: process::restricted_environment(),
            label: hook_label!("run"),
        };
        process::with_one_turn_child_diagnostics(
            spec,
            stop,
            deadline,
            |input, output| async {
                let outcome = turn.exchange(input, output).await;
                lost.set(turn.replies.is_closed());
                outcome
            },
            classify_policy_conflict,
        )
        .await
    };
    let ended = beside_server(config, cwd, fence, writer, startup, claude).await;
    *auth_source = account.source();
    match ended {
        // The app must survive until Claude settled, also after the final answer.
        (Err(_), Ok(())) => Err(server_error(true).into()),
        // Claude's later complaint is then only a consequence. A server that
        // exits while Claude is cleaned up does not replace Claude's failure.
        (Err(_), Err(crate::failure::Error::Fail(failure)))
            if lost.get()
                && failure.reason().is_none()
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

fn classify_policy_conflict(error: crate::failure::Error, stderr: &str) -> crate::failure::Error {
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

struct Turn<'a> {
    request: &'a RunFrame,
    writer: &'a Writer,
    decoder: &'a mut Decoder,
    account: &'a mut Evidence,
    stop: &'a Stop,
    deadline: Instant,
    startup: Instant,
    store: Store,
    guard: Guard<'a>,
    replies: mpsc::Receiver<server::Reply>,
}

#[derive(Default)]
struct Control {
    next_id: u64,
    outstanding: Option<(String, &'static str, Instant)>,
}

impl Control {
    fn request(&mut self, subtype: &'static str, deadline: Instant) -> Value {
        self.next_id += 1;
        let id = format!("app-tools-{}", self.next_id);
        let frame = codec::control(&id, subtype);
        self.outstanding = Some((id, subtype, deadline));
        frame
    }

    fn reply<'a>(&mut self, frame: &'a Value) -> Result<(&'static str, &'a Value)> {
        let Some((id, subtype, by)) = self.outstanding.take() else {
            return Err(Failure::protocol("Claude sent an unsolicited control reply.").into());
        };
        let response = &frame["response"];
        if response["request_id"] != id || Instant::now() >= by {
            return Err(
                Failure::protocol("Claude sent an uncorrelated or late control reply.").into(),
            );
        }
        if response["subtype"] != "success" {
            let code = response["error_code"]
                .as_str()
                .or_else(|| response["error"]["code"].as_str());
            if let Some(reason) = match code {
                Some("managed_mcp_conflict") => Some("managed_mcp_conflict"),
                Some("mcp_sideload_disabled") => Some("mcp_sideload_disabled"),
                Some("mcp_server_filtered") => Some("mcp_server_filtered"),
                _ => None,
            } {
                return Err(policy_failure(
                    reason,
                    "Claude reported a policy conflict with the app MCP launch.",
                )
                .into());
            }
            return Err(unsupported(
                "Claude rejected the app_tools startup or inventory control request.",
            )
            .into());
        }
        let body = &response["response"];
        if !body.is_object() {
            return Err(
                Failure::protocol("Claude sent a malformed app_tools control reply.").into(),
            );
        }
        Ok((subtype, body))
    }
}

impl Turn<'_> {
    async fn exchange(
        &mut self,
        stdin: impl transport::Input,
        stdout: impl AsyncRead + Unpin,
    ) -> Result<()> {
        let mut input = Some(transport::Writer::new(
            stdin,
            CONTROL_QUEUE,
            "Claude",
            "claude-approval-write",
        ));
        let mut output = transport::Reader::<_, Value>::new(BufReader::new(stdout));
        let gate = Arc::new(transport::PromptGate::new(None));
        gate.attest(transport::Attestation::Pending, None);
        input.as_ref().unwrap().send(self.guard.begin())?;
        self.writer.event(RunEvent::Plain(EventKind::Started, None));
        let mut receipt: Option<transport::PromptReceipt> = None;
        let prompt_id = codec::PromptIds::default().next();
        let mut answer_bytes = 0;
        let mut ignored = 0;
        let startup = self.startup;
        loop {
            // An attested prompt still has to start before the startup deadline.
            if receipt.is_some() && Instant::now() >= startup {
                return Err(unsupported(
                    "Claude did not attest app_tools before the startup deadline.",
                )
                .into());
            }
            if let Some(request) = self.guard.tick()? {
                input.as_ref().unwrap().send(request)?;
            }
            if self.guard.quiet()
                && let Some(input) = input.take()
            {
                input.finish().await?;
            }
            let wake = [self.guard.wake(), receipt.is_some().then_some(startup)]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(self.deadline)
                .min(self.deadline);
            tokio::select! {
                biased;
                () = self.stop.wait() => return Err(Failure::cancelled().into()),
                () = sleep_until(self.deadline) => return Err(Failure::timeout().into()),
                () = sleep_until(wake) => {}
                accepted = poll_fn(|cx| receipt.as_mut().unwrap().started(cx)), if receipt.is_some() => {
                    if !accepted {
                        return Err(Failure::protocol("Claude app_tools prompt release was withdrawn.").into());
                    }
                    receipt.take();
                    self.guard.prompted(prompt_id.clone())?;
                }
                failure = async { input.as_mut().unwrap().failure().await }, if input.is_some() => return Err(failure.into()),
                reply = self.replies.recv(), if !self.guard.ended() => {
                    let reply = reply.ok_or_else(|| server_error(true))?;
                    if let Some(answer) = self.guard.reply(reply) {
                        input.as_ref().unwrap().send(answer)?;
                    }
                }
                frame = poll_fn(|cx| gate.poll_stdout(&mut output, cx)) => {
                    let Some(frame) = frame.map_err(read_failure)? else {
                        gate.attest(transport::Attestation::Failed, None);
                        return self.stdout_closed();
                    };
                    let mut answers = Vec::new();
                    let step = self.guard.receive(&frame, &mut answers);
                    observe_account(self.account, &frame, step.as_ref().ok());
                    let step = step?;
                    if frame["type"] == "result" && matches!(step, Step::Record) {
                        // This process gets no second turn.
                        answers.extend(self.guard.end_writes());
                    }
                    // Stdin is closed once the finished turn needs no more replies.
                    if let Some(input) = &input {
                        for answer in answers {
                            input.send(answer)?;
                        }
                    }
                    match step {
                        Step::Settled => {}
                        Step::Notice => {
                            count_informational(frame["type"].as_str().unwrap_or_default(), &mut ignored)?;
                        }
                        Step::Ready(inventory) => {
                            self.report_inventory(inventory);
                            verify_store(&self.store, startup).await?;
                            let stop = self.stop.clone();
                            gate.set_deadline(startup);
                            gate.attest(transport::Attestation::Verified, None);
                            receipt = Some(input.as_ref().unwrap().guarded_prompt_with(
                                codec::user(self.request.prompt.clone(), None, &prompt_id),
                                Arc::clone(&gate),
                                move |write| {
                                    stop.with_reason(|stop| {
                                        (stop.is_none() && Instant::now() < startup).then(write)
                                    })
                                },
                            )?);
                        }
                        Step::Opened(inventory) => {
                            self.report_inventory(inventory);
                            self.decoder.attest_app_init(frame["session_id"].as_str().unwrap(), frame["model"].as_str().unwrap());
                            self.writer.event(RunEvent::Plain(EventKind::Activity, Some("turn_started".to_owned())));
                        }
                        Step::Late => {
                            return Err(Failure::protocol("Claude sent a turn record after its terminal result.").into());
                        }
                        Step::Record => self.publish(&frame, &mut answer_bytes)?,
                    }
                }
            }
        }
    }

    fn report_inventory(&mut self, inventory: ToolInventory) {
        if self.request.inventory_events {
            self.writer
                .event(RunEvent::ToolInventory(inventory.clone()));
        }
        self.decoder.tool_inventory = Some(inventory);
    }

    fn publish(&mut self, frame: &Value, answer_bytes: &mut usize) -> Result<()> {
        let before = self.decoder.usage_summary;
        let raw = serde_json::to_vec(frame).map_err(|_| codec::invalid())?;
        if let Some((kind, value)) = self.decoder.decode(&raw)? {
            if matches!(kind, EventKind::AnswerSnapshot | EventKind::AnswerDelta) {
                crate::operation::check_answer_bytes(
                    value.len(),
                    crate::operation::MAX_ANSWER_BYTES - *answer_bytes,
                )?;
                *answer_bytes += value.len();
            }
            self.writer.event(RunEvent::Plain(kind, Some(value)));
        }
        if let Some(summary) = self
            .decoder
            .usage_summary
            .filter(|summary| Some(*summary) != before)
        {
            self.writer.event(RunEvent::Usage(summary));
        }
        Ok(())
    }

    fn stdout_closed(&self) -> Result<()> {
        if !self.guard.prompt_sent() {
            return Err(server_error(false).into());
        }
        if self.guard.calls.pending() {
            return Err(Failure::protocol("Claude ended with pending app_tools calls.").into());
        }
        let Some(text) = &self.decoder.text else {
            return Err(self
                .decoder
                .error
                .clone()
                .unwrap_or_else(|| {
                    Failure::protocol("Claude ended without an app_tools terminal result.")
                })
                .into());
        };
        if text.trim().is_empty() && !self.guard.calls.any() {
            return Err(Failure::protocol(
                "Claude ended without a usable result and settled tool calls.",
            )
            .into());
        }
        Ok(())
    }
}

fn count_informational(kind: &str, ignored: &mut u32) -> Result<()> {
    // A long healthy run sends any number of heartbeats.
    *ignored += u32::from(kind != "keep_alive");
    if *ignored > max_ignored() {
        return Err(Failure::protocol("Claude sent too many informational app_tools records.").into());
    }
    Ok(())
}

/// The status check admitted a subscription, and a checked `system/init` shows
/// that this process uses it.
fn observe_account(account: &mut Evidence, frame: &Value, step: Option<&Step>) {
    if contradicts_account(frame) {
        account.revoke();
    } else if matches!(step, Some(Step::Opened(_))) {
        account.confirm(None);
    }
}

/// Whether Claude reports an API key or rejects the sign-in, in any phase.
fn contradicts_account(frame: &Value) -> bool {
    let failure = match frame["type"].as_str() {
        Some("system") => return frame["subtype"] == "init" && frame["apiKeySource"] != "none",
        Some("assistant") => configured::assistant_error(&frame["error"]),
        Some("result") if frame["is_error"] == true => result_failure(frame),
        _ => None,
    };
    failure.is_some_and(|failure| crate::auth::invalidates_source(failure.code))
}

/// Whether a record takes part in the turn or controls it. Claude adds other
/// records at any time and in any phase. They only inform a user interface.
fn carries_turn(kind: &str, frame: &Value) -> bool {
    match kind {
        "assistant" | "user" | "stream_event" | "result" | "tool_progress" | "tool_use_summary" => {
            true
        }
        // A background task is tool activity.
        "system" => frame["subtype"]
            .as_str()
            .is_some_and(|subtype| subtype == "init" || subtype.starts_with("task_")),
        _ => kind.starts_with("control_"),
    }
}

fn check_mode(frame: &Value) -> Result<()> {
    if frame
        .get("permissionMode")
        .is_some_and(|mode| mode != "dontAsk")
    {
        return Err(mismatch("Claude reported a different app_tools permission mode.").into());
    }
    Ok(())
}

/// The CLI names a control-channel server's origin `sdk` or `dynamic`, or omits it.
fn relayed_origin(origin: Option<&str>) -> bool {
    matches!(origin, None | Some("sdk" | "dynamic"))
}

fn check_provenance(server: &Value) -> Result<()> {
    let differs =
        |value: Option<&Value>, expected: &str| value.is_some_and(|value| value != expected);
    let launch = server.get("config");
    if differs(server.get("transport"), "sdk")
        || server
            .get("scope")
            .is_some_and(|scope| scope.is_null() || !relayed_origin(scope.as_str()))
        || launch.is_some_and(|launch| {
            !launch.is_object()
                || differs(launch.get("type"), "sdk")
                || differs(launch.get("name"), SERVER)
        })
    {
        return Err(mismatch("Claude reported different app MCP launch metadata.").into());
    }
    Ok(())
}

fn status_matches(inventory: &ToolInventory, config: &Config, active: bool) -> Result<bool> {
    // Claude answers before it has registered the server.
    if inventory.mcp_servers.is_empty() && !active {
        return Ok(false);
    }
    let [server] = inventory.mcp_servers.as_slice() else {
        return Err(mismatch("Claude did not report exactly one app MCP server.").into());
    };
    if server.name != SERVER || !relayed_origin(server.source.as_deref()) {
        return Err(mismatch("Claude reported an unexpected app MCP server provenance.").into());
    }
    match server.status.as_str() {
        "pending" if !active => return Ok(false),
        "failed" | "disconnected" | "needs-auth" | "pending" => {
            return Err(server_error(active).into());
        }
        "connected" => {}
        _ => return Err(Failure::protocol("Claude reported an unknown MCP server status.").into()),
    }
    let tools = server
        .tools
        .as_deref()
        .ok_or_else(|| Failure::protocol("Claude did not report the connected app MCP tools."))?;
    if !same_names(tools, &config.allowed_tools) {
        return Err(mismatch(
            "Claude reported app MCP tools outside the exact requested inventory.",
        )
        .into());
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
