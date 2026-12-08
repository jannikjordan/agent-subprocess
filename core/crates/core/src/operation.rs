//! The two operations: one provider run and one provider inventory.

use crate::auth::{Window, check_subscription};
use crate::discovery;
use crate::failure::{Error, Failure, Result, os_failure};
use crate::platform::{self, Platform};
use crate::process::{Invocation, Reply, Stop, StopReason, command, run_child};
use crate::protocol::{InventoryFrame, RunFrame, Writer};
use crate::providers::{Decoder, EventKind, Provider, Settings, command_options, recognized_error};
use serde_json::{Value, json};
use std::ffi::OsString;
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

fn unsupported_version(provider: Provider) -> Failure {
    Failure::new(
        "unsupported_setting",
        format!(
            "Use the verified provider CLI version: {}.",
            provider.cli_version()
        ),
    )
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
        let base = std::env::temp_dir();
        for attempt in 0u32..100 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.subsec_nanos());
            let path = base.join(format!(
                "provider-cli-check-{}-{nanos:x}-{attempt}",
                std::process::id()
            ));
            let builder = private_directory_builder();
            match builder.create(&path) {
                Ok(()) => return Ok(Self(platform::resolve(&path)?)),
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

/// A selected CLI and the version it reported.
struct Installation {
    argv: Vec<OsString>,
    version: Option<String>,
}

impl Installation {
    fn compatible(&self, provider: Provider) -> bool {
        self.version.as_deref() == Some(provider.cli_version())
    }
}

/// Match `[0-9]{1,9}(\.[0-9]{1,9}){2}([-+][A-Za-z0-9][A-Za-z0-9.+-]{0,40})?`.
fn is_semver(text: &str) -> bool {
    let (core, suffix) = match text.find(['-', '+']) {
        Some(index) => (&text[..index], Some(&text[index + 1..])),
        None => (text, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    let numbers = parts.len() == 3
        && parts
            .iter()
            .all(|part| (1..=9).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()));
    numbers
        && suffix.is_none_or(|suffix| {
            let bytes = suffix.as_bytes();
            bytes.first().is_some_and(u8::is_ascii_alphanumeric)
                && bytes.len() <= 41
                && bytes[1..]
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(byte))
        })
}

fn version_output_matches(provider: Provider, line: &str) -> bool {
    match provider {
        Provider::Codex => line.strip_prefix("codex-cli ").is_some_and(is_semver),
        Provider::Claude => line.strip_suffix(" (Claude Code)").is_some_and(is_semver),
    }
}

async fn read_version(
    provider: Provider,
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<Option<String>> {
    let mut version: Option<String> = None;
    let mut check = |record: &[u8]| {
        let line = record.trim_ascii();
        let line = std::str::from_utf8(line)
            .ok()
            .filter(|line| version_output_matches(provider, line));
        match (line, &version) {
            (Some(line), None) => {
                version = Some(line.to_owned());
                Ok(Reply::Nothing)
            }
            _ => Err(unsupported_version(provider)),
        }
    };
    let version_command = command(argv, ["--version"]);
    let invocation = Invocation {
        argv: &version_command,
        cwd,
        input: Vec::new(),
        interactive: false,
        label: "version",
    };
    match run_child(invocation, &mut check, stop, deadline, None).await {
        Ok((0, _)) => Ok(version),
        Ok(_) => Ok(None),
        Err(Error::Fail(failure)) if failure.code == "unsupported_setting" => Ok(None),
        Err(error) => Err(error),
    }
}

async fn find_installation(
    provider: Provider,
    platform: Platform,
    executable: Option<&[String]>,
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<Installation> {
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
        let version = read_version(provider, &argv, cwd, stop, deadline).await?;
        return Ok(Installation { argv, version });
    }
    let mut first_incompatible = None;
    for binary in discovery::host_candidates(provider, platform) {
        let argv = vec![binary.into_os_string()];
        let version = match read_version(provider, &argv, cwd, stop, deadline).await {
            Ok(version) => version,
            Err(Error::Os(_)) => continue,
            Err(error) => return Err(error),
        };
        let installation = Installation { argv, version };
        if installation.compatible(provider) {
            return Ok(installation);
        }
        first_incompatible.get_or_insert(installation);
    }
    first_incompatible.ok_or_else(|| {
        Failure::new(
            "cli_missing",
            "Install the requested official provider CLI.",
        )
        .into()
    })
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
    let (_, options) = command_options(&settings, &cwd)?;
    let argv = {
        let check = TemporaryDirectory::new()?;
        let installation = find_installation(
            request.provider,
            platform,
            request.executable.as_deref(),
            &check.0,
            stop,
            deadline,
        )
        .await?;
        if !installation.compatible(request.provider) {
            return Err(unsupported_version(request.provider).into());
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
    let run_command = command(&argv, options);
    let writer = state.writer;
    let mut started = || writer.event(EventKind::Started, None);
    let mut on_record = |record: &[u8]| state.record(record);
    let invocation = Invocation {
        argv: &run_command,
        cwd: &cwd,
        input: prompt.as_bytes().to_vec(),
        interactive: false,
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
    let installation = find_installation(
        info.provider,
        platform,
        executable,
        &check.0,
        stop,
        deadline,
    )
    .await?;
    info.executable = installation
        .argv
        .first()
        .map(|path| path.to_string_lossy().into_owned());
    info.version.clone_from(&installation.version);
    info.compatible = installation.compatible(info.provider);
    if !info.compatible {
        return Err(unsupported_version(info.provider).into());
    }
    let account = check_subscription(
        info.provider,
        &installation.argv,
        &check.0,
        stop,
        deadline,
        include_usage,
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
    fn version_output_follows_the_pins() {
        assert!(version_output_matches(Provider::Codex, "codex-cli 0.171.0"));
        assert!(version_output_matches(
            Provider::Codex,
            "codex-cli 0.170.0-alpha.1"
        ));
        assert!(!version_output_matches(Provider::Codex, "codex-cli 0.171"));
        assert!(version_output_matches(
            Provider::Claude,
            "2.1.330 (Claude Code)"
        ));
        assert!(!version_output_matches(Provider::Claude, "2.1.330"));
        assert!(!version_output_matches(Provider::Claude, "2.1.330 (Other)"));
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
