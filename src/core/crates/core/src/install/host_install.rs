//! Explicit installation from the qualified official bootstrap recipes.
use crate::system::policy::LocalOnly;
use crate::system::claims::LockedFile;
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::rules::run_rules::table;
use crate::{run::operation, system::process, wire::protocol};
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(unix)]
use std::fs::File;
use std::fs::TryLockError;
use std::path::Path;
use tokio::time::Instant;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(rename = "type")]
    _kind: String,
    #[serde(rename = "operation_id")]
    _id: String,
    #[serde(rename = "provider")]
    _provider: String,
    deadline_seconds: f64,
    #[serde(default)]
    custom_executable: bool,
    /// Read by the stdin reader.
    #[serde(default, rename = "local_only")]
    _local_only: bool,
    #[serde(default, rename = "require_local_only")]
    _require_local_only: bool,
    /// Sent by an SDK that reads the Windows source URLs.
    #[serde(default)]
    windows_install: bool,
}

struct Recipe {
    source: &'static str,
    setup: &'static str,
    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    hosts: [&'static str; 2],
    /// The name the downloaded script gets. None: the command fetches it.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    script: Option<&'static str>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    shell: &'static str,
}

fn recipe(provider: Provider) -> Recipe {
    match provider {
        Provider::Claude => Recipe {
            source: if cfg!(windows) {
                table::INSTALL_CLAUDE_WINDOWS
            } else {
                table::INSTALL_CLAUDE_UNIX
            },
            setup: table::INSTALL_CLAUDE_SETUP,
            #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
            hosts: ["claude.ai", "downloads.claude.ai"],
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            script: Some("install.sh"),
            #[cfg(windows)]
            script: Some("install.cmd"),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            shell: "bash",
        },
        Provider::Codex => Recipe {
            source: if cfg!(windows) {
                table::INSTALL_CODEX_WINDOWS
            } else {
                table::INSTALL_CODEX_UNIX
            },
            setup: table::INSTALL_CODEX_SETUP,
            #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
            hosts: ["chatgpt.com", "releases.openai.com"],
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            script: Some("install.sh"),
            #[cfg(windows)]
            script: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            shell: "sh",
        },
    }
}

fn unavailable(provider: Provider, custom: bool, windows_install: bool) -> Option<&'static str> {
    if custom {
        return Some("custom_executable");
    }
    #[cfg(target_os = "linux")]
    if cfg!(target_arch = "x86_64") {
        return unix::unavailable(&recipe(provider));
    }
    #[cfg(target_os = "macos")]
    if cfg!(target_arch = "aarch64")
        && (crate::rules::evidence::macos_installer(provider) || unix::macos_test_route())
    {
        return unix::unavailable(&recipe(provider));
    }
    #[cfg(windows)]
    if windows_install && cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        return windows::unavailable(&recipe(provider));
    }
    let _ = (provider, windows_install);
    Some("unqualified_platform")
}

fn remedy(reason: &str) -> &'static str {
    if reason == "custom_executable" {
        "update_override"
    } else {
        "manual_install"
    }
}

