//! Claude processes that reach app MCP servers through the core.
//!
//! The core starts each server itself and answers Claude's MCP traffic on the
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
use crate::account::auth::Evidence;
use crate::system::claims::Store;
use crate::install::compat::{HelpCache, Installation};
use crate::base::failure::{Failure, Result};
use crate::system::platform;
use crate::system::platform::schema_file::{PrivateFile, SYSTEM_PROMPT_FILE};
use crate::system::process::{self, Spec, Stop};
use crate::wire::protocol::{ModelSelection, RunEvent, RunFrame, Writer};
use crate::providers::{
    CLAUDE_READ_TOOLS, Decoder, EventKind, FileOperand, Launch, Permission, Provider, Session,
};
use crate::session::{CONTROL_QUEUE, CONTROL_TIMEOUT, transport};
use crate::rules::tool_inventory::ToolInventory;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::future::{Future, poll_fn};
use std::path::Path;
use std::sync::Arc;
use std::task::Poll;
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
const MAX_SYSTEM_PROMPT_BYTES: usize = 16 * 1024;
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

#[derive(Debug)]
pub(crate) struct Config {
    servers: Vec<(String, ServerConfig)>,
    native_tools: Vec<String>,
    named: bool,
    system_prompt: Option<SystemPrompt>,
}

/// App text that replaces Claude's default prompt. It reaches Claude in a
/// private file only.
struct SystemPrompt(String);

impl std::fmt::Debug for SystemPrompt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SystemPrompt")
    }
}

