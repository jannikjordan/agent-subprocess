//! The two operations: one provider run and one provider inventory.

use crate::auth::{Window, account_launch, check_subscription, usage_launches};
use crate::claims::{Claim, Store};
use crate::compat::{HelpCache, Installation};
use crate::discovery;
#[cfg(test)]
use crate::evidence::{self, Retention, RunRoute};
use crate::failure::{Error, Failure, Result, os_failure};
#[cfg(test)]
use crate::platform::schema_file::SchemaFile;
use crate::platform::{self, Platform};
use crate::process::{
    Invocation, Reply, Stop, StopReason, check_deadline, command, restricted_environment, run_child,
};
use crate::protocol::{InventoryFrame, RunFrame, Writer};
use crate::providers::{
    Decoder, EventKind, Launch, Permission, Provider, Session, Settings, claude_launch,
    claude_session, codex_app_server, codex_run_launch, config_path, run_launch,
};
#[cfg(test)]
use crate::schema_subset::Schema;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

const MAX_PROMPT_BYTES: usize = 1_048_576;
const MAX_ANSWER_BYTES: usize = 4_194_304;

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_RUN_DELAY: Duration;
    pub(crate) static TEST_DISCOVERY_CANDIDATES: Vec<std::path::PathBuf>;
}

/// The latest deadline the core schedules, far beyond any real budget.
const LONGEST_DEADLINE: Duration = Duration::from_secs(10 * 365 * 24 * 3600);

/// The operation deadline, counted from `start`, the receipt of the request
/// frame whose budget the SDK measured at its write.
pub fn deadline_after(seconds: f64, start: Instant) -> Instant {
    let budget = Duration::try_from_secs_f64(seconds).unwrap_or(LONGEST_DEADLINE);
    start + budget.min(LONGEST_DEADLINE)
}

pub(crate) fn check_platform() -> std::result::Result<Platform, Failure> {
    platform::current().ok_or_else(|| {
        Failure::new(
            "unsupported_setting",
            "Provider processes require macOS, Windows or Linux.",
        )
    })
}

pub(crate) async fn find_installation<'a>(
    provider: Provider,
    platform: Platform,
    executable: Option<&[String]>,
    launches: &[&Launch],
    cwd: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
) -> Result<Installation<'a>> {
    select_installation(
        provider,
        platform,
        executable,
        (launches, HelpCache::default()),
        cwd,
        stop,
        deadline,
    )
    .await
}

async fn select_installation<'a>(
    provider: Provider,
    platform: Platform,
    executable: Option<&[String]>,
    (launches, help): (&[&Launch], HelpCache),
    cwd: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
) -> Result<Installation<'a>> {
    let candidate = |argv| Installation::new(provider, argv, cwd, stop, deadline, help.clone());
    if let Some(executable) = executable {
        let binary = platform::resolve(Path::new(&executable[0]))?;
        if platform == Platform::Win32
            && !binary
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        {
            return Err(Failure::new(
                "unsupported_setting",
                "Windows requires a native .exe provider launcher.",
            )
            .into());
        }
        let argv = command(&[binary.into_os_string()], &executable[1..]);
        let mut installation = candidate(argv);
        installation.check(launches).await?;
        return Ok(installation);
    }
    let mut first_incompatible = None;
    let mut denial = None;
    let mut launch_error = None;
    let candidates = || discovery::host_candidates(provider, platform);
    #[cfg(test)]
    let candidates = || {
        TEST_DISCOVERY_CANDIDATES
            .try_with(Clone::clone)
            .unwrap_or_else(|_| candidates())
    };
    for binary in candidates() {
        let mut installation = candidate(vec![binary.into_os_string()]);
        match installation.check(launches).await {
            Ok(()) => {}
            // A later candidate may still work; a vanished one explains nothing.
            Err(Error::Os(error)) => {
                match error.kind() {
                    std::io::ErrorKind::NotFound => {}
                    std::io::ErrorKind::PermissionDenied => {
                        denial.get_or_insert(error);
                    }
                    _ => {
                        launch_error.get_or_insert(error);
                    }
                }
                continue;
            }
            Err(error) => return Err(error),
        }
        if installation.compatible() {
            return Ok(installation);
        }
        first_incompatible.get_or_insert(installation);
    }
    without_compatible(first_incompatible, denial.or(launch_error))
}

