//! Report and run the CLI's own update for the two official layouts.

use super::verify::{self, Context, Destination, destination_failure, failure};
use super::{channel, offer_manual_route, report_error, settled, transport};
use crate::claims::LockedFile;
use crate::compat::{self, HelpCache, Installation};
use crate::discovery;
use crate::failure::Failure;
use crate::platform::{self, Environment, TemporaryDirectory};
use crate::process::{self, Spec, Stop};
use crate::providers::Provider;
use crate::{operation, protocol};
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::io::Read;
use std::path::{Path, PathBuf};
use tokio::time::Instant;

const CLAUDE_RELEASES: &str = "https://downloads.claude.ai/claude-code-releases";
const CODEX_LATEST: &str = "https://releases.openai.com/codex/channels/latest";
/// Set for the update process only, so `codex update` leaves its managed
/// background server alone instead of restarting it inside our process tree.
const SKIP_SERVER_RESTART: (&str, &str) = ("CODEX_EXEC_SERVER_URL", "none");

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Check,
    Update,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Update => "update",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(rename = "type")]
    _kind: String,
    #[serde(rename = "operation_id")]
    _id: String,
    #[serde(rename = "provider")]
    _provider: String,
    action: Action,
    deadline_seconds: f64,
    #[serde(default)]
    custom_executable: bool,
}

pub(crate) async fn run(
    id: protocol::RunIdentity,
    request: Option<Request>,
    stop: &Stop,
    start: Instant,
) -> Value {
    let mut result = json!({"operation_id": id.run_id, "provider": id.provider.name()});
    if let Some(request) = &request {
        result["action"] = json!(request.action.name());
    }
    let outcome = async {
        let request = request
            .filter(|request| {
                request.deadline_seconds.is_finite() && request.deadline_seconds > 0.0
            })
            .ok_or_else(Failure::invalid_frame)?;
        let deadline = operation::deadline_after(request.deadline_seconds, start);
        process::check_deadline(deadline)?;
        if request.custom_executable {
            return Err(refusal("custom_executable"));
        }
        let operation = Operation {
            provider: id.provider,
            stop,
            deadline,
        };
        match request.action {
            Action::Check => operation.check(&mut result).await,
            Action::Update => operation.update(&mut result).await,
        }
    }
    .await;
    if let Err(error) = settled(outcome, stop) {
        report_error(&mut result, id.provider, &error);
        // A failed check still names the installed CLI, and a failed update
        // the version it started from.
        let kept: &[&str] = match error.code {
            "update_check_failed" => &["installed"],
            "installer_selection_mismatch" => &["before", "after", "selected", "remedy"],
            "installer_unavailable" => &["setup_url", "remedy"],
            _ => &["before"],
        };
        result.as_object_mut().unwrap().retain(|name, _| {
            ["operation_id", "provider", "action", "outcome", "error"].contains(&name.as_str())
                || kept.contains(&name.as_str())
        });
    }
    result
}

fn refusal(reason: &'static str) -> Failure {
    Failure::new("installer_unavailable", "Use the official setup instructions.")
        .with_reason(reason)
}

/// The CLI discovery offers first, whatever its compatibility or sign-in.
struct Selected {
    launcher: PathBuf,
    binary: PathBuf,
    executable: String,
    version: String,
}

impl Selected {
    fn artifact(&self) -> Value {
        json!({"executable": self.executable, "version": self.version})
    }
}

struct Operation<'a> {
    provider: Provider,
    stop: &'a Stop,
    deadline: Instant,
}