impl SystemPrompt {
    fn parse(value: &Value) -> std::result::Result<Self, Failure> {
        value
            .as_str()
            .filter(|text| {
                text.len() <= MAX_SYSTEM_PROMPT_BYTES
                    && !text.contains('\0')
                    && !text.chars().all(crate::run::operation::is_python_space)
            })
            .map(|text| Self(text.to_owned()))
            .ok_or_else(|| {
                Failure::new(
                    "invalid_request",
                    "Supply a nonempty system_prompt of at most 16 KiB of UTF-8 text without NUL characters.",
                )
            })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerConfig {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    allowed_tools: Vec<String>,
    #[serde(default)]
    native_tools: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedConfig {
    servers: Vec<(String, ServerConfig)>,
    #[serde(default)]
    native_tools: Vec<String>,
}

impl ServerConfig {
    fn allows(&self, name: &str) -> bool {
        self.allowed_tools.iter().any(|allowed| allowed == name)
    }

    fn valid(&self) -> bool {
        Path::new(&self.command).is_absolute()
            && self.args.len() <= 64
            && std::iter::once(&self.command)
                .chain(&self.args)
                .all(|s| !s.contains('\0') && !s.contains("${"))
            && (1..=32).contains(&self.allowed_tools.len())
            && self.allowed_tools.iter().all(|name| app_name(name))
            && distinct(&self.allowed_tools)
    }
}

impl Config {
    fn single(mut server: ServerConfig) -> Self {
        Self {
            native_tools: std::mem::take(&mut server.native_tools),
            servers: vec![(SERVER.into(), server)],
            named: false,
            system_prompt: None,
        }
    }

    fn needs(&self, route: Route) -> Needs {
        Needs {
            route,
            named: self.named,
            system_prompt: self.system_prompt.is_some(),
        }
    }

    fn qualified(&self) -> impl Iterator<Item = String> + '_ {
        self.servers.iter().flat_map(|(server, config)| {
            config
                .allowed_tools
                .iter()
                .map(move |tool| qualified(server, tool))
        })
    }

    fn resolve<'a>(&'a self, name: &'a str) -> Option<(Option<&'a str>, &'a str)> {
        let name = name.strip_prefix("mcp__")?;
        self.servers.iter().find_map(|(server, _)| {
            let tool = name.strip_prefix(server)?.strip_prefix("__")?;
            Some((self.named.then_some(server.as_str()), tool))
        })
    }
}

fn qualified(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

fn server_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && !crate::rules::run_rules::table::APP_SERVER_RESERVED_NAMES.contains(&name)
        && name.split(['-', '_']).all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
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
        return outside_profile(frame);
    }
    if frame.contains_key(crate::rules::turn_limit::FEATURE) {
        return Err(crate::rules::turn_limit::unsupported(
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
        return outside_profile(frame);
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

/// Refuse settings of this profile under any other one.
fn outside_profile(frame: &Map<String, Value>) -> std::result::Result<Option<Config>, Failure> {
    if frame.contains_key("app_tools") {
        return Err(unsupported(
            "app_tools config requires permissions=\"app_tools\".",
        ));
    }
    if frame.contains_key("system_prompt") {
        return Err(unsupported(
            "system_prompt requires permissions=\"app_tools\".",
        ));
    }
    Ok(None)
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
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
        Single(ServerConfig),
        Named(NamedConfig),
    }
    let mut config = match serde_json::from_str(raw).map_err(|_| bad_config())? {
        Input::Single(server) => Config::single(server),
        Input::Named(NamedConfig {
            servers,
            native_tools,
        }) => {
            let mut names = HashSet::new();
            if !(1..=8).contains(&servers.len())
                || servers.iter().any(|(name, server)| {
                    !server_name(name) || !names.insert(name) || !server.native_tools.is_empty()
                })
            {
                return Err(bad_config());
            }
            Config {
                servers,
                native_tools,
                named: true,
                system_prompt: None,
            }
        }
    };
    if !config.servers.iter().all(|(_, server)| server.valid()) {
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
    let launch_bytes = config
        .servers
        .iter()
        .map(|(name, server)| {
            let tool_bytes: usize = server.allowed_tools.iter().map(String::len).sum();
            let launch_bytes =
                server.command.len() + server.args.iter().map(String::len).sum::<usize>();
            launch_bytes
                + tool_bytes
                + if config.named {
                    name.len() * (1 + server.allowed_tools.len())
                } else {
                    0
                }
        })
        .sum::<usize>();
    if launch_bytes > MAX_LAUNCH_BYTES {
        return Err(bad_config());
    }
    config.system_prompt = frame
        .get("system_prompt")
        .map(SystemPrompt::parse)
        .transpose()?;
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

/// Build the launch and the operand for the system prompt file, if one is needed.
fn launch(
    config: &Config,
    model: Option<&str>,
    effort: Option<&str>,
) -> (Launch, Option<FileOperand>) {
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
                        let servers: Map<String, Value> = config.servers.iter()
                            .map(|(name, _)| (name.clone(), json!({"type":"sdk", "name":name})))
                            .collect();
                        json!({"mcpServers":servers}).to_string()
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
    let mut launch = Launch::new(&[], args);
    let prompt = config
        .system_prompt
        .is_some()
        .then(|| launch.add_system_prompt_file());
    (launch, prompt)
}

/// A run and a session qualify with their own live evidence.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Run,
    Session,
}

/// What a request uses of the profile. Every part needs its own live evidence.
#[derive(Clone, Copy)]
pub(crate) struct Needs {
    pub(crate) route: Route,
    pub(crate) named: bool,
    pub(crate) system_prompt: bool,
}

fn minimum(
    provider: Provider,
    platform: platform::Platform,
    machine: &str,
    needs: Needs,
) -> std::result::Result<[u32; 3], Failure> {
    use crate::rules::run_rules::table;
    require_claude(Some(provider))?;
    let (base, named, system_prompt) = match needs.route {
        Route::Run => (
            table::APP_TOOLS_ROUTES,
            table::APP_TOOLS_MULTI_SERVER_ROUTES,
            table::APP_TOOLS_SYSTEM_PROMPT_ROUTES,
        ),
        Route::Session => (
            table::APP_TOOLS_SESSION_ROUTES,
            table::APP_TOOLS_MULTI_SERVER_SESSION_ROUTES,
            table::APP_TOOLS_SYSTEM_PROMPT_SESSION_ROUTES,
        ),
    };
    let mut minimum = [0; 3];
    for (needed, registry, pending) in [
        (needs.named, named, "Claude app_tools_multi_server is pending live qualification on this worker platform."),
        (needs.system_prompt, system_prompt, "Claude app_tools_system_prompt is pending live qualification on this worker platform."),
        (true, base, match needs.route {
            Route::Run => "Claude app_tools is pending live qualification on this worker platform.",
            Route::Session => "Claude app_tools sessions are pending live qualification on this worker platform.",
        }),
    ] {
        if needed {
            let version = crate::rules::evidence::app_tools_minimum(platform, machine, registry)
                .ok_or_else(|| unsupported(pending))?;
            minimum = minimum.max(version);
        }
    }
    Ok(minimum)
}

fn requirements(needs: Needs) -> Launch {
    let mut example = Config::single(ServerConfig {
        command: String::new(),
        args: Vec::new(),
        allowed_tools: vec!["ping".into()],
        native_tools: Vec::new(),
    });
    example.system_prompt = needs.system_prompt.then(|| SystemPrompt(String::new()));
    launch(&example, Some("haiku"), Some("low")).0
}

/// Select a CLI that supports the whole launch and meets the minimum version.
#[allow(clippy::too_many_arguments)]
async fn installation<'a>(
    provider: Provider,
    needs: Needs,
    platform: platform::Platform,
    executable: Option<&[String]>,
    (run, inventory_help): (&Launch, Option<HelpCache>),
    probe: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
) -> Result<Installation<'a>> {
    let minimum = minimum(provider, platform, platform::machine(), needs)?;
    let account = crate::account::auth::account_launch(provider, probe)?;
    let inventory = inventory_help.is_some();
    let installation = crate::run::operation::select_installation(
        false, provider,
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
        installation
            .inventory_version_floor(minimum, "app_tools")
            .await?;
    } else {
        installation.require_version(minimum, "app_tools").await?;
    }
    Ok(installation)
}

pub(crate) async fn discovery(
    provider: Provider,
    needs: Needs,
    platform: platform::Platform,
    executable: Option<&[String]>,
    help: HelpCache,
    stop: &Stop,
    deadline: Instant,
) -> Value {
    let minimum = minimum(provider, platform, platform::machine(), needs);
    let probe = async {
        minimum.clone()?;
        let profiles = crate::system::platform::schema_file::profile_directory::ProfileDirectory::new()?;
        let result = process::CHILD_ENVIRONMENT
            .scope(
                crate::run::operation::isolated_claude_environment(&profiles),
                async {
                    let probe = crate::run::operation::probe_directory(provider)?;
                    installation(
                        provider,
                        needs,
                        platform,
                        executable,
                        (&requirements(needs), Some(help)),
                        probe.path(),
                        stop,
                        deadline,
                    )
                    .await
                    .map(drop)
                },
            )
            .await;
        result.and(profiles.cleanup().map_err(crate::base::failure::Error::from))
    };
    json!({
        "problem": probe.await.err().map(|error| error.into_failure().message),
        "minimum_version": minimum.ok().map(|[a, b, c]| format!("{a}.{b}.{c}")),
    })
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
    executable: Option<&[String]>,
    config: &Config,
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<Prepared> {
    let platform = crate::run::operation::check_platform()?;
    let (model, effort) = (selection.model.as_deref(), selection.effort.as_deref());
    crate::providers::validate_model_effort(provider, model, effort)?;
    let (launch, operand) = launch(config, model, effort);
    let probe = crate::run::operation::probe_directory(Provider::Claude)?;
    let installation = installation(
        provider,
        config.needs(route),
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
    crate::account::auth::check_app_tools_subscription(
        &installation.argv,
        probe.path(),
        stop,
        deadline,
        &store,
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
            app,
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
        let outcome = claude(links).await;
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
    stop: &Stop,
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
        request.executable.as_deref(),
        config,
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
            replies,
        };
        let spec = Spec {
            argv: command.clone(),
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
    replies: server::Replies,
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

    fn overdue(&self) -> bool {
        matches!(&self.outstanding, Some((_, _, by)) if Instant::now() >= *by)
    }

    fn reply<'a>(&mut self, frame: &'a Value) -> Result<(&'static str, &'a Value)> {
        let Some((id, subtype, _)) = self.outstanding.take() else {
            return Err(Failure::protocol("Claude sent an unsolicited control reply.").into());
        };
        let response = &frame["response"];
        if response["request_id"] != id {
            return Err(Failure::protocol("Claude sent an uncorrelated control reply.").into());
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
        let prompt_id = crate::providers::session_events::PromptIds::default().next();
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
            if let Some(request) = self.guard.tick(self.replies.is_closed())? {
                input.as_ref().unwrap().send(request)?;
            }
            if self.guard.quiet()
                && let Some(mut input) = input.take()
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
                    let lost = self.replies.is_closed();
                    let step = self.guard.receive(&frame, &mut answers, lost);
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
                crate::run::operation::check_answer_bytes(
                    value.len(),
                    crate::run::operation::MAX_ANSWER_BYTES - *answer_bytes,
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
    failure.is_some_and(|failure| crate::account::auth::invalidates_source(failure.code))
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

fn check_provenance(server: &Value, name: &str) -> Result<()> {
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
                || differs(launch.get("name"), name)
        })
    {
        return Err(mismatch("Claude reported different app MCP launch metadata.").into());
    }
    Ok(())
}

fn status_matches(inventory: &ToolInventory, config: &Config, active: bool) -> Result<bool> {
    let mut seen = HashSet::new();
    let mut connected = true;
    for server in &inventory.mcp_servers {
        let expected = config.servers.iter().find(|(name, _)| *name == server.name);
        let Some((_, expected)) = expected
            .filter(|_| seen.insert(&server.name) && relayed_origin(server.source.as_deref()))
        else {
            return Err(
                mismatch("Claude reported an unexpected app MCP server provenance.").into(),
            );
        };
        match server.status.as_str() {
            "pending" if !active => {
                connected = false;
                continue;
            }
            "failed" | "disconnected" | "needs-auth" | "pending" => {
                return Err(server_error(active).into());
            }
            "connected" => {}
            _ => {
                return Err(
                    Failure::protocol("Claude reported an unknown MCP server status.").into(),
                );
            }
        }
        let tools = server.tools.as_deref().ok_or_else(|| {
            Failure::protocol("Claude did not report the connected app MCP tools.")
        })?;
        if !same_names(tools, &expected.allowed_tools) {
            return Err(mismatch(
                "Claude reported app MCP tools outside the exact requested inventory.",
            )
            .into());
        }
    }
    if seen.len() != config.servers.len() {
        if active {
            return Err(mismatch("Claude did not report the requested app MCP servers.").into());
        }
        return Ok(false);
    }
    Ok(connected)
}

#[cfg(test)]
mod tests;