/// What discovery reports when no candidate is compatible.
fn without_compatible<T>(incompatible: Option<T>, error: Option<std::io::Error>) -> Result<T> {
    match (incompatible, error) {
        (Some(installation), _) => Ok(installation),
        (None, Some(error)) => Err(error.into()),
        (None, None) => Err(Failure::new(
            "cli_missing",
            "Install the requested official provider CLI.",
        )
        .into()),
    }
}

/// The private directory the probes of `provider` run in. Codex settings
/// name it in text, so only Codex needs a Unicode path.
fn probe_directory(provider: Provider) -> std::io::Result<platform::TemporaryDirectory> {
    match provider {
        Provider::Codex => platform::TemporaryDirectory::new_unicode(),
        Provider::Claude => platform::TemporaryDirectory::new(),
    }
}

/// Validate an executable override from the SDK: an absolute path without NUL.
pub(crate) fn check_executable(executable: Option<&[String]>) -> std::result::Result<(), Failure> {
    let valid = executable.is_none_or(|argv| {
        Path::new(&argv[0]).is_absolute() && argv.iter().all(|arg| !arg.contains('\0'))
    });
    if valid {
        Ok(())
    } else {
        Err(Failure::new(
            "invalid_request",
            "Use a trusted provider command with an absolute executable path.",
        ))
    }
}

/// Python's `str.isspace`, which also counts the ASCII separators.
fn is_python_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

/// State shared by a run's record handler.
struct RunState<'a> {
    decoder: Decoder,
    answer_bytes: usize,
    writer: &'a Writer,
    claim: Option<Claim>,
    #[cfg(test)]
    schema: Option<Schema>,
    #[cfg(test)]
    schema_file: Option<SchemaFile>,
}

impl RunState<'_> {
    fn record(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        let Some((kind, value)) = self.decoder.decode(record)? else {
            return Ok(Reply::Nothing);
        };
        #[cfg(debug_assertions)]
        if kind == EventKind::Activity && crate::hooks::enabled(crate::hooks::PANIC_ON_ACTIVITY) {
            panic!("test hook: panic during a run");
        }
        if matches!(kind, EventKind::AnswerSnapshot | EventKind::AnswerDelta) {
            self.answer_bytes += value.len();
            if self.answer_bytes > MAX_ANSWER_BYTES {
                return Err(Failure::protocol(
                    "The CLI exceeded the 4 MiB answer limit.",
                ));
            }
        }
        self.writer.event(kind, Some(value));
        Ok(Reply::Nothing)
    }
}