impl Operation<'_> {
    async fn check(&self, result: &mut Value) -> Result<(), Failure> {
        let selected = self.select().await?;
        result["installed"] = selected.artifact();
        result["outcome"] = json!("checked");
        if self.official_root(&selected).is_none() {
            let reason = "package_managed_installation";
            result["reason"] = json!(reason);
            offer_manual_route(result, self.provider, reason);
            return Ok(());
        }
        let source = match self.provider {
            Provider::Codex => CODEX_LATEST.to_owned(),
            Provider::Claude => {
                let channel = channel::read(platform::environment(), self.stop, self.deadline)
                    .await
                    .map_err(|error| error.into_failure())?;
                let Some(channel) = channel else {
                    result["reason"] = json!("update_channel_unknown");
                    return Ok(());
                };
                format!("{CLAUDE_RELEASES}/{channel}")
            }
        };
        let available = self.available_version(&source).await?;
        let newer = compat::is_newer_release(self.provider, &available, &selected.version)
            .ok_or_else(check_failed)?;
        result["available_version"] = json!(available);
        result["update_available"] = json!(newer);
        Ok(())
    }

    async fn update(&self, result: &mut Value) -> Result<(), Failure> {
        let home = platform::home_directory()
            .and_then(|path| platform::resolve(&path).ok())
            .ok_or_else(destination_failure)?;
        let _claim = claim(&home)?;
        let selected = self.select().await?;
        let destination = Destination {
            launcher: selected.launcher.clone(),
            root: self
                .official_root(&selected)
                .ok_or_else(|| refusal("package_managed_installation"))?,
        };
        let scratch = TemporaryDirectory::new().map_err(|_| destination_failure())?;
        let ctx = Context {
            cwd: scratch.path(),
            env: verify::environment(&home),
            stop: self.stop,
            deadline: self.deadline,
        };
        destination
            .fingerprint(&ctx)
            .await?
            .ok_or_else(destination_failure)?;

        result["before"] = selected.artifact();
        self.launch(&destination.launcher, scratch.path()).await?;

        let after = destination
            .fingerprint(&ctx)
            .await?
            .ok_or_else(destination_failure)?;
        let version = self
            .version(&after.binary)
            .await?
            .ok_or_else(destination_failure)?;
        let selection = self.select().await;
        if destination.fingerprint(&ctx).await?.as_ref() != Some(&after) {
            return Err(destination_failure());
        }
        let executable = after.binary.to_str().ok_or_else(destination_failure)?;
        result["after"] = json!({"executable": executable, "version": version});
        let matches = selection.as_ref().is_ok_and(|selection| {
            selection.binary == after.binary && selection.version == version
        });
        if !matches {
            if let Ok(selection) = selection {
                result["selected"] = selection.artifact();
            }
            result["remedy"] = json!("use_verified_executable");
            return Err(failure("installer_selection_mismatch"));
        }
        result["outcome"] = json!(if version == selected.version {
            "unchanged"
        } else {
            "updated"
        });
        Ok(())
    }

    fn check_running(&self) -> Result<(), Failure> {
        if self.stop.is_set() {
            return Err(crate::host_auth::interruption(self.stop));
        }
        process::check_deadline(self.deadline)
    }

    /// The version banner of one binary, None when it reports none.
    async fn version(&self, binary: &Path) -> Result<Option<String>, Failure> {
        let neutral = operation::probe_directory(self.provider).map_err(|_| destination_failure())?;
        let version = Installation::new(
            self.provider,
            vec![binary.as_os_str().into()],
            neutral.path(),
            self.stop,
            self.deadline,
            HelpCache::default(),
        )
        .version_facts()
        .await
        .map(|facts| facts.version())
        .map_err(|error| error.into_failure());
        process::settle_orphans(self.deadline).await?;
        // A probe that was stopped says nothing about the binary.
        self.check_running()?;
        version
    }

    async fn select(&self) -> Result<Selected, Failure> {
        let platform = operation::check_platform()?;
        for (launcher, binary) in discovery::host_launchers(self.provider, platform) {
            if let Some(version) = self.version(&binary).await? {
                let executable = binary.to_str().ok_or_else(destination_failure)?.to_owned();
                return Ok(Selected {
                    launcher,
                    binary,
                    executable,
                    version,
                });
            }
        }
        Err(crate::failure::os_failure(
            &std::io::ErrorKind::NotFound.into(),
        ))
    }

    /// The official installer's root, when the selected file lies inside it.
    fn official_root(&self, selected: &Selected) -> Option<PathBuf> {
        let variables: Vec<(OsString, OsString)> = platform::environment().into_iter().collect();
        let home = platform::home_directory()?;
        let codex_home = Provider::Codex.store(&variables, &home)?;
        let root = verify::official_root(self.provider, &home, &codex_home);
        platform::resolve(&root)
            .ok()
            .filter(|root| selected.binary.starts_with(root))
    }

    /// Ask the vendor's release host which version it offers.
    async fn available_version(&self, source: &str) -> Result<String, Failure> {
        let home = platform::home_directory().ok_or_else(check_failed)?;
        let scratch = TemporaryDirectory::new().map_err(|_| check_failed())?;
        let ctx = Context {
            cwd: scratch.path(),
            env: verify::environment(&home),
            stop: self.stop,
            deadline: self.deadline,
        };
        let keep_interruption = |error: Failure| match error.code {
            "cancelled" | "timeout" => error,
            _ => check_failed(),
        };
        #[cfg(any(target_os = "linux", windows))]
        ctx.require_bounded_curl(check_failed())
            .await
            .map_err(keep_interruption)?;
        let output = scratch.path().join("version");
        let response = ctx
            .request(source, &output)
            .await
            .map_err(keep_interruption)?;
        let mut body = Vec::new();
        File::open(&output)
            .and_then(|file| file.take(transport::MAX_BYTES + 1).read_to_end(&mut body))
            .map_err(|_| check_failed())?;
        if response != "200 " || body.len() as u64 > transport::MAX_BYTES {
            return Err(check_failed());
        }
        let text = std::str::from_utf8(&body).map_err(|_| check_failed())?;
        match self.provider {
            Provider::Claude => claude_version(text),
            Provider::Codex => codex_version(text),
        }
        .ok_or_else(check_failed)
    }

    async fn launch(&self, launcher: &Path, cwd: &Path) -> Result<(), Failure> {
        self.check_running()?;
        let env = update_environment(self.provider, platform::environment());
        let spec = Spec {
            argv: vec![launcher.as_os_str().into(), "update".into()],
            cwd: cwd.into(),
            env,
            label: hook_label!("update-command"),
        };
        verify::vendor_command(spec, self.stop, self.deadline).await
    }
}

