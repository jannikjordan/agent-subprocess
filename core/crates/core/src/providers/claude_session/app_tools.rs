//! Fresh Claude print runs whose app MCP inventory is verified before stdin release.

mod calls;
#[cfg(target_os = "linux")]
mod containment;
mod policy;
#[cfg(any(target_os = "linux", all(test, unix)))]
pub(crate) mod publication;
#[cfg(any(test, target_os = "linux"))]
mod relay;
#[cfg(target_os = "linux")]
pub(crate) mod shim;
#[cfg(any(test, target_os = "linux"))]
mod shim_turn;
#[cfg(any(test, target_os = "linux"))]
mod supervisor;
#[cfg(any(test, target_os = "linux"))]
mod turn_gate;
#[cfg(target_os = "linux")]
pub(crate) mod chat;
pub(crate) mod upstream;

use calls::Calls;
pub(crate) use calls::ToolEvent;

use super::{codec, configured, read_failure};
use crate::compat::{HelpCache, Installation};
use crate::failure::{Failure, Result};
use crate::platform;
use crate::process::{self, Spec, Stop};
use crate::protocol::{RunEvent, RunFrame, Writer};
use crate::providers::{
    CLAUDE_READ_TOOLS, Decoder, EventKind, Launch, Permission, Provider, Session,
};
use crate::session::{CONTROL_QUEUE, CONTROL_TIMEOUT, transport};
use crate::tool_inventory::{self, ToolInventory};
pub(crate) use policy::Policy;
#[cfg(unix)]
pub(crate) use policy::Permit as ExecPermit;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::future::poll_fn;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::time::{Instant, sleep_until};

const POLL: Duration = Duration::from_millis(250);
const FIRST_MCP_RETRY: Duration = Duration::from_millis(25);
const INIT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
tokio::task_local! { static TEST_GENERATION_HOLD: Arc<transport::ApprovalHold>; }

#[cfg(test)]
tokio::task_local! { static TEST_STARTUP_BUDGET: Duration; }

#[cfg(test)]
tokio::task_local! { static TEST_SUPERVISOR_FENCE: tokio::sync::watch::Sender<bool>; }

fn startup_budget() -> Duration {
    #[cfg(test)]
    if let Ok(budget) = TEST_STARTUP_BUDGET.try_with(|budget| *budget) {
        return budget;
    }
    CONTROL_TIMEOUT
}
const APP_PREFIX: &str = "mcp__app__";

