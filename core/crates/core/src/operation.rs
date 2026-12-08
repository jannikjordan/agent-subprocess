//! The two operations: one provider run and one provider inventory.

use crate::auth::{Window, account_launch, check_subscription, usage_launches};
use crate::compat::Installation;
use crate::discovery;
use crate::failure::{Error, Failure, Result, os_failure};
use crate::platform::{self, Platform};
use crate::process::{Invocation, Reply, Stop, StopReason, command, run_child};
use crate::protocol::{InventoryFrame, RunFrame, Writer};
use crate::providers::{
    Decoder, EventKind, Launch, Permission, Provider, Settings, claude_launch, codex_run_launch,
    recognized_error, run_launch,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

const MAX_PROMPT_BYTES: usize = 1_048_576;
const MAX_ANSWER_BYTES: usize = 4_194_304;

/// The latest deadline the core schedules, far beyond any real budget.
const LONGEST_DEADLINE: Duration = Duration::from_secs(10 * 365 * 24 * 3600);

/// The operation deadline, counted from receipt of the operation frame.
pub fn deadline_after(seconds: f64, start: Instant) -> Instant {
    let budget = Duration::try_from_secs_f64(seconds).unwrap_or(LONGEST_DEADLINE);
    start + budget.min(LONGEST_DEADLINE)
}

fn check_platform() -> std::result::Result<Platform, Failure> {
    platform::current().ok_or_else(|| {
        Failure::new(
            "unsupported_setting",
            "Provider processes require macOS, Windows or Linux.",
        )
    })
}

/// Owner-only on POSIX; on Windows the user's temp directory ACL applies.
fn private_directory_builder() -> std::fs::DirBuilder {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
}

/// A private, uniquely named directory for probes, removed on drop.
struct TemporaryDirectory(PathBuf);

impl TemporaryDirectory {
    fn new() -> std::io::Result<Self> {
        Self::new_in(platform::temp_bases())
    }

    /// Create the directory in the first usable base, as Python's
    /// `tempfile` does, so one stale override does not block every probe.
    fn new_in(bases: impl IntoIterator<Item = PathBuf>) -> std::io::Result<Self> {
        bases
            .into_iter()
            .find_map(|base| Self::create_in(&base).ok())
            .ok_or_else(|| {
                // Python's tempfile raises FileNotFoundError here too.
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no usable temporary directory",
                )
            })
    }

    fn create_in(base: &Path) -> std::io::Result<Self> {
        for attempt in 0u32..100 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.subsec_nanos());
            let path = base.join(format!(
                "provider-cli-check-{}-{nanos:x}-{attempt}",
                std::process::id()
            ));
            match private_directory_builder().create(&path) {
                Ok(()) => {
                    // Owned from creation, so a failed resolution removes it.
                    let mut directory = Self(path);
                    directory.0 = platform::resolve(&directory.0)?;
                    return Ok(directory);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::other("no unique probe directory"))
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn find_installation<'a>(
    provider: Provider,
    platform: Platform,
    executable: Option<&[String]>,
    launches: &[&Launch],
    cwd: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
) -> Result<Installation<'a>> {
    let candidate = |argv| Installation::new(provider, argv, cwd, stop, deadline);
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
    for binary in discovery::host_candidates(provider, platform) {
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

/// Validate an executable override from the SDK: an absolute path without NUL.
fn check_executable(executable: Option<&[String]>) -> std::result::Result<(), Failure> {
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
}

impl RunState<'_> {
    fn record(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        let Some((kind, value)) = self.decoder.decode(record)? else {
            return Ok(Reply::Nothing);
        };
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
    let settings = Settings {
        provider: request.provider,
        model: request.model.as_deref(),
        effort: request.effort.as_deref(),
        permissions: &request.permissions,
    };
    let (_, run) = run_launch(&settings, &cwd)?;
    let argv = {
        let check = TemporaryDirectory::new()?;
        let account = account_launch(request.provider, &check.0);
        let installation = find_installation(
            request.provider,
            platform,
            request.executable.as_deref(),
            &[&account, &run],
            &check.0,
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
            &check.0,
            stop,
            deadline,
            false,
        )
        .await?;
        installation.argv
    };
    let run_command = command(&argv, run.argv());
    let writer = state.writer;
    let mut started = || writer.event(EventKind::Started, None);
    let mut on_record = |record: &[u8]| state.record(record);
    let invocation = Invocation {
        argv: &run_command,
        cwd: &cwd,
        input: prompt.as_bytes().to_vec(),
        interactive: false,
        blank_records: false,
        label: "run",
    };
    let (code, stderr) = run_child(
        invocation,
        &mut on_record,
        stop,
        deadline,
        Some(&mut started),
    )
    .await?;
    let decoder = &state.decoder;
    if let Some(error) = &decoder.error {
        let error = if error.code == "provider_error" {
            recognized_error(&stderr).unwrap_or_else(|| error.clone())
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
        if let Some(error) = decoder.hint.clone().or_else(|| recognized_error(&stderr)) {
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
}

impl RunOutcome {
    /// The `finished` result. Call it only after the last process of the
    /// operation is gone: an invalid frame that arrives until then still
    /// turns the result into `invalid_request` (docs/protocol.md).
    pub fn finish(self, stop: &Stop) -> Value {
        let error = if stop.reason() == Some(StopReason::Invalid) {
            Some(Failure::invalid_frame())
        } else {
            self.error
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
pub async fn run(request: RunFrame, writer: &Writer, stop: &Stop, start: Instant) -> RunOutcome {
    let deadline = deadline_after(request.deadline_seconds, start);
    let permissions = if request.permissions == "workspace_read" {
        crate::providers::Permission::WorkspaceRead
    } else {
        crate::providers::Permission::PromptOnly
    };
    let mut state = RunState {
        decoder: Decoder::new(request.provider, permissions),
        answer_bytes: 0,
        writer,
    };
    let outcome = execute(&request, &mut state, stop, deadline).await;
    RunOutcome {
        run_id: request.run_id,
        provider: request.provider,
        error: outcome.err().map(Error::into_failure),
        decoder: state.decoder,
    }
}

/// One inventory entry, built up as the probes succeed.
pub struct ProviderInfo {
    provider: Provider,
    executable: Option<String>,
    version: Option<String>,
    compatible: bool,
    auth_status: &'static str,
    plan: Option<String>,
    limits: Vec<Window>,
    usage_status: &'static str,
    error: Option<Failure>,
}

impl ProviderInfo {
    fn to_json(&self) -> Value {
        json!({
            "provider": self.provider.name(),
            "executable": self.executable,
            "version": self.version,
            "compatible": self.compatible,
            "auth_status": self.auth_status,
            "plan": self.plan,
            "limits": self.limits.iter().map(Window::to_json).collect::<Vec<_>>(),
            "usage_status": self.usage_status,
            "error": self.error.as_ref().map(Failure::to_json),
        })
    }
}

async fn probe_provider(
    info: &mut ProviderInfo,
    executable: Option<&[String]>,
    include_usage: bool,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    let platform = check_platform()?;
    check_executable(executable)?;
    let check = TemporaryDirectory::new()?;
    // Compatible means: account status and a prompt_only run can launch.
    let run = match info.provider {
        Provider::Codex => codex_run_launch(Permission::PromptOnly, None, None, &check.0),
        Provider::Claude => claude_launch(Permission::PromptOnly, None, None, "text"),
    };
    let account = account_launch(info.provider, &check.0);
    let mut installation = find_installation(
        info.provider,
        platform,
        executable,
        &[&account, &run],
        &check.0,
        stop,
        deadline,
    )
    .await?;
    info.executable = installation
        .argv
        .first()
        .map(|path| path.to_string_lossy().into_owned());
    info.compatible = installation.compatible();
    let outcome = account_info(
        info,
        &mut installation,
        &check.0,
        include_usage,
        stop,
        deadline,
    )
    .await;
    // Read last, so that it cannot use up the time of the checks.
    info.version = installation.read_version().await?;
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
    fn a_stale_temp_base_falls_back_to_the_next() {
        let usable = platform::resolve(&std::env::temp_dir()).unwrap();
        let stale = usable.join(format!("missing-temp-base-{}", std::process::id()));
        let directory = TemporaryDirectory::new_in([stale.clone(), usable.clone()]).unwrap();
        assert!(directory.0.starts_with(&usable) && directory.0.is_dir());
        let path = directory.0.clone();
        drop(directory);
        assert!(!path.exists());
        let error = TemporaryDirectory::new_in([stale]).err().unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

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
