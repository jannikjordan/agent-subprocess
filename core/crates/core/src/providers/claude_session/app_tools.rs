//! Fresh Claude print runs that reach one app MCP server through the core.
//!
//! The core starts the server itself and answers Claude's MCP traffic on the
//! CLI control channel. It verifies the inventory before it releases the prompt.

mod calls;
mod fence;
mod relay;
mod server;

use calls::Calls;
pub(crate) use calls::ToolEvent;
use fence::Fence;
use relay::Relay;

use super::{STORE_FAILURE, codec, configured, read_failure};
use crate::claims::Store;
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
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::future::poll_fn;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, BufReader};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

const POLL: Duration = Duration::from_millis(250);
const FIRST_MCP_RETRY: Duration = Duration::from_millis(25);
const INIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Informational records one run can ignore. Each is read and dropped at once.
const MAX_IGNORED: u32 = 65_536;
#[cfg(test)]
tokio::task_local! { static TEST_STARTUP_BUDGET: Duration; }

fn startup_budget() -> Duration {
    #[cfg(test)]
    if let Ok(budget) = TEST_STARTUP_BUDGET.try_with(|budget| *budget) {
        return budget;
    }
    CONTROL_TIMEOUT
}
const SERVER: &str = "app";
const APP_PREFIX: &str = "mcp__app__";
/// Bounds the app command line and the tool list in Claude's arguments.
const MAX_LAUNCH_BYTES: usize = 8192;
/// JSON can spell one byte with six. Any config within the launch limit fits.
const MAX_CONFIG_BYTES: usize = 8 * MAX_LAUNCH_BYTES;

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
    let bad_config = || {
        Failure::new(
            "invalid_request",
            "Supply a valid app_tools config with an absolute command and distinct app tool names.",
        )
    };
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
    if frame.get("provider").and_then(Value::as_str) != Some("claude") {
        return Err(unsupported(
            "The app_tools permission profile is available only with Claude.",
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
    Ok(Some(config))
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

pub(crate) fn minimum(provider: Provider, platform: platform::Platform) -> Option<[u32; 3]> {
    (provider == Provider::Claude)
        .then(|| crate::evidence::app_tools_minimum(platform, platform::machine()))
        .flatten()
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

/// Select a CLI that supports the whole launch and meets the minimum version.
async fn installation<'a>(
    provider: Provider,
    platform: platform::Platform,
    executable: Option<&[String]>,
    (run, inventory_help): (&Launch, Option<HelpCache>),
    probe: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
) -> Result<Installation<'a>> {
    let minimum =
        minimum(provider, platform).ok_or_else(|| unsupported(availability_problem(provider)))?;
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
    platform: platform::Platform,
    executable: Option<&[String]>,
    help: HelpCache,
    stop: &Stop,
    deadline: Instant,
) -> Value {
    let minimum = minimum(provider, platform);
    let probe = async {
        if minimum.is_none() {
            return Err(unsupported(availability_problem(provider)).into());
        }
        let profiles = crate::platform::schema_file::profile_directory::ProfileDirectory::new()?;
        let result = process::CHILD_ENVIRONMENT
            .scope(
                crate::operation::isolated_claude_environment(&profiles),
                async {
                    let probe = crate::operation::probe_directory(provider)?;
                    installation(
                        provider,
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
) -> Result<()> {
    let platform = crate::operation::check_platform()?;
    let model = request.selection.model.as_deref();
    let effort = request.selection.effort.as_deref();
    crate::providers::validate_model_effort(request.provider, model, effort)?;
    let run = launch(config, model, effort);
    let probe = crate::operation::probe_directory(Provider::Claude)?;
    let installation = installation(
        request.provider,
        platform,
        request.executable.as_deref(),
        (&run, None),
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

    let startup = deadline.min(Instant::now() + startup_budget());
    let fence = Fence::new(stop.clone(), deadline);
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
        port.serve(input, output, &fence, config, writer)
    });
    // Whether the server was already lost when Claude's exchange ended.
    let lost = Cell::new(false);
    let claude = async {
        let outcome = async {
            let catalog = process::before_stop(link.catalog, stop, startup)
                .await
                .map_err(|failure| {
                    if failure.code == "timeout" {
                        server_error(false)
                    } else {
                        failure
                    }
                })?
                .map_err(|_| server_error(false))?
                .map_err(|failure| failure.with_reason("app_server_startup"))?;
            verify_store(&store, startup).await?;
            let mut turn = Turn {
                request,
                config,
                cwd,
                writer,
                decoder,
                stop,
                deadline,
                startup,
                store,
                relay: Relay::new(config, &fence, catalog, link.jobs),
                replies: link.replies,
            };
            let spec = Spec {
                argv: process::command(&installation.argv, run.argv()),
                cwd: cwd.to_owned(),
                env,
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
        }
        .await;
        halt.request(process::StopReason::Cancel);
        outcome
    };
    let (served, outcome) = tokio::join!(serving, claude);
    match (outcome, served) {
        // The app must survive until Claude settled, also after the final answer.
        (Ok(()), Err(_)) => Err(server_error(true).into()),
        // Claude's later complaint is then only a consequence. A server that
        // exits while Claude is cleaned up does not replace Claude's failure.
        (Err(crate::failure::Error::Fail(failure)), Err(_))
            if lost.get()
                && failure.reason().is_none()
                && matches!(failure.code, "provider_error" | "protocol_error") =>
        {
            Err(server_error(true).into())
        }
        (outcome, _) => outcome,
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
    config: &'a Config,
    cwd: &'a Path,
    writer: &'a Writer,
    decoder: &'a mut Decoder,
    stop: &'a Stop,
    deadline: Instant,
    startup: Instant,
    store: Store,
    relay: Relay<'a>,
    replies: mpsc::Receiver<server::Reply>,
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
        let mut control = Control {
            next_id: 0,
            outstanding: None,
        };
        control.send(input.as_ref().unwrap(), "initialize", self.startup)?;
        self.writer.event(RunEvent::Plain(EventKind::Started, None));
        let mut next_status = None;
        let mut startup_retry = FIRST_MCP_RETRY;
        let mut receipt: Option<transport::PromptReceipt> = None;
        let mut init_by = None;
        let mut sent = false;
        let mut initialized = false;
        let mut initialized_model: Option<String> = None;
        let prompt_id = codec::PromptIds::default().next();
        let mut calls = Calls::default();
        let mut answer_bytes = 0;
        let mut ignored = 0;
        // Claude reads stdin in order. Only a status request sent after the MCP
        // handshake proves that Claude has read the relay's handshake replies.
        let mut status_follows_handshake = false;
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
            if expired(next_status) {
                next_status = None;
                if !self.decoder.terminal {
                    let by = if sent {
                        self.deadline.min(now + CONTROL_TIMEOUT)
                    } else {
                        self.startup
                    };
                    control.send(input.as_ref().unwrap(), "mcp_status", by)?;
                    status_follows_handshake = self.relay.ready();
                }
            }
            if self.decoder.terminal
                && control.outstanding.is_none()
                && let Some(input) = input.take()
            {
                input.finish().await?;
            }
            let wake = [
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
                () = self.stop.wait() => return Err(Failure::cancelled().into()),
                () = sleep_until(self.deadline) => return Err(Failure::timeout().into()),
                () = sleep_until(wake) => continue,
                accepted = poll_fn(|cx| receipt.as_mut().unwrap().started(cx)), if receipt.is_some() && !sent => {
                    if !accepted {
                        return Err(Failure::protocol("Claude app_tools prompt release was withdrawn.").into());
                    }
                    sent = true;
                    receipt.take();
                    init_by = Some(self.deadline.min(Instant::now() + INIT_TIMEOUT));
                }
                failure = async { input.as_mut().unwrap().failure().await }, if input.is_some() => return Err(failure.into()),
                reply = self.replies.recv(), if !self.decoder.terminal => {
                    let reply = reply.ok_or_else(|| server_error(true))?;
                    if let Some(answer) = self.relay.reply(reply, &mut calls, self.writer) {
                        input.as_ref().unwrap().send(answer)?;
                    }
                }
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
                    if kind == "control_cancel_request" {
                        self.relay.withdraw(&frame, &mut calls, self.writer)?;
                        continue;
                    }
                    if kind == "control_request" && frame["request"]["subtype"] == "mcp_message" {
                        let answers = self.relay.request(&frame, &mut calls, self.writer)?;
                        // Stdin is closed once the finished turn needs no more replies.
                        if let Some(input) = &input {
                            for answer in answers {
                                input.send(answer)?;
                            }
                        }
                        continue;
                    }
                    if kind == "control_response" {
                        let (subtype, body) = control.reply(&frame)?;
                        check_mode(body)?;
                        if subtype == "initialize" {
                            initialized_model = match body.get("model") {
                                Some(model) => Some(tool_inventory::label(model).ok_or_else(codec::invalid)?.to_owned()),
                                None => None,
                            };
                            next_status = Some(Instant::now());
                            continue;
                        }
                        let inventory = ToolInventory::from_status(body).ok_or_else(|| Failure::protocol("Claude sent malformed MCP inventory."))?;
                        let ready = status_matches(&inventory, self.config, sent || receipt.is_some())?;
                        if ready {
                            check_provenance(&body["mcpServers"][0])?;
                        }
                        // Claude's own report does not replace the observed handshake.
                        let ready = ready && status_follows_handshake;
                        if !ready {
                            next_status = Some(Instant::now() + startup_retry);
                            startup_retry = (startup_retry * 2).min(POLL);
                        } else if !self.decoder.terminal {
                            next_status = Some(Instant::now() + POLL);
                        }
                        if ready && !sent && receipt.is_none() {
                            if self.request.inventory_events {
                                self.writer.event(RunEvent::ToolInventory(inventory.clone()));
                            }
                            self.decoder.tool_inventory = Some(inventory);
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
                        continue;
                    }
                    check_mode(&frame)?;
                    if !carries_turn(kind, &frame) {
                        count_informational(kind, &mut ignored)?;
                        continue;
                    }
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
                        self.decoder.attest_app_init(frame["session_id"].as_str().unwrap(), frame["model"].as_str().unwrap());
                        self.relay.open_turn(&mut calls);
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
                    if kind == "result" {
                        for answer in self.relay.finish(&mut calls, self.writer) {
                            input.as_ref().unwrap().send(answer)?;
                        }
                    }
                    calls.observe(&frame, self.config, self.writer)?;
                    for answer in self.relay.reconcile(&mut calls, self.writer) {
                        input.as_ref().unwrap().send(answer)?;
                    }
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
            // The CLI writes its own error messages without asking a model.
            reported != "<synthetic>"
                && !reported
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

    fn attest_init(&self, frame: &Value, initial_model: Option<&str>) -> Result<ToolInventory> {
        let inventory = ToolInventory::from_init(frame).ok_or_else(|| {
            Failure::protocol("Claude sent malformed app_tools system/init inventory.")
        })?;
        if !status_matches(&inventory, self.config, true)?
            || !same_names(
                inventory.native_tools.as_deref().unwrap(),
                &self.config.native_tools,
            )
            || ["skills", "slash_commands"].into_iter().any(|extra| {
                frame
                    .get(extra)
                    .is_some_and(|names| !names.as_array().is_some_and(Vec::is_empty))
            })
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
            .filter(|model| {
                crate::providers::is_model_token(crate::providers::Provider::Claude, model)
            })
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

fn count_informational(kind: &str, ignored: &mut u32) -> Result<()> {
    // A long healthy run sends any number of heartbeats.
    *ignored += u32::from(kind != "keep_alive");
    if *ignored > MAX_IGNORED {
        return Err(Failure::protocol("Claude sent too many informational app_tools records.").into());
    }
    Ok(())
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
