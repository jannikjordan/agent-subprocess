//! The account folder an app sets with `CLAUDE_CONFIG_DIR` or `CODEX_HOME`:
//! one string and one store for every launch of an operation, the ones that
//! sign-in uses.

use crate::base::failure::{Failure, Result};
use crate::providers::Provider;
use crate::system::claims::Store;
use crate::system::platform;
use crate::system::process::{self, CHILD_ENVIRONMENT, Stop, restricted_environment};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::Path;
use tokio::time::Instant;

pub(crate) fn require_unicode(provider: Provider, folder: &OsStr) -> std::result::Result<(), Failure> {
    let variable = provider.store_variable();
    folder
        .to_str()
        .map(drop)
        .ok_or_else(|| Failure::unsupported(format!("{variable} must be valid Unicode.")))
}

pub(crate) fn unbound(provider: Provider) -> Failure {
    Failure::unsupported(match provider {
        Provider::Codex => "The Codex credential store could not be bound.",
        Provider::Claude => "Claude Code's credential store could not be bound.",
    })
}

/// The environment of the restricted launches of one operation. A scope that is
/// already set wins. Without the variable nothing is added, because on macOS
/// Claude Code finds its login by it.
pub(crate) async fn environment(
    provider: Provider,
    stop: &Stop,
    deadline: Instant,
) -> Result<Vec<(OsString, OsString)>> {
    let mut environment = restricted_environment();
    if CHILD_ENVIRONMENT.try_with(|_| ()).is_ok() {
        return Ok(environment);
    }
    let host: Vec<_> = platform::environment().into_iter().collect();
    if let Some(folder) = provider.configured_folder(&host) {
        environment.push((provider.store_variable().into(), bind(provider, folder, stop, deadline).await?));
    }
    Ok(environment)
}

/// The folder as sign-in exports it: absolute from the core's working directory,
/// with links followed. A folder that sign-in refuses is refused.
async fn bind(provider: Provider, folder: OsString, stop: &Stop, deadline: Instant) -> Result<OsString> {
    require_unicode(provider, &folder)?;
    let variable = [(provider.store_variable().into(), folder)];
    let path = provider
        .store(&variable, &std::env::current_dir()?)
        .ok_or_else(|| unbound(provider))?;
    let store = Store::new(provider, Some(path));
    let binding = store.clone();
    let bind = process::bounded_fs("account-folder", deadline, "The account folder lookup did not finish.", move || {
        match provider {
            // Claude creates its folder on first use, Codex needs one.
            Provider::Claude => binding.bind_claude_auth(true, true),
            Provider::Codex => binding.bind(false, false),
        }
        .map_err(|_| unbound(provider))
    });
    process::before_stop(bind, stop, deadline).await??;
    let folder = store.bound_path().ok_or_else(|| unbound(provider))?;
    require_unicode(provider, folder.as_os_str())?;
    Ok(folder.as_os_str().to_owned())
}

/// The store that the CLI of a restricted launch must report, when the app set one.
pub(crate) fn launched_store(provider: Provider) -> Option<Store> {
    let folder = provider.configured_folder(&restricted_environment())?;
    Some(Store::new(provider, Some(folder.into())))
}

/// Run the version and help probes of a user CLI launch with its folder. They
/// otherwise get the restricted environment, and a scope already set wins.
pub(crate) async fn probing<T>(
    provider: Provider,
    launch: &[(OsString, OsString)],
    probes: impl Future<Output = T>,
) -> T {
    match provider.configured_folder(launch) {
        Some(folder) if CHILD_ENVIRONMENT.try_with(|_| ()).is_err() => {
            let mut environment = restricted_environment();
            environment.push((provider.store_variable().into(), folder));
            CHILD_ENVIRONMENT.scope(environment, probes).await
        }
        _ => probes.await,
    }
}

/// Spell the folder of a user CLI launch as sign-in does. Screening refuses a
/// relative folder and a link in a configured run, so `screened` leaves both.
/// A chat keeps its links, which the adapter follows as it binds the store, and
/// only counts a relative folder from the core's working directory.
pub(crate) fn spell(provider: Provider, environment: &mut [(OsString, OsString)], screened: bool) {
    let Some(folder) = provider.configured_folder(environment) else {
        return;
    };
    let path = Path::new(&folder);
    let link = |part: &Path| {
        std::fs::symlink_metadata(part).is_ok_and(|meta| crate::screening::user_cli::filesystem::alias(&meta))
    };
    let spelled = if !screened && path.is_relative() {
        std::path::absolute(path).ok()
    } else if screened && path.is_absolute() && !path.ancestors().any(link) {
        Some(platform::resolve_lenient(path))
    } else {
        None
    };
    let Some(spelled) = spelled else {
        return;
    };
    for (name, value) in environment {
        if provider.is_store_variable(name) {
            spelled.as_os_str().clone_into(value);
        }
    }
}