#[derive(Clone, Debug, Deserialize)]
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
    fn mcp_config(&self) -> String {
        self.mcp_config_for("app")
    }

    fn mcp_config_for(&self, name: &str) -> String {
        json!({"mcpServers":{(name):{"type":"stdio","command":self.command,"args":self.args}}})
            .to_string()
    }

    fn qualified(&self) -> impl Iterator<Item = String> + '_ {
        self.qualified_for("app")
    }

    fn qualified_for<'a>(&'a self, server: &'a str) -> impl Iterator<Item = String> + 'a {
        self.allowed_tools
            .iter()
            .map(move |name| format!("mcp__{server}__{name}"))
    }

    fn all_tools(&self) -> Vec<String> {
        self.qualified()
            .chain(self.native_tools.iter().cloned())
            .collect()
    }

    fn validate(&self, server: &str) -> std::result::Result<(), Failure> {
        upstream::validate_selection(&self.command, &self.args)?;
        if !(1..=32).contains(&self.allowed_tools.len())
            || !self.allowed_tools.iter().all(|name| app_name(name))
            || !distinct(&self.allowed_tools)
            || self.mcp_config_for(server).len()
                + self.qualified_for(server).collect::<Vec<_>>().join(",").len() > 8192
        {
            return Err(bad_config());
        }
        Ok(())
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

pub(crate) fn revoked() -> Failure {
    Failure::new("permission_denied", "The supervisor revoked the app tools operation.")
        .with_reason("app_tools_revoked")
}

fn policy_failure(reason: &'static str, message: &'static str) -> Failure {
    unsupported(message).with_reason(reason)
}

fn mismatch(message: &'static str) -> Failure {
    Failure::new("permission_denied", message)
}

fn server_error(active: bool) -> Failure {
    if active {
        Failure::new(
            "provider_error",
            "Claude lost the app MCP server during the run.",
        )
        .with_reason("app_server_lost")
    } else {
        Failure::new(
            "provider_error",
            "Claude could not start the app MCP server.",
        )
        .with_reason("app_server_startup")
    }
}

pub(crate) fn config(frame: &Map<String, Value>) -> std::result::Result<Option<Config>, Failure> {
    if frame.get("permissions").and_then(Value::as_str) != Some("app_tools") {
        return if frame.contains_key("app_tools") || frame.contains_key("host_policy_attested") {
            Err(unsupported(
                "app_tools config and host attestation require permissions=\"app_tools\".",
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
    if frame.get("provider").and_then(Value::as_str) != Some("claude") {
        return Err(unsupported(
            "The app_tools permission profile is available only with Claude.",
        ));
    }
    if frame.get("host_policy_attested") != Some(&Value::Bool(true)) {
        return Err(unsupported(
            "Claude app_tools requires host_policy_attested=true and an enrolled worker.",
        ));
    }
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
    let raw = frame
        .get("app_tools")
        .and_then(Value::as_str)
        .ok_or_else(bad_config)?;
    if raw.len() > 32 * 1024 {
        return Err(bad_config());
    }
    let config: Config = serde_json::from_str(raw).map_err(|_| bad_config())?;
    config.validate("app")?;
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
    Ok(Some(config))
}

fn bad_config() -> Failure {
    Failure::new(
        "invalid_request",
        "Supply a valid app_tools config with an absolute command and distinct app tool names.",
    )
}

/// Validate the new wire profile separately from user-configured interactive chat.
pub(crate) fn session_preflight(
    provider: Provider,
    frame: &Map<String, Value>,
) -> std::result::Result<(String, Config), Failure> {
    if provider != Provider::Claude {
        return Err(unsupported("Interactive app_tools requires a qualified Claude worker."));
    }
    let incompatible = [
        "workspace_trusted", "trust_workspace", "approval_mode", "approval_policy",
        "approval_timeout_seconds", "acknowledge_unrestricted", "env_passthrough",
        "resume_session_id", "title",
    ];
    if frame.get("host_policy_attested") != Some(&Value::Bool(true))
        || frame.get("session").and_then(Value::as_str) != Some("ephemeral")
        || incompatible.iter().any(|key| frame.contains_key(*key))
        || frame.get("native_tools").is_some_and(|tools| tools.as_array().is_none_or(|a| !a.is_empty()))
    {
        return Err(unsupported("Interactive app_tools requires a fresh ephemeral session and host attestation."));
    }
    if ["tool_inventory", "app_tool_events"].iter().any(|key| {
        frame.get(*key).is_some_and(|value| value != &Value::Bool(true))
    }) || frame.get("system_prompt").is_some_and(|value| {
        !value.as_str().is_some_and(|text| !text.is_empty()
            && text.len() <= process::MAX_RECORD && !text.contains('\0'))
    }) {
        return Err(Failure::invalid_frame());
    }
    let raw = frame.get("app_tools").and_then(Value::as_str).ok_or_else(bad_config)?;
    let parsed = crate::exact_json::Payload::read(raw.as_bytes(), 32 * 1024).map_err(|_| bad_config())?;
    let servers: Map<String, Value> = serde_json::from_str(&parsed.into_compact()).map_err(|_| bad_config())?;
    let mut servers = servers.into_iter();
    let (server, config) = servers.next().ok_or_else(bad_config)?;
    if !app_name(&server) || servers.next().is_some() || config.get("native_tools").is_some() {
        return Err(bad_config());
    }
    let config: Config = serde_json::from_value(config).map_err(|_| bad_config())?;
    config.validate(&server)?;
    if ["system_prompt", "tool_inventory", "app_tool_events"].iter().any(|key| frame.contains_key(*key)) {
        return Err(unsupported("This app chat option requires separate live evidence."));
    }
    Ok((server, config))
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
    launch_with_mcp(config, model, effort, config.mcp_config())
}

fn launch_with_mcp(config: &Config, model: Option<&str>, effort: Option<&str>, mcp: String) -> Launch {
    launch_named(config, "app", model, effort, mcp)
}

fn launch_named(config: &Config, server: &str, model: Option<&str>, effort: Option<&str>, mcp: String) -> Launch {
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
                    "--mcp-config" => mcp.clone(),
                    "--tools" => config.native_tools.join(","),
                    _ => r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true,"fastMode":false,"autoMemoryEnabled":false}"#.to_owned(),
                };
                remaining.next();
                let tools = arg == "--tools";
                args.extend([arg, value]);
                if tools {
                    args.extend([
                        "--allowedTools".into(),
                        config.qualified_for(server).collect::<Vec<_>>().join(","),
                    ]);
                }
            }
            _ => args.push(arg),
        }
    }
    Launch::new(&[], args)
}