/// The core's environment, with the settings that apply to an update only.
fn update_environment(provider: Provider, mut env: Environment) -> Vec<(OsString, OsString)> {
    let mut set = |name: &str, value: &str| env.insert(name.into(), value.into());
    set("DO_NOT_TRACK", "1");
    if provider == Provider::Codex {
        set("CODEX_NON_INTERACTIVE", "1");
        set(SKIP_SERVER_RESTART.0, SKIP_SERVER_RESTART.1);
    }
    env.into_iter().collect()
}

/// Serialize this library's installs and updates for one account. The vendor's
/// own updaters do not take this claim.
fn claim(home: &Path) -> Result<LockedFile, Failure> {
    #[cfg(unix)]
    let file = File::open(home);
    #[cfg(windows)]
    let file = {
        let _ = home;
        crate::claims::open_claim("installer.lock")
    };
    LockedFile::try_lock(file.map_err(|_| destination_failure())?).map_err(|error| match error {
        TryLockError::WouldBlock => failure("installer_busy"),
        TryLockError::Error(_) => destination_failure(),
    })
}

fn check_failed() -> Failure {
    Failure::new(
        "update_check_failed",
        "The available version could not be read from the official source.",
    )
}

/// The Claude channel file holds one version and nothing else.
fn claude_version(text: &str) -> Option<String> {
    compat::is_release(text).then(|| text.to_owned())
}

/// The Codex channel names one release tag, `rust-vX.Y.Z`.
fn codex_version(text: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Latest {
        tag_name: String,
    }
    // A derived struct would also accept an array.
    if !text.trim_start().starts_with('{') {
        return None;
    }
    let latest: Latest = serde_json::from_str(text).ok()?;
    let version = latest.tag_name.strip_prefix("rust-v")?;
    compat::is_release(version).then(|| version.to_owned())
}

#[cfg(test)]
mod tests;
