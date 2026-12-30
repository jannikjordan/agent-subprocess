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

tokio::task_local! {
    static BOUND: (Provider, Store);
}

/// The launch environment of one operation and the folder it is bound to.
pub(crate) struct Binding {
    pub(crate) environment: Vec<(OsString, OsString)>,
    store: Option<(Provider, Store)>,
}

impl Binding {
    /// Run an operation with this store for its checks and claims.
    pub(crate) async fn keep<T>(&self, operation: impl Future<Output = T>) -> T {
        match &self.store {
            Some(store) => BOUND.scope(store.clone(), operation).await,
            None => operation.await,
        }
    }

    /// Run a chat's preparation: its version and help probes get the folder too,
    /// which the restricted environment leaves out. A scope already set wins.
    pub(crate) async fn probing<T>(&self, probes: impl Future<Output = T>) -> T {
        let set = self.environment.iter().any(|(name, _)| {
            [Provider::Claude, Provider::Codex].iter().any(|provider| provider.is_store_variable(name))
        });
        if set && CHILD_ENVIRONMENT.try_with(|_| ()).is_err() {
            CHILD_ENVIRONMENT.scope(self.environment.clone(), self.keep(probes)).await
        } else {
            self.keep(probes).await
        }
    }
}

/// The environment of the restricted launches of one operation. A scope that is
/// already set wins. Without the variable nothing is added, because on macOS
/// Claude Code finds its login by it.
pub(crate) async fn environment(provider: Provider, stop: &Stop, deadline: Instant) -> Result<Binding> {
    let mut environment = restricted_environment();
    let mut store = None;
    if CHILD_ENVIRONMENT.try_with(|_| ()).is_err() {
        let host: Vec<_> = platform::environment().into_iter().collect();
        if let Some(folder) = provider.configured_folder(&host) {
            let (bound, path) = bind(provider, folder, stop, deadline).await?;
            environment.push((provider.store_variable().into(), path));
            store = Some((provider, bound));
        }
    }
    Ok(Binding { environment, store })
}

/// Resolve a chat's folder once, before its probes, so that they and the session
/// get one string. A folder that does not bind is left for the adapter to refuse.
pub(crate) async fn chat(
    provider: Provider,
    session: &mut [(OsString, OsString)],
    stop: &Stop,
    deadline: Instant,
) -> Binding {
    let mut environment = restricted_environment();
    let mut store = None;
    if let Some(mut folder) = provider.configured_folder(session) {
        if let Ok((bound, path)) = bind(provider, folder.clone(), stop, deadline).await {
            replace(provider, session, &path);
            folder = path;
            store = Some((provider, bound));
        }
        environment.push((provider.store_variable().into(), folder));
    }
    Binding { environment, store }
}

fn replace(provider: Provider, environment: &mut [(OsString, OsString)], folder: &OsStr) {
    for (name, value) in environment {
        if provider.is_store_variable(name) {
            folder.clone_into(value);
        }
    }
}

/// The store this operation was bound to when it began.
pub(crate) fn bound_store(provider: Provider) -> Option<Store> {
    BOUND
        .try_with(|(bound, store)| (*bound == provider).then(|| store.clone()))
        .ok()
        .flatten()
}

/// The store for claims and adapters: the bound one, else the one `environment`
/// names. A folder that does not exist yet keeps their own first-use rules.
pub(crate) fn store(provider: Provider, environment: &[(OsString, OsString)], cwd: &Path) -> Store {
    bound_store(provider)
        .filter(|store| !store.is_first_use())
        .unwrap_or_else(|| Store::new(provider, provider.store(environment, cwd)))
}

/// The folder as sign-in exports it: absolute from the core's working directory,
/// with links followed. A folder that sign-in refuses is refused.
async fn bind(provider: Provider, folder: OsString, stop: &Stop, deadline: Instant) -> Result<(Store, OsString)> {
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
    let folder = folder.as_os_str().to_owned();
    Ok((store, folder))
}

/// The store that the CLI of a restricted launch must report, when the app set one.
pub(crate) fn launched_store(provider: Provider) -> Option<Store> {
    bound_store(provider).or_else(|| {
        let folder = provider.configured_folder(&restricted_environment())?;
        Some(Store::new(provider, Some(folder.into())))
    })
}

/// Spell the folder of a user CLI launch as sign-in does. Screening refuses a
/// relative folder and a link in a configured run, so `screened` leaves both.
/// A chat keeps its links until it binds the store, and only counts a relative
/// folder from the core's working directory. Codex ignores a `CODEX_HOME` that
/// is not Unicode, so it is refused and never replaced by the default folder.
pub(crate) fn spell(
    provider: Provider,
    environment: &mut [(OsString, OsString)],
    screened: bool,
) -> std::result::Result<(), Failure> {
    let Some(folder) = provider.configured_folder(environment) else {
        return Ok(());
    };
    if provider == Provider::Codex {
        require_unicode(provider, &folder)?;
    }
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
    if let Some(spelled) = spelled {
        replace(provider, environment, spelled.as_os_str());
    }
    Ok(())
}