tokio::task_local! { static ACTIVE_POLICY: Arc<Policy>; }

pub(crate) fn minimum(provider: Provider, platform: platform::Platform) -> Option<[u32; 3]> {
    (provider == Provider::Claude)
        .then(|| crate::evidence::app_tools_minimum(platform, platform::machine()))
        .flatten()
}

pub(crate) fn chat_minimum(provider: Provider) -> Option<[u32; 3]> {
    if !cfg!(target_os = "linux") || provider != Provider::Claude
        || crate::hooks::evidence_off(provider.name(), "interactive_app_tools")
    {
        return None;
    }
    crate::run_rules::table::APP_CHAT_ROUTES.iter().find_map(|&(os, arch, version)|
        (os == "linux" && arch == platform::machine()).then_some(version))
}

pub(crate) fn default_candidate(platform: platform::Platform) -> Option<std::path::PathBuf> {
    crate::discovery::host_candidates(Provider::Claude, platform)
        .into_iter()
        .find_map(|path| platform::resolve(&path).ok())
}

pub(crate) fn availability_problem(provider: Provider) -> &'static str {
    if provider == Provider::Claude {
        "Claude app_tools is pending live qualification on this worker platform."
    } else {
        "The app_tools permission profile is available only with Claude."
    }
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

pub(crate) fn spawn_policy() -> Option<Arc<Policy>> {
    ACTIVE_POLICY.try_with(Arc::clone).ok()
}

pub(crate) async fn discovery(
    provider: Provider,
    platform: platform::Platform,
    executable: Option<&[String]>,
    candidate: Option<&str>,
    stop: &Stop,
    deadline: Instant,
) -> Value {
    let minimum = minimum(provider, platform);
    let probe = async {
        let minimum = minimum.ok_or_else(|| unsupported(availability_problem(provider)))?;
        let policy = Policy::acquire(platform, executable, None, stop, deadline).await?;
        if policy
            .argv()
            .first()
            .map(|path| platform::display_path(path))
            .as_deref()
            != candidate
        {
            return Err(unsupported("Select the enrolled Claude executable explicitly to check app_tools on that candidate.").into());
        }
        let operation = format!("discovery-{}", std::process::id());
        policy.supervise(&operation, false, stop, deadline).await?;
        let profiles = crate::platform::schema_file::profile_directory::ProfileDirectory::new()?;
        let env = policy.environment(crate::operation::isolated_claude_environment(&profiles));
        let result = ACTIVE_POLICY
            .scope(
                Arc::clone(&policy),
                process::CHILD_ENVIRONMENT.scope(env, async {
                    let check = crate::operation::probe_directory(provider)?;
                    let account = crate::auth::account_launch(provider, check.path())?;
                    let mut installation = Installation::new(
                        provider,
                        policy.argv(),
                        check.path(),
                        stop,
                        deadline,
                        HelpCache::default(),
                    );
                    installation.require_version(minimum, "app_tools").await?;
                    installation.check(&[&account, &requirements()]).await?;
                    if let Some(problem) = installation.problem {
                        return Err(Failure::new("unsupported_setting", problem).into());
                    }
                    Ok::<_, crate::failure::Error>(())
                }),
            )
            .await;
        let cleanup = profiles.cleanup();
        if policy.while_live(|| ()).is_none() {
            policy.await_fence_delivery().await;
            return Err(revoked().into());
        }
        result.and(cleanup.map_err(Into::into))
    };
    json!({
        "problem": probe.await.err().map(|error| error.into_failure().message),
        "minimum_version": minimum.map(|[a, b, c]| format!("{a}.{b}.{c}")),
    })
}

