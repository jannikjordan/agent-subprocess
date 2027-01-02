//! What is known about the installed CLI before any prompt: its version and
//! whether it fits the library.

use super::Request;
use crate::base::failure::{Error, Failure, os_failure};
use crate::install::compat::HelpCache;
use crate::install::host_install::bounded;
use crate::install::qualify::{self, Check};
use crate::providers::Provider;
use crate::run::operation::{
    base_launches, check_platform, probe_directory, probe_environment, select_installation,
};
use crate::system::platform::Identity;
use crate::system::platform::schema_file::profile_directory::ProfileDirectory;
use crate::system::policy::LocalOnly;
use crate::system::process::{CHILD_ENVIRONMENT, Stop, restricted_environment, settle_orphans};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::time::Instant;

pub(super) struct Host {
    pub(super) version: Option<String>,
    /// None for a launcher with arguments of its own, which the check cannot take.
    pub(super) check: Option<Check>,
    /// The launcher every prompt is sent with.
    pub(super) argv: Vec<String>,
    pub(super) binary: Arc<Binary>,
    /// The stop of the test, which holds every later start to the selected file.
    pub(super) stop: Stop,
}

/// The executable that was selected and checked, as it was then.
pub(super) struct Binary {
    path: PathBuf,
    stamp: Option<Stamp>,
}

type Stamp = (u64, Option<SystemTime>, Identity);

impl Binary {
    fn of(path: PathBuf) -> Self {
        let stamp = stamp(&path);
        Self { path, stamp }
    }

    /// Refuse a file that is no longer the one that was selected.
    pub(super) fn check(&self) -> Result<(), Failure> {
        if self.stamp.is_some() && stamp(&self.path) == self.stamp {
            return Ok(());
        }
        Err(Failure::new("cli_changed", "The CLI file changed during the test."))
    }
}

fn stamp(path: &Path) -> Option<Stamp> {
    let seen = std::fs::metadata(path).ok()?;
    Some((seen.len(), seen.modified().ok(), Identity::of_file(path).ok()?))
}

/// Find the CLI the runs will take and check it without a prompt.
pub(super) async fn look(
    provider: Provider,
    request: &Request,
    local_only: LocalOnly,
    stop: &Stop,
    deadline: Instant,
) -> Result<Host, Failure> {
    let folder = crate::account::folder::environment(provider, stop, deadline)
        .await
        .map_err(Error::into_failure)?;
    let profiles = (provider == Provider::Claude)
        .then(ProfileDirectory::new)
        .transpose()?;
    let environment = probe_environment(&folder, profiles.as_ref(), provider, local_only);
    let looking = asked(provider, request, local_only, stop, deadline);
    let found = CHILD_ENVIRONMENT.scope(environment, folder.keep(looking)).await;
    settle_orphans(deadline).await?;
    found
}

async fn asked(
    provider: Provider,
    request: &Request,
    local_only: LocalOnly,
    stop: &Stop,
    deadline: Instant,
) -> Result<Host, Failure> {
    let platform = check_platform()?;
    let probe = probe_directory(provider).map_err(|error| os_failure(&error))?;
    let cwd = probe.path();
    let (account, run) = base_launches(provider, cwd, local_only).map_err(Error::into_failure)?;
    let executable = request.executable.as_deref();
    let installation = select_installation(
        false,
        provider,
        platform,
        executable,
        (&[&account, &run], HelpCache::default()),
        local_only,
        cwd,
        stop,
        deadline,
    )
    .await
    .map_err(Error::into_failure)?;
    let argv = installation.argv.iter().map(|word| word.to_str().map(str::to_owned));
    let argv: Vec<String> = argv.collect::<Option<_>>().ok_or_else(Failure::cli_missing)?;
    let binary = Arc::new(Binary::of(PathBuf::from(&installation.argv[0])));
    let held = Arc::clone(&binary);
    let stop = stop.holding(Arc::new(move || held.check()));
    let version = installation.under(&stop).version_facts().await.map_err(Error::into_failure)?.version();
    let fitted = if executable.is_some_and(|words| words.len() > 1) {
        Ok(None)
    } else {
        fits(provider, &binary.path, cwd, local_only, (&stop, deadline)).await.map(Some)
    };
    // A file that changed meanwhile is certified nothing, whatever the
    // qualification said. The first run then reports the change.
    let (version, check) = if binary.check().is_err() {
        (None, None)
    } else {
        let check = fitted?.map(|check| if version.is_some() { check } else { check.without_a_version() });
        (version, check)
    };
    Ok(Host { version, check, argv, binary, stop })
}

/// The check of [`qualify::fits`], which for Codex in "local calls only" needs
/// the account folder claimed.
async fn fits(
    provider: Provider,
    binary: &Path,
    cwd: &Path,
    local_only: LocalOnly,
    (stop, deadline): (&Stop, Instant),
) -> Result<Check, Failure> {
    let held = if local_only.is_on() && provider == Provider::Codex {
        let environment = restricted_environment();
        let cwd = cwd.to_owned();
        let store = bounded("self-test-account", stop, deadline, move || {
            provider.store(&environment, &cwd).ok_or_else(|| crate::account::folder::unbound(provider))
        })
        .await?;
        match qualify::hold_sign_ins(provider, store, stop, deadline).await {
            Ok(held) => Some(held),
            Err(failure) => return Ok(Check::unproven(&failure)),
        }
    } else {
        None
    };
    let claimed = held.as_ref().map(|(store, _locks)| store);
    qualify::fits(provider, binary, local_only, claimed, stop, deadline).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::platform::TemporaryDirectory;

    #[test]
    fn another_file_of_the_same_size_and_time_is_not_the_selected_one() {
        let folder = TemporaryDirectory::new().unwrap();
        let (chosen, other) = (folder.path().join("chosen"), folder.path().join("other"));
        std::fs::write(&chosen, "first").unwrap();
        std::fs::write(&other, "other").unwrap();
        let written = std::fs::metadata(&chosen).unwrap().modified().unwrap();
        let file = std::fs::File::options().write(true).open(&other).unwrap();
        file.set_modified(written).unwrap();
        drop(file);
        let binary = Binary::of(chosen.clone());
        assert!(binary.check().is_ok());
        std::fs::rename(&other, &chosen).unwrap();
        assert!(binary.check().is_err());
    }
}