async fn execute(
    request: &RunFrame,
    state: &mut RunState<'_>,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    // A late frame times out before anything else is checked, so it never
    // reports a settings or path error.
    check_deadline(deadline)?;
    #[cfg(test)]
    if let Ok(delay) = TEST_RUN_DELAY.try_with(|delay| *delay) {
        // Exercise the real run deadline without depending on a child process clock.
        return crate::process::before_stop(tokio::time::sleep(delay), stop, deadline)
            .await
            .map_err(Into::into);
    }
    let platform = check_platform()?;
    let cwd = platform::resolve(Path::new(&request.cwd))
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| Failure::new("invalid_request", "Choose an existing working directory."))?;
    let prompt = &request.prompt;
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(Failure::new("invalid_request", "The prompt exceeds the 1 MiB limit.").into());
    }
    if prompt.chars().all(is_python_space) || prompt.contains('\0') {
        return Err(Failure::new(
            "invalid_request",
            "Supply a nonempty prompt without NUL characters.",
        )
        .into());
    }
    check_executable(request.executable.as_deref())?;
    #[cfg(test)]
    let schema = request
        .output_schema
        .as_ref()
        .map(|raw| {
            Schema::compile(raw.get().as_bytes()).map_err(|_| {
                Failure::new(
                    "invalid_request",
                    "The output schema is outside the supported subset.",
                )
            })
        })
        .transpose()?;
    let settings = Settings {
        provider: request.provider,
        model: request.selection.model.as_deref(),
        effort: request.selection.effort.as_deref(),
        permissions: &request.permissions,
        persistent: request.persistent,
        resume_session_id: request.resume_session_id.as_deref(),
    };
    let (_permissions, session, run) = run_launch(&settings, &cwd)?;
    #[cfg(test)]
    let (run, schema_operand) = {
        let mut run = run;
        let operand = if let Some(schema) = schema {
            let retention = match session {
                Session::Resume(_) => Retention::Resume,
                Session::Persistent => Retention::Persistent,
                Session::Ephemeral => Retention::Ephemeral,
            };
            let route = RunRoute {
                provider: request.provider,
                platform,
                permission: _permissions,
                retention,
            };
            if !evidence::supports_output_schema(route, request.executable.as_deref()) {
                return Err(Failure::new(
                    "unsupported_setting",
                    "This run route does not support output schemas.",
                )
                .into());
            }
            state.schema = Some(schema);
            state.decoder.enable_output_schema();
            Some(run.add_output_schema(request.provider))
        } else {
            None
        };
        (run, operand)
    };
    let argv = {
        let check = probe_directory(request.provider)?;
        let account = account_launch(request.provider, check.path())?;
        let installation = find_installation(
            request.provider,
            platform,
            request.executable.as_deref(),
            &[&account, &run],
            check.path(),
            stop,
            deadline,
        )
        .await?;
        if let Some(problem) = installation.problem {
            return Err(Failure::new("unsupported_setting", problem).into());
        }
        check_subscription(
            request.provider,
            &installation.argv,
            check.path(),
            stop,
            deadline,
            false,
        )
        .await?;
        installation.argv
    };
    if let Session::Resume(id) = session {
        let provider = request.provider;
        // run_child uses the same cached restricted launch environment.
        let store = Store::new(provider, provider.store(&restricted_environment(), &cwd));
        state.claim = Some(store.claim(id, true, stop, deadline).await?);
    }
    let run_command = command(&argv, run.argv());
    #[cfg(test)]
    let run_command = {
        let mut command = run_command;
        if let (Some(schema), Some(operand)) = (&state.schema, schema_operand) {
            let value = match request.provider {
                Provider::Claude => std::ffi::OsStr::new(schema.compact()),
                Provider::Codex => state
                    .schema_file
                    .insert(SchemaFile::new(&cwd, schema.compact().as_bytes())?)
                    .path_for_launch()?
                    .as_os_str(),
            };
            operand.bind(&mut command[argv.len()..], value);
        }
        command
    };
    let writer = state.writer;
    let mut started = || writer.event(EventKind::Started, None);
    let mut on_record = |record: &[u8]| state.record(record);
    let invocation = Invocation {
        argv: &run_command,
        cwd: &cwd,
        input: prompt.as_bytes().to_vec(),
        interactive: false,
        blank_records: false,
        label: hook_label!("run"),
    };
    let exit = run_child(
        invocation,
        &mut on_record,
        stop,
        deadline,
        Some(&mut started),
    )
    .await?;
    let decoder = &state.decoder;
    // A terminal result decoded within the budget stands, however the
    // drain after the exit ended; without one, the output missing at the
    // end could have decided the run.
    if let Some(failure) = exit.incomplete()
        && !decoder.terminal
    {
        return Err(failure.into());
    }
    let (code, stderr) = (exit.code, exit.stderr);
    if let Some(error) = &decoder.error {
        let error = if error.code == "provider_error" {
            decoder.recognize(&stderr).unwrap_or_else(|| error.clone())
        } else {
            error.clone()
        };
        return Err(error.into());
    }
    let answered = decoder
        .text
        .as_deref()
        .is_some_and(|text| !text.chars().all(is_python_space));
    if code != 0 || !decoder.terminal || !answered {
        if let Some(error) = decoder.hint.clone().or_else(|| decoder.recognize(&stderr)) {
            return Err(error.into());
        }
        if code != 0 && decoder.terminal {
            return Err(Failure::new(
                "provider_error",
                "The CLI exited unsuccessfully after its terminal event.",
            )
            .into());
        }
        return Err(Failure::protocol("The CLI exited without a usable terminal answer.").into());
    }
    Ok(())
}

/// A run's outcome before the core settles its orphans.
pub struct RunOutcome {
    run_id: String,
    provider: Provider,
    error: Option<Failure>,
    decoder: Decoder,
    claim: Option<Claim>,
    #[cfg(test)]
    schema_file: Option<SchemaFile>,
}

impl RunOutcome {
    /// The `finished` result. Call it only after the last process of the
    /// operation is gone: an invalid frame that arrives until then still
    /// turns the result into `invalid_request` (docs/protocol.md).
    pub fn finish(self, stop: &Stop) -> Value {
        #[cfg(test)]
        drop(self.schema_file);
        let release_error = Claim::release(self.claim).err();
        let error = if stop.reason() == Some(StopReason::Invalid) {
            Some(Failure::invalid_frame())
        } else {
            self.error.or(release_error)
        };
        let status = match error.as_ref().map(|failure| failure.code) {
            None => "succeeded",
            Some("timeout") => "timed_out",
            Some("cancelled") => "cancelled",
            Some(_) => "failed",
        };
        let decoder = self.decoder;
        json!({
            "run_id": self.run_id,
            "provider": self.provider.name(),
            "status": status,
            "text": if error.is_none() { decoder.text } else { None },
            "error": error.as_ref().map(Failure::to_json),
            "native_session_id": decoder.native_session_id,
            "actual_model": decoder.actual_model,
            "usage": decoder.usage,
        })
    }
}