pub(crate) async fn run(
    request: &RunFrame,
    config: &Config,
    cwd: &Path,
    decoder: &mut Decoder,
    writer: &Writer,
    stop: &Stop,
    deadline: Instant,
) -> Result<Arc<Policy>> {
    let platform = crate::operation::check_platform()?;
    let minimum = minimum(request.provider, platform)
        .ok_or_else(|| unsupported(availability_problem(request.provider)))?;
    let policy = Policy::acquire(
        platform,
        request.executable.as_deref(),
        Some(cwd),
        stop,
        deadline,
    )
    .await?;
    let model = request.selection.model.as_deref();
    let effort = request.selection.effort.as_deref();
    crate::providers::validate_model_effort(model, effort)?;
    #[cfg(target_os = "linux")]
    let endpoint = if policy.requires_live_relay() {
        Some(process::before_stop(
            process::bounded_fs("app-shim-reserve", deadline,
                "The app MCP endpoint could not be reserved.",
                {
                    let operation = request.run_id.clone();
                    move || shim::Endpoint::for_operation(&operation).map_err(crate::failure::Error::into_failure)
                }),
            stop, deadline,
        ).await??)
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let relay = endpoint.is_some();
    #[cfg(not(target_os = "linux"))]
    let relay = false;
    policy.supervise(&request.run_id, relay, stop, deadline.min(Instant::now() + startup_budget())).await?;
    #[cfg(target_os = "linux")]
    let run = match &endpoint {
        Some(_) => launch_with_mcp(config, model, effort, r#"{"mcpServers":{}}"#.to_owned()),
        None => launch(config, model, effort),
    };
    #[cfg(not(target_os = "linux"))]
    let run = launch(config, model, effort);
    let env = policy.environment(process::restricted_environment());
    let outcome = ACTIVE_POLICY
        .scope(
            Arc::clone(&policy),
            process::CHILD_ENVIRONMENT.scope(env.clone(), async {
                let probe = crate::operation::probe_directory(Provider::Claude)?;
                let account = crate::auth::account_launch(Provider::Claude, probe.path())?;
                let mut installation = Installation::new(
                    Provider::Claude,
                    policy.argv(),
                    probe.path(),
                    stop,
                    deadline,
                    HelpCache::default(),
                );
                installation.require_version(minimum, "app_tools").await?;
                installation.check(&[&account, &run]).await?;
                if let Some(problem) = installation.problem {
                    return Err(Failure::new("unsupported_setting", problem).into());
                }
                crate::auth::check_app_tools_subscription(
                    &installation.argv,
                    probe.path(),
                    stop,
                    deadline,
                    &policy.store(),
                )
                .await?;
                let spec = Spec {
                    argv: process::command(&installation.argv, run.argv()),
                    cwd: cwd.to_owned(),
                    env,
                    label: hook_label!("run"),
                };
                let startup = deadline.min(Instant::now() + startup_budget());
                #[cfg(target_os = "linux")]
                if let Some(endpoint) = endpoint {
                    return relay::check_handoff(endpoint, spec, config, &policy, stop, startup).await;
                }
                let turn = Turn {
                    request,
                    config,
                    cwd,
                    writer,
                    decoder,
                    stop,
                    deadline,
                    startup,
                    policy: Arc::clone(&policy),
                };
                process::with_one_turn_child_diagnostics(
                    spec,
                    stop,
                    deadline,
                    |input, output| turn.exchange(input, output),
                    classify_policy_conflict,
                )
                .await?;
                Ok::<_, crate::failure::Error>(())
            }),
        )
        .await;
    if policy.while_live(|| ()).is_none() {
        policy.await_fence_delivery().await;
        return Err(revoked().into());
    }
    outcome?;
    if let Err(error) = policy.seal(stop, deadline).await {
        if policy.while_live(|| ()).is_none() {
            policy.await_fence_delivery().await;
        }
        return Err(error);
    }
    Ok(policy)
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
    config: &'a Config,
    cwd: &'a Path,
    writer: &'a Writer,
    decoder: &'a mut Decoder,
    stop: &'a Stop,
    deadline: Instant,
    startup: Instant,
    policy: Arc<Policy>,
}

struct PolicyInput<I> {
    inner: I,
    policy: Arc<Policy>,
    permit: Option<tokio::task::JoinHandle<std::result::Result<policy::Permit, Failure>>>,
}

impl<I> PolicyInput<I> {
    fn new(inner: I, policy: Arc<Policy>) -> Self {
        Self { inner, policy, permit: None }
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for PolicyInput<I> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        use std::future::Future;
        let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "app tools revoked");
        let task = this.permit.get_or_insert_with(|| {
            let policy = Arc::clone(&this.policy);
            tokio::task::spawn_blocking(move || policy.current_generation())
        });
        let permit = std::task::ready!(Pin::new(task).poll(cx));
        this.permit = None;
        let _permit = permit.map_err(|_| denied())?.map_err(|_| denied())?;
        this.policy.while_live(|| Pin::new(&mut this.inner).poll_write(cx, bytes))
            .unwrap_or_else(|| Poll::Ready(Err(denied())))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl<I: transport::Input> transport::Input for PolicyInput<I> {
    const OVERLAPPED: bool = I::OVERLAPPED;

    fn poll_write_completion(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_write_completion(cx)
    }

    fn cancel_write(&mut self) {
        self.inner.cancel_write()
    }

    fn abandon_write(&self) {
        self.inner.abandon_write()
    }
}

struct Control {
    next_id: u64,
    outstanding: Option<(String, &'static str, Instant)>,
}

impl Control {
    fn send(
        &mut self,
        writer: &transport::Writer,
        subtype: &'static str,
        deadline: Instant,
    ) -> Result<()> {
        self.next_id += 1;
        let id = format!("app-tools-{}", self.next_id);
        writer.send(codec::control(&id, subtype))?;
        self.outstanding = Some((id, subtype, deadline));
        Ok(())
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
        self,
        stdin: impl transport::Input,
        stdout: impl AsyncRead + Unpin,
    ) -> Result<()> {
        let mut input = Some(transport::Writer::new(
            PolicyInput::new(stdin, Arc::clone(&self.policy)),
            CONTROL_QUEUE,
            "Claude",
            "claude-approval-write",
        ));
        let mut output = transport::Reader::<_, Value>::new(BufReader::new(stdout));
        let gate = Arc::new(transport::PromptGate::new(None));
        gate.attest(transport::Attestation::Pending, None);
        let mut control = Control {
            next_id: 0,
            outstanding: None,
        };
        control.send(input.as_ref().unwrap(), "initialize", self.startup)?;
        self.writer.event(RunEvent::Plain(EventKind::Started, None));
        let mut next_policy = Instant::now() + POLL;
        let mut next_status = None;
        let mut startup_retry = FIRST_MCP_RETRY;
        let mut receipt: Option<transport::PromptReceipt> = None;
        let mut init_by = None;
        let mut sent = false;
        let mut initialized = false;
        let mut initialized_model: Option<String> = None;
        let prompt_id = codec::PromptIds::default().next();
        let mut server_identity = None;
        let mut calls = Calls::default();
        let mut answer_bytes = 0;
        let startup = self.startup;
        loop {
            let now = Instant::now();
            let expired = |limit: Option<Instant>| limit.is_some_and(|limit| now >= limit);
            if now >= self.startup && !sent {
                return Err(unsupported(
                    "Claude did not attest app_tools before the startup deadline.",
                )
                .into());
            }
            if expired(init_by) && !initialized {
                return Err(Failure::protocol(
                    "Claude did not send app_tools system/init before its deadline.",
                )
                .into());
            }
            let reply_by = control.outstanding.as_ref().map(|(_, _, by)| *by);
            if expired(reply_by) {
                return Err(if sent {
                    server_error(true)
                } else {
                    unsupported("Claude did not return the required app_tools control reply.")
                }
                .into());
            }
            if now >= next_policy {
                self.policy.validate(self.stop, self.deadline).await?;
                next_policy = Instant::now() + POLL;
            }
            if expired(next_status) {
                next_status = None;
                if !self.decoder.terminal {
                    let by = if sent {
                        self.deadline.min(now + CONTROL_TIMEOUT)
                    } else {
                        self.startup
                    };
                    control.send(input.as_ref().unwrap(), "mcp_status", by)?;
                }
            }
            if self.decoder.terminal
                && control.outstanding.is_none()
                && let Some(input) = input.take()
            {
                input.finish().await?;
            }
            let wake = [
                Some(next_policy),
                next_status,
                init_by.filter(|_| !initialized),
                reply_by,
                (!sent).then_some(self.startup),
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(self.deadline)
            .min(self.deadline);
            tokio::select! {
                biased;
                () = self.policy.wait_revoked() => return Err(revoked().into()),
                () = self.stop.wait() => return Err(Failure::cancelled().into()),
                () = sleep_until(self.deadline) => return Err(Failure::timeout().into()),
                () = sleep_until(wake) => continue,
                accepted = poll_fn(|cx| receipt.as_mut().unwrap().admitted(cx)), if receipt.is_some() && !sent => {
                    if !accepted? {
                        return Err(Failure::protocol("Claude app_tools prompt release was withdrawn.").into());
                    }
                    sent = true;
                    receipt.take();
                    init_by = Some(self.deadline.min(Instant::now() + INIT_TIMEOUT));
                }
                failure = async { input.as_mut().unwrap().failure().await }, if input.is_some() => return Err(failure.into()),
                frame = poll_fn(|cx| gate.poll_stdout(&mut output, cx)) => {
                    let Some(frame) = frame.map_err(read_failure)? else {
                        gate.attest(transport::Attestation::Failed, None);
                        if !sent {
                            return Err(server_error(false).into());
                        }
                        if calls.pending() {
                            return Err(Failure::protocol("Claude ended with pending app_tools calls.").into());
                        }
                        let Some(text) = &self.decoder.text else {
                            return Err(self.decoder.error.clone().unwrap_or_else(|| Failure::protocol("Claude ended without an app_tools terminal result.")).into());
                        };
                        if text.trim().is_empty() && !calls.any() {
                            return Err(Failure::protocol("Claude ended without a usable result and settled tool calls.").into());
                        }
                        return Ok(());
                    };
                    let kind = frame["type"].as_str().ok_or_else(codec::invalid)?;
                    if kind == "keep_alive" {
                        continue;
                    }
                    if kind == "control_response" {
                        let (subtype, body) = control.reply(&frame)?;
                        check_mode(body)?;
                        if subtype == "initialize" {
                            self.attest_startup(body)?;
                            initialized_model = match body.get("model") {
                                Some(model) => Some(tool_inventory::label(model).ok_or_else(codec::invalid)?.to_owned()),
                                None => None,
                            };
                            next_status = Some(Instant::now());
                            continue;
                        }
                        let mut inventory = ToolInventory::from_status(body).ok_or_else(|| Failure::protocol("Claude sent malformed MCP inventory."))?;
                        let ready = status_matches(&inventory, self.config, sent || receipt.is_some())?;
                        if ready {
                            let server = &body["mcpServers"][0];
                            let reported_launch = server.get("config");
                            if server.get("transport").is_some_and(|value| value != "stdio")
                                || server.get("scope").is_some_and(|value| value != "dynamic")
                                || reported_launch.is_some_and(|launch| {
                                    !launch.is_object()
                                        || launch.get("type").is_some_and(|kind| kind != "stdio")
                                        || launch.get("command").is_some_and(|command| command != &self.config.command)
                                        || launch.get("args").is_some_and(|args| args != &json!(self.config.args))
                                })
                            {
                                return Err(mismatch("Claude reported different app MCP launch metadata.").into());
                            }
                            let instance = tool_inventory::label(&server["instanceId"]).ok_or_else(|| {
                                unsupported("Claude did not attest the app MCP server instance.")
                            })?;
                            let identity = (instance.to_owned(), server.get("serverInfo").cloned());
                            if server_identity.as_ref().is_some_and(|observed| *observed != identity) {
                                self.policy.fence();
                                return Err(revoked().into());
                            }
                            server_identity = Some(identity);
                        }
                        if !ready {
                            next_status = Some(Instant::now() + startup_retry);
                            startup_retry = (startup_retry * 2).min(POLL);
                        } else if !self.decoder.terminal {
                            next_status = Some(Instant::now() + POLL);
                        }
                        if ready && !sent && receipt.is_none() {
                            inventory.native_tools = Some(self.config.native_tools.clone());
                            if self.request.inventory_events {
                                self.writer.event(RunEvent::ToolInventory(inventory.clone()));
                            }
                            self.decoder.tool_inventory = Some(inventory);
                            let stop = self.stop.clone();
                            let check_stop = stop.clone();
                            let policy = Arc::clone(&self.policy);
                            gate.set_deadline(startup);
                            gate.attest(transport::Attestation::Verified, None);
                            receipt = Some(input.as_ref().unwrap().guarded_prompt_with(
                                codec::user(self.request.prompt.clone(), None, &prompt_id),
                                Arc::clone(&gate),
                                Some(Box::new(move || {
                                    let policy = Arc::clone(&policy);
                                    let stop = check_stop.clone();
                                    Box::pin(async move {
                                        let permit = policy
                                            .admit(&stop, startup)
                                            .await
                                            .map_err(crate::failure::Error::into_failure)?;
                                        Ok(Box::new(permit) as Box<dyn Send>)
                                    })
                                })),
                                move |write| {
                                    stop.with_reason(|stop| {
                                        (stop.is_none() && Instant::now() < startup).then(write)
                                    })
                                },
                            )?);
                        }
                        continue;
                    }
                    check_mode(&frame)?;
                    if !sent {
                        return Err(Failure::protocol("Claude sent turn data before the app_tools prompt was released.").into());
                    }
                    if kind == "system" && frame["subtype"] == "init" {
                        if initialized || expired(init_by) {
                            return Err(Failure::protocol("Claude sent a repeated or late app_tools system/init.").into());
                        }
                        let inventory = self.attest_init(&frame, initialized_model.as_deref())?;
                        if self.request.inventory_events {
                            self.writer.event(RunEvent::ToolInventory(inventory.clone()));
                        }
                        self.decoder.tool_inventory = Some(inventory);
                        self.decoder.attest_app_init(frame["session_id"].as_str().unwrap(), frame["model"].as_str().unwrap(), self.config.all_tools());
                        self.writer.event(RunEvent::Plain(EventKind::Activity, Some("turn_started".to_owned())));
                        initialized = true;
                        continue;
                    }
                    if !initialized {
                        return Err(Failure::protocol("Claude sent turn data before valid app_tools system/init.").into());
                    }
                    let native_id = self.decoder.native_session_id.as_deref().unwrap();
                    if (kind == "result" || frame.get("session_id").is_some()) && frame["session_id"] != native_id {
                        return Err(mismatch("Claude reported a contradictory app_tools session ID.").into());
                    }
                    if codec::prompt_match(&frame, &prompt_id) == Some(false) {
                        return Err(mismatch("Claude reported a contradictory app_tools prompt ID.").into());
                    }
                    self.check_turn_selection(&frame)?;
                    if self.decoder.terminal {
                        return Err(Failure::protocol("Claude sent a turn record after its terminal result.").into());
                    }
                    calls.observe(&frame, self.config, self.writer)?;
                    let before = self.decoder.usage_summary;
                    let raw = serde_json::to_vec(&frame).map_err(|_| codec::invalid())?;
                    if let Some((kind, value)) = self.decoder.decode(&raw)? {
                        if matches!(kind, EventKind::AnswerSnapshot | EventKind::AnswerDelta) {
                            crate::operation::check_answer_bytes(value.len(), crate::operation::MAX_ANSWER_BYTES - answer_bytes)?;
                            answer_bytes += value.len();
                        }
                        self.writer.event(RunEvent::Plain(kind, Some(value)));
                    }
                    if let Some(summary) = self.decoder.usage_summary.filter(|summary| Some(*summary) != before) {
                        self.writer.event(RunEvent::Usage(summary));
                    }
                }
            }
        }
    }

    fn check_turn_selection(&self, frame: &Value) -> Result<()> {
        let model = self
            .decoder
            .actual_model
            .as_deref()
            .expect("attested model");
        let models = [
            frame.get("model"),
            frame["message"].get("model"),
            frame["event"]["message"].get("model"),
        ];
        if models.into_iter().flatten().any(|reported| {
            !reported
                .as_str()
                .is_some_and(|reported| configured::model_matches(model, reported))
        }) || frame
            .get("effort")
            .zip(self.request.selection.effort.as_deref())
            .is_some_and(|(reported, expected)| reported != expected)
        {
            return Err(
                mismatch("Claude reported a contradictory app_tools model or effort.").into(),
            );
        }
        Ok(())
    }

    fn attest_startup(&self, frame: &Value) -> Result<()> {
        let Some(tools) = tool_inventory::names(&frame["tools"], tool_inventory::label) else {
            return Err(unsupported("Claude did not attest its complete tool inventory before the prompt.").into());
        };
        if !same_names(&tools, &self.config.all_tools())
            || frame.get("current_permission_mode").or_else(|| frame.get("permissionMode"))
                .is_none_or(|mode| mode != "dontAsk")
            || frame["cwd"].as_str().is_none_or(|cwd| platform::simplify(cwd.into()) != self.cwd)
        {
            return Err(mismatch("Claude app_tools startup contradicts the selected tools, mode or workspace.").into());
        }
        if frame["apiKeySource"] != "none" {
            return Err(Failure::new("subscription_required", "Claude app_tools requires subscription authentication.").into());
        }
        Ok(())
    }

    fn attest_init(&self, frame: &Value, initial_model: Option<&str>) -> Result<ToolInventory> {
        let inventory = ToolInventory::from_init(frame).ok_or_else(|| {
            Failure::protocol("Claude sent malformed app_tools system/init inventory.")
        })?;
        if !status_matches(&inventory, self.config, true)?
            || !same_names(
                inventory.native_tools.as_deref().unwrap(),
                &self.config.native_tools,
            )
            || frame["permissionMode"] != "dontAsk"
            || frame["cwd"]
                .as_str()
                .is_none_or(|cwd| platform::simplify(cwd.into()) != self.cwd)
        {
            return Err(mismatch(
                "Claude app_tools system/init contradicts the selected tools, mode or workspace.",
            )
            .into());
        }
        if frame["apiKeySource"] != "none" {
            return Err(Failure::new(
                "subscription_required",
                "Claude app_tools requires subscription authentication.",
            )
            .into());
        }
        let model = frame["model"]
            .as_str()
            .filter(|model| crate::providers::is_token(model))
            .ok_or_else(codec::invalid)?;
        for expected in [initial_model, self.request.selection.model.as_deref()]
            .into_iter()
            .flatten()
        {
            if !configured::model_matches(expected, model) {
                return Err(mismatch("Claude reported a different model for app_tools.").into());
            }
        }
        if let (Some(expected), Some(effort)) =
            (&self.request.selection.effort, frame.get("effort"))
            && effort != expected
        {
            return Err(mismatch("Claude reported a different effort for app_tools.").into());
        }
        if !frame["session_id"]
            .as_str()
            .is_some_and(crate::providers::is_session_id)
        {
            return Err(codec::invalid_field("system/init.session_id").into());
        }
        Ok(inventory)
    }
}

fn check_mode(frame: &Value) -> Result<()> {
    if ["permissionMode", "current_permission_mode"].iter()
        .any(|key| frame.get(*key).is_some_and(|mode| mode != "dontAsk"))
    {
        return Err(mismatch("Claude reported a different app_tools permission mode.").into());
    }
    Ok(())
}

fn status_matches(inventory: &ToolInventory, config: &Config, active: bool) -> Result<bool> {
    let [server] = inventory.mcp_servers.as_slice() else {
        return Err(mismatch("Claude did not report exactly one app MCP server.").into());
    };
    if server.name != "app" || server.source.as_deref() != Some("dynamic") {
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

#[cfg(all(test, unix))]
mod tests;