pub(crate) async fn inventory(
    overrides: [bool; 2],
    windows_install: bool,
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    entries: &[operation::ProviderInfo],
    (stop, deadline, local_only): (&process::Stop, Instant, LocalOnly),
) -> [Value; 2] {
    #[allow(unused_mut)]
    let mut reasons = [
        unavailable(Provider::Codex, overrides[0], windows_install),
        unavailable(Provider::Claude, overrides[1], windows_install),
    ];
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let common = if reasons.iter().all(Option::is_some) {
        None
    } else if stop.is_set() || Instant::now() >= deadline {
        Some("prerequisite_check_failed")
    } else {
        // Both Unix recipes need the same tools, so one check answers for both.
        match unix::prerequisites(Provider::Codex, (stop, deadline, local_only)).await {
            Ok(_account) => {
                #[cfg(target_os = "macos")]
                for (reason, info) in reasons.iter_mut().zip(entries) {
                    if reason.is_none()
                        && let Some(selected) = &info.executable
                    {
                        *reason = unix::check_selected_package(
                            info.provider,
                            &_account.home,
                            selected,
                            stop,
                            deadline,
                        )
                        .await
                        .err()
                        .map(|error| prerequisite_reason(&error));
                    }
                }
                None
            }
            Err(error) => Some(prerequisite_reason(&error)),
        }
    };
    // Only the Claude recipe on Windows needs a downloader, so each provider
    // has its own prerequisites.
    #[cfg(windows)]
    let common = {
        for (reason, provider) in reasons.iter_mut().zip([Provider::Codex, Provider::Claude]) {
            if reason.is_none() {
                *reason = windows::prerequisites(provider, (stop, deadline, local_only))
                    .await
                    .err()
                    .map(|error| prerequisite_reason(&error));
            }
        }
        None
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let common = {
        let _ = (stop, deadline, local_only);
        None
    };
    [
        facts(Provider::Codex, reasons[0].or(common)),
        facts(Provider::Claude, reasons[1].or(common)),
    ]
}

/// Installing is refused with "local calls only", so no prerequisite is checked.
pub(crate) fn refused_inventory() -> [Value; 2] {
    [Provider::Codex, Provider::Claude].map(|provider| facts(provider, Some("local_only")))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn prerequisite_reason(error: &Failure) -> &'static str {
    error.reason().unwrap_or("prerequisite_check_failed")
}

/// Refuse an install or update and name why.
fn refusal(reason: &'static str) -> Failure {
    Failure::new("installer_unavailable", "Use the official setup instructions.")
        .with_reason(reason)
}

fn facts(provider: Provider, reason: Option<&str>) -> Value {
    let recipe = recipe(provider);
    json!({
        "reason": reason,
        "source": if reason.is_none() { Some(recipe.source) } else { None },
        "setup_url": recipe.setup,
        "remedy": reason.map(remedy),
    })
}

pub(crate) async fn run(
    id: protocol::RunIdentity,
    request: Option<Request>,
    stop: &process::Stop,
    start: Instant,
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), allow(unused_variables))]
    local_only: LocalOnly,
) -> Value {
    let mut result = json!({"operation_id": id.run_id, "provider": id.provider.name()});
    let outcome = async {
        let request = request
            .filter(|request| {
                request.deadline_seconds.is_finite() && request.deadline_seconds > 0.0
            })
            .ok_or_else(Failure::invalid_frame)?;
        let deadline = operation::deadline_after(request.deadline_seconds, start);
        process::check_deadline(deadline)?;
        if let Some(reason) = unavailable(
            id.provider,
            request.custom_executable,
            request.windows_install,
        ) {
            return Err(refusal(reason));
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            install::run(id.provider, &mut result, (stop, deadline, local_only)).await
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        Err(Failure::new(
            "core_error",
            "No installer recipe was available.",
        ))
    }
    .await;
    match settled(outcome, stop) {
        Ok(()) => result["outcome"] = json!("installed"),
        Err(error) => {
            report_error(&mut result, id.provider, &error);
            trim_failed(&mut result, error.code);
        }
    }
    result
}

/// Drop what the stages before a failure put on the result and its code does not carry.
fn trim_failed(result: &mut Value, code: &str) {
    if !matches!(
        code,
        "installer_unavailable" | "installer_selection_mismatch"
    ) {
        result.as_object_mut().unwrap().remove("destination");
        result.as_object_mut().unwrap().remove("selected");
        result.as_object_mut().unwrap().remove("remedy");
    }
}

/// The outcome of an operation that can launch a vendor command. A possibly
/// running descendant wins over every other error, then the caller's stop.
fn settled(outcome: Result<(), Failure>, stop: &process::Stop) -> Result<(), Failure> {
    match outcome {
        Err(error) if error.code == "auth_cleanup_unsafe" => Err(Failure::new(
            "installer_execution_failed",
            "An installer descendant may still be running. The install destination could not be verified.",
        )),
        _ if stop.is_set() => Err(crate::account::host_auth::interruption(stop)),
        _ => outcome,
    }
}

/// Put an error on a result, with the manual route when the host has none.
fn report_error(result: &mut Value, provider: Provider, error: &Failure) {
    result["outcome"] = json!("error");
    result["error"] = error.to_json();
    if error.code == "installer_unavailable" {
        let reason = error.reason().unwrap_or("prerequisite_check_failed");
        offer_manual_route(result, provider, reason);
    }
}

fn offer_manual_route(result: &mut Value, provider: Provider, reason: &str) {
    result["setup_url"] = json!(recipe(provider).setup);
    result["remedy"] = json!(remedy(reason));
}

/// Serialize this library's installs and updates for one account. The vendor's
/// own updaters do not take this claim.
fn claim(home: &Path) -> Result<LockedFile, Failure> {
    #[cfg(unix)]
    let file = File::open(home);
    #[cfg(windows)]
    let file = {
        let _ = home;
        crate::system::claims::open_claim("installer.lock")
    };
    LockedFile::try_lock(file.map_err(|_| verify::destination_failure())?).map_err(|error| {
        match error {
            TryLockError::WouldBlock => verify::failure("installer_busy"),
            TryLockError::Error(_) => verify::destination_failure(),
        }
    })
}

mod transport {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    const MAX_HOPS: usize = 5;
    pub(super) const MAX_BYTES: u64 = 256 * 1024;

    pub(super) fn failed() -> Failure {
        Failure::new(
            "installer_download_failed",
            "The official installer download could not be verified.",
        )
    }

    pub(super) fn response(line: &str) -> Result<&str, Failure> {
        let mut fields = line.splitn(4, '|');
        let (Some(http), Some(length), Some(encoding), Some(response)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(failed());
        };
        // A close-delimited HTTP/1 response cannot distinguish early disconnect
        // from a completed script. Require protocol framing for successful bodies.
        if response.starts_with("200 ")
            && !matches!(http, "2" | "3")
            && length.parse::<u64>().is_err()
            && !encoding.eq_ignore_ascii_case("chunked")
        {
            return Err(failed());
        }
        // The contained runner preserves the newline in curl's write-out record,
        // which Windows curl writes in text mode.
        response
            .strip_suffix(" END\r\n")
            .or_else(|| response.strip_suffix(" END\n"))
            .ok_or_else(failed)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    fn allowed(url: &str, recipe: &Recipe) -> bool {
        url.len() <= 2048
            && url
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'\\' | b'#'))
            && url
                .strip_prefix("https://")
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(host, _)| recipe.hosts.contains(&host))
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    pub(super) async fn download(
        recipe: &Recipe,
        mut fetch: impl AsyncFnMut(&str) -> Result<(String, u64), Failure>,
    ) -> Result<(), Failure> {
        let mut url = recipe.source.to_owned();
        for _ in 0..=MAX_HOPS {
            if !allowed(&url, recipe) {
                return Err(failed());
            }
            let (response, length) = fetch(&url).await?;
            match response.split_once(' ') {
                Some(("200", "")) if (1..=MAX_BYTES).contains(&length) => return Ok(()),
                Some(("301" | "302" | "303" | "307" | "308", redirect)) => url = redirect.into(),
                _ => return Err(failed()),
            }
        }
        Err(failed())
    }
}

mod channel;
pub(crate) use channel::{UPDATES_OFF, is_on as blocks_updates_value};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod install;
#[cfg(test)]
mod tests;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(windows)]
mod windows;
pub(crate) mod update;
mod verify;
pub(in crate::install) use verify::bounded;
