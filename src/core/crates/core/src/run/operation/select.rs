//! Which CLI an operation runs.

use crate::base::failure::{Error, Failure, Result};
use crate::install::compat::{HelpCache, Installation};
use crate::install::discovery;
use crate::providers::{Launch, Provider};
use crate::system::platform::{self, Platform};
use crate::system::process::{Stop, command};
use std::path::Path;
use tokio::time::Instant;

#[cfg(test)]
use super::TEST_DISCOVERY_CANDIDATES;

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

/// Select a CLI for these launches using the supplied operation probe cache.
pub(crate) async fn select_installation<'a>(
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
        if crate::session::one_turn::active() {
            configured_version(provider, &installation).await?;
        }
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
        if installation.compatible() && crate::session::one_turn::active() {
            match configured_version(provider, &installation).await {
                Ok(()) => {}
                Err(Error::Fail(failure)) if failure.code == "unsupported_setting" => {
                    installation.problem = Some(failure.message)
                }
                Err(error) => return Err(error),
            }
        }
        if installation.compatible() {
            return Ok(installation);
        }
        first_incompatible.get_or_insert(installation);
    }
    without_compatible(first_incompatible, denial.or(launch_error))
}

/// What discovery reports when no candidate is compatible.
pub(super) fn without_compatible<T>(incompatible: Option<T>, error: Option<std::io::Error>) -> Result<T> {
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

/// A configured route has its own floor, independent of chat support.
pub(super) async fn configured_version(provider: Provider, installation: &Installation<'_>) -> Result<()> {
    installation
        .require_version(
            crate::install::compat::configured_minimum(provider),
            crate::install::compat::CONFIGURED_FEATURE,
        )
        .await
}

/// The private directory the probes of `provider` run in. Codex settings
/// name it in text, so only Codex needs a Unicode path.
pub(crate) fn probe_directory(provider: Provider) -> std::io::Result<platform::TemporaryDirectory> {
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
