//! Whether an installed version starts and fits the library. It is a check
//! before the first prompt: nothing is sent to a model.

use crate::base::failure::{Error, Failure, os_failure};
use crate::install::host_install::bounded;
use crate::system::claims::{self, LockedFile, Store};
use crate::install::compat::{HelpCache, Installation};
use crate::providers::claude_session::closed_check;
use crate::providers::codex_app_server;
use crate::system::process::command;
use crate::providers::Provider;
use crate::run::operation::{base_launches, probe_directory};
use crate::system::policy::LocalOnly;
use crate::system::process::Stop;
use serde::Serialize;
use std::io;
use std::path::{Path, PathBuf};
use crate::system::platform::TemporaryDirectory;
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Status {
    Ok,
    /// The version cannot be used with this library.
    Unfit,
    /// Nothing speaks against the version, but it could not be checked.
    Unproven,
}

const UNCLAIMED: &str = "The account folder of the proof was not claimed.";

/// The limit of `message` in the result schemas.
const MAX_MESSAGE: usize = 256;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Check {
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl Check {
    fn new(status: Status, code: &'static str, message: impl Into<String>) -> Self {
        let message: String = message.into().chars().take(MAX_MESSAGE).collect();
        Self { status, code: Some(code), message: Some(message) }
    }

    pub(crate) fn unfit(failure: &Failure) -> Self {
        Self::new(Status::Unfit, failure.code, failure.message.clone())
    }

    fn ok() -> Self {
        Self { status: Status::Ok, code: None, message: None }
    }

    pub(crate) fn unproven(failure: &Failure) -> Self {
        Self::new(Status::Unproven, failure.code, failure.message.clone())
    }

    /// A CLI that names no version the library knows is never `ok`.
    pub(crate) fn without_a_version(self) -> Self {
        if !matches!(self.status, Status::Ok) {
            return self;
        }
        let message = "The CLI named no version the library knows.";
        Self::new(Status::Unproven, "provider_error", message)
    }

    /// The launcher is gone or reaches no file.
    pub(crate) fn gone() -> Self {
        Self::new(Status::Unfit, "cli_missing", "The update left no executable behind.")
    }

    /// Neither version starts, so something else than the version is in the way.
    pub(crate) fn nothing_starts() -> Self {
        let message = "Neither the new version nor the one before it started.";
        Self::new(Status::Unproven, "provider_error", message)
    }

    /// Two probes under the conditions of the old version got no version.
    pub(crate) fn no_start() -> Self {
        let message = "The new version did not start or reported no version.";
        Self::new(Status::Unfit, "provider_error", message)
    }
}

/// Remove a private folder of a check and see that it is gone.
pub(crate) fn remove_folder(folder: TemporaryDirectory) -> Result<(), Failure> {
    let path = folder.path().to_owned();
    drop(folder);
    match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(Failure::new("core_error", "The probe folder could not be removed.")),
    }
}

/// Claim the account folder `store`, so that no sign-in by the library changes
/// the account while a proof without a prompt reads it.
pub(crate) async fn hold_sign_ins(
    provider: Provider,
    store: PathBuf,
    stop: &Stop,
    deadline: Instant,
) -> Result<(Store, Vec<LockedFile>), Failure> {
    let store = Store::new(provider, Some(store));
    // The claim of a Codex account is taken on the folder's identity.
    if provider == Provider::Codex {
        let bound = store.clone();
        bounded("update-sign-ins", stop, deadline, move || {
            bound.bind(false, true).map_err(|_| crate::account::folder::unbound(provider))
        })
        .await?;
    }
    let held = claims::auth_mutation(&store, stop, deadline).await.map_err(Error::into_failure)?;
    Ok((store, held))
}

/// Whether `binary` declares every option the library launches it with and, with
/// local calls only, shows without a prompt that it is closed. Only
/// a missing option or a contradicted proof is `unfit`. Help that cannot be read, a refused start, a full
/// disk, a stop, the deadline or the account say nothing about the version. Only
/// an unsafe cleanup is an error.
pub(crate) async fn fits(
    provider: Provider,
    binary: &Path,
    local_only: LocalOnly,
    claimed: Option<&Store>,
    stop: &Stop,
    deadline: Instant,
) -> Result<Check, Failure> {
    let made = bounded("qualify-folder", stop, deadline, move || {
        probe_directory(provider).map_err(|error| os_failure(&error))
    });
    let folder = match made.await {
        Ok(folder) => folder,
        Err(failure) => return Ok(Check::unproven(&failure)),
    };
    let cwd = folder.path();
    let probed = async {
        let (account, run) = base_launches(provider, cwd, local_only)?;
        let argv = vec![binary.as_os_str().into()];
        let cache = HelpCache::default();
        let mut installation = Installation::new(provider, argv, cwd, stop, deadline, cache)
            .local_only(local_only);
        if let Some(problem) = installation.missing(&[&account, &run]).await? {
            return Ok(Some((problem, installation.unread_help)));
        }
        if local_only.is_on() {
            match provider {
                Provider::Claude => {
                    let argv = command(&[binary.as_os_str().into()], run.argv());
                    closed_check::shows_closed(binary, &argv, cwd, local_only, stop, deadline).await?;
                }
                Provider::Codex => {
                    let store = claimed.ok_or_else(|| Failure::new("core_error", UNCLAIMED))?;
                    codex_app_server::closed_check::shows_closed(binary, cwd, local_only, store, stop, deadline)
                        .await?;
                }
            }
        }
        Ok::<_, Error>(None)
    };
    let outcome = probed.await.map_err(Error::into_failure);
    let removed = bounded("qualify-removal", stop, deadline, move || remove_folder(folder)).await;
    // A removal that failed takes an `ok` away and nothing that was found.
    let outcome = match outcome {
        Ok(None) => removed.map(|()| None),
        found => found,
    };
    Ok(match outcome {
        Ok(None) => Check::ok(),
        Ok(Some((problem, false))) => Check::new(Status::Unfit, "unsupported_setting", problem),
        Ok(Some((problem, true))) => Check::new(Status::Unproven, "provider_error", problem),
        Err(failure) if failure.code == "auth_cleanup_unsafe" => return Err(failure),
        Err(failure) if failure.contradicts_the_proof() => Check::unfit(&failure),
        Err(failure) => Check::unproven(&failure),
    })
}