/// Run one provider session and return its outcome.
pub async fn run(request: RunFrame, writer: &Writer, stop: &Stop, deadline: Instant) -> RunOutcome {
    let permissions = if request.permissions == "workspace_read" {
        crate::providers::Permission::WorkspaceRead
    } else {
        crate::providers::Permission::PromptOnly
    };
    let mut state = RunState {
        decoder: Decoder::new(request.provider, permissions)
            .persistent(request.persistent, request.resume_session_id.as_deref()),
        answer_bytes: 0,
        writer,
        claim: None,
        #[cfg(test)]
        schema: None,
        #[cfg(test)]
        schema_file: None,
    };
    #[cfg(test)]
    let schema_requested = request.output_schema.is_some();
    let execution = execute(&request, &mut state, stop, deadline);
    #[cfg(test)]
    let outcome = if schema_requested {
        crate::process::CHECK_RUN_ARGUMENTS
            .scope((), execution)
            .await
    } else {
        execution.await
    };
    #[cfg(not(test))]
    let outcome = execution.await;
    RunOutcome {
        run_id: request.run_id,
        provider: request.provider,
        error: outcome.err().map(Error::into_failure),
        decoder: state.decoder,
        claim: state.claim,
        #[cfg(test)]
        schema_file: state.schema_file,
    }
}

/// One inventory entry, built up as the probes succeed.
pub struct ProviderInfo {
    provider: Provider,
    executable: Option<String>,
    version: Option<String>,
    compatible: bool,
    interactive: bool,
    auth_status: &'static str,
    plan: Option<String>,
    limits: Vec<Window>,
    usage_status: &'static str,
    error: Option<Failure>,
}

impl ProviderInfo {
    fn to_json(&self) -> Value {
        let mut entry = json!({
            "provider": self.provider.name(),
            "executable": self.executable,
            "version": self.version,
            "compatible": self.compatible,
            "auth_status": self.auth_status,
            "plan": self.plan,
            "limits": self.limits.iter().map(Window::to_json).collect::<Vec<_>>(),
            "usage_status": self.usage_status,
            "error": self.error.as_ref().map(Failure::to_json),
        });
        if self.interactive {
            let mut features = vec![crate::evidence::INTERACTIVE];
            features.extend(
                crate::evidence::PERMISSION_MODES
                    .iter()
                    .map(|&(_, feature)| feature)
                    .filter(|feature| crate::evidence::supports(self.provider, feature)),
            );
            entry["features"] = json!(features);
        }
        entry
    }
}

async fn probe_provider(
    info: &mut ProviderInfo,
    executable: Option<&[String]>,
    include_usage: bool,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    check_deadline(deadline)?;
    let platform = check_platform()?;
    check_executable(executable)?;
    let check = probe_directory(info.provider)?;
    // Compatible means: account status and a prompt_only run can launch.
    let run = match info.provider {
        Provider::Codex => codex_run_launch(
            Permission::PromptOnly,
            None,
            None,
            config_path(check.path())?,
            Session::Ephemeral,
        ),
        Provider::Claude => claude_launch(
            Permission::PromptOnly,
            None,
            None,
            "text",
            Session::Ephemeral,
        ),
    };
    let account = account_launch(info.provider, check.path())?;
    let provider = info.provider;
    let help = HelpCache::default();
    let (outcome, interactive) = tokio::join!(
        async {
            let mut installation = select_installation(
                provider,
                platform,
                executable,
                (&[&account, &run], help.clone()),
                check.path(),
                stop,
                deadline,
            )
            .await?;
            info.executable = installation
                .argv
                .first()
                .map(|path| platform::display_path(path));
            info.compatible = installation.compatible();
            let outcome = account_info(
                info,
                &mut installation,
                check.path(),
                include_usage,
                stop,
                deadline,
            )
            .await;
            info.version = installation.read_version().await?;
            outcome
        },
        async {
            let requirements = match provider {
                Provider::Claude if claude_session::supported(provider) => {
                    claude_session::requirements()
                }
                Provider::Codex
                    if crate::evidence::supports(provider, crate::evidence::INTERACTIVE) =>
                {
                    codex_app_server::launch()
                }
                _ => return false,
            };
            select_installation(
                provider,
                platform,
                executable,
                (&[&requirements], help.clone()),
                check.path(),
                stop,
                deadline,
            )
            .await
            .is_ok_and(|candidate| candidate.compatible())
        },
    );
    info.interactive = interactive;
    outcome
}

/// Add the subscription results of a compatible installation.
async fn account_info(
    info: &mut ProviderInfo,
    installation: &mut Installation<'_>,
    cwd: &Path,
    include_usage: bool,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    if let Some(problem) = installation.problem.clone() {
        return Err(Failure::new("unsupported_setting", problem).into());
    }
    let usage = include_usage
        && installation
            .missing(&usage_launches(info.provider).iter().collect::<Vec<_>>())
            .await?
            .is_none();
    let account = check_subscription(
        info.provider,
        &installation.argv,
        cwd,
        stop,
        deadline,
        usage,
    )
    .await?;
    info.auth_status = "signed_in";
    info.plan = Some(account.plan);
    if !account.limits.is_empty() {
        info.usage_status = "available";
    }
    info.limits = account.limits;
    Ok(())
}

async fn provider_info(
    provider: Provider,
    executable: Option<&[String]>,
    include_usage: bool,
    stop: &Stop,
    deadline: Instant,
) -> ProviderInfo {
    let mut info = ProviderInfo {
        provider,
        executable: None,
        version: None,
        compatible: false,
        interactive: false,
        auth_status: "unknown",
        plan: None,
        limits: Vec::new(),
        usage_status: if include_usage {
            "unavailable"
        } else {
            "not_requested"
        },
        error: None,
    };
    match probe_provider(&mut info, executable, include_usage, stop, deadline).await {
        Ok(()) => {}
        Err(Error::Fail(failure)) => {
            info.auth_status = match failure.code {
                "auth_required" => "signed_out",
                "subscription_required" => "subscription_required",
                _ => "unknown",
            };
            info.error = Some(failure);
        }
        Err(Error::Os(error)) => info.error = Some(os_failure(&error)),
    }
    info
}

/// Probe both providers concurrently and return their entries.
pub async fn inventory(request: InventoryFrame, stop: &Stop, start: Instant) -> Vec<ProviderInfo> {
    let deadline = deadline_after(request.deadline_seconds, start);
    let (codex, claude) = tokio::join!(
        provider_info(
            Provider::Codex,
            request.codex.as_deref(),
            request.include_usage,
            stop,
            deadline
        ),
        provider_info(
            Provider::Claude,
            request.claude.as_deref(),
            request.include_usage,
            stop,
            deadline
        ),
    );
    vec![codex, claude]
}

/// The `finished` inventory entries, built after the last probe process is
/// gone, so that an invalid frame until then fails every entry.
pub fn finish_inventory(entries: Vec<ProviderInfo>, stop: &Stop) -> Vec<Value> {
    let invalid = stop.reason() == Some(StopReason::Invalid);
    entries
        .into_iter()
        .map(|mut info| {
            if invalid {
                info.error = Some(Failure::invalid_frame());
            }
            info.to_json()
        })
        .collect()
}

/// The inventory answer to an invalid `list_providers` frame.
pub fn invalid_inventory() -> Vec<Value> {
    Provider::ALL
        .iter()
        .map(|provider| {
            json!({
                "provider": provider.name(),
                "executable": null,
                "version": null,
                "compatible": false,
                "auth_status": "unknown",
                "plan": null,
                "limits": [],
                "usage_status": "not_requested",
                "error": Failure::new("invalid_request", "The request frame is invalid.").to_json(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_denied_candidate_is_not_reported_as_missing() {
        let code = |denial| match without_compatible::<()>(None, denial) {
            Err(Error::Os(error)) => os_failure(&error).code,
            Err(Error::Fail(failure)) => failure.code,
            Ok(()) => "ok",
        };
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(code(Some(denied)), "permission_denied");
        assert_eq!(code(None), "cli_missing");
    }

    #[test]
    fn huge_deadlines_are_clamped() {
        let start = Instant::now();
        assert_eq!(deadline_after(f64::MAX, start), start + LONGEST_DEADLINE);
        assert_eq!(
            deadline_after(1.5, start),
            start + Duration::from_millis(1500)
        );
    }
}
