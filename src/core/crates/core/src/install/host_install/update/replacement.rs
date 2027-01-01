//! What an update left behind, and whether it starts and fits the library.

use super::super::super::qualify::{self, Check};
use super::super::verify::{Artifact, Context, Destination, destination_failure, failure, stage_failure};
use super::{Account, Operation, artifact};
use crate::base::failure::Failure;
use crate::system::claims::Store;
use crate::system::process;
use serde_json::{Value, json};
use std::path::Path;
use tokio::time::Instant;

impl Operation<'_> {
    /// Verify what the update left behind, and say whether it starts and fits.
    /// Both are read from one binary, which the selection is compared with.
    pub(super) async fn verify(
        &self,
        destination: &Destination,
        ctx: &Context<'_>,
        account: &Account,
        (bound, before): (&Artifact, &str),
        result: &mut Value,
    ) -> Result<(), Failure> {
        let Some(after) = self.replacement(destination, ctx).await? else {
            self.still(destination, ctx, None).await?;
            return settle(result, "updated", Check::gone());
        };
        let outcome = if after == *bound { "unchanged" } else { "updated" };
        let version = match self.installed_version(&after.binary).await {
            Ok(Some(version)) => version,
            Ok(None) => {
                if !self.version_check {
                    return Err(destination_failure());
                }
                let check = match self.starts_beside(bound, &after).await? {
                    true => Check::no_start(),
                    false => Check::nothing_starts(),
                };
                self.still(destination, ctx, Some(&after)).await?;
                return settle(result, outcome, check);
            }
            // The probe ran out of its own time, which says nothing about the version.
            Err(error) if self.version_check && error.code == "timeout" => {
                self.check_running()?;
                self.still(destination, ctx, Some(&after)).await?;
                return settle(result, outcome, Check::unproven(&error));
            }
            // The version lacks what keeps its probes closed.
            Err(error) if self.version_check && error.contradicts_the_proof() => {
                self.still(destination, ctx, Some(&after)).await?;
                return settle(result, outcome, Check::unfit(&error));
            }
            Err(error) => return Err(error),
        };
        let check = match self.version_check {
            true => Some(self.fits(&after.binary, account.claimed.as_ref()).await?),
            false => None,
        };
        let selection = match self.select("update-reselect").await {
            Ok(selection) => Some(selection),
            Err(error) if error.code == "cli_missing" => None,
            Err(error) => return Err(stage_failure(error, destination_failure())),
        };
        self.still(destination, ctx, Some(&after)).await?;
        result["after"] = artifact(&after.binary, &version)?;
        if let Some(check) = check {
            result["check"] = json!(check);
        }
        let matches = selection.as_ref().is_some_and(|selection| {
            selection.binary == after.binary && selection.version == version
        });
        if !matches {
            if let Some(selection) = selection {
                result["selected"] = artifact(&selection.binary, &selection.version)?;
            }
            result["remedy"] = json!("use_verified_executable");
            return Err(failure("installer_selection_mismatch"));
        }
        result["outcome"] = json!(if version == before {
            "unchanged"
        } else {
            "updated"
        });
        Ok(())
    }

    /// Another updater may be at work, so a result is only given for what is
    /// still there: the binary `seen`, or no file at all.
    async fn still(
        &self,
        destination: &Destination,
        ctx: &Context<'_>,
        seen: Option<&Artifact>,
    ) -> Result<(), Failure> {
        let launcher = destination.clone();
        let same = match seen {
            Some(seen) => {
                let hashed = destination.fingerprint("update-recheck", ctx).await?;
                #[cfg(debug_assertions)]
                crate::base::hooks::pause_at("update-rechecked").await;
                // Hashing takes long enough for the launcher to move on.
                let binary = seen.binary.clone();
                hashed.as_ref() == Some(seen)
                    && self.bounded("update-reaches", move || Ok(launcher.reaches(&binary))).await?
            }
            None => self.bounded("update-recheck", move || Ok(launcher.is_gone())).await?,
        };
        same.then_some(()).ok_or_else(destination_failure)
    }

    /// The binary the launcher reaches now. None only for a check, when the
    /// launcher is gone or reaches no file.
    async fn replacement(
        &self,
        destination: &Destination,
        ctx: &Context<'_>,
    ) -> Result<Option<Artifact>, Failure> {
        match destination.fingerprint("update-verify", ctx).await {
            Ok(Some(found)) => Ok(Some(found)),
            found if self.version_check => {
                let launcher = destination.clone();
                let gone = self.bounded("update-gone", move || Ok(launcher.is_gone())).await?;
                match gone {
                    true => Ok(None),
                    false => found?.ok_or_else(destination_failure).map(Some),
                }
            }
            found => found?.ok_or_else(destination_failure).map(Some),
        }
    }

    /// The version of the replaced binary. A check asks twice before it calls
    /// a silent binary broken.
    async fn installed_version(&self, binary: &Path) -> Result<Option<String>, Failure> {
        let interrupted = |error| stage_failure(error, destination_failure());
        if !self.version_check {
            return self.version(binary).await.map_err(interrupted);
        }
        let version = self.start_version(binary).await.map_err(interrupted)?;
        match version {
            Some(version) => Ok(Some(version)),
            None => self.start_version(binary).await.map_err(interrupted),
        }
    }

    /// Whether the version before still starts, asked again where the update
    /// left its file in place. Without that file its earlier start counts.
    async fn starts_beside(&self, bound: &Artifact, after: &Artifact) -> Result<bool, Failure> {
        if bound.binary == after.binary || !bound.binary.is_file() {
            return Ok(true);
        }
        match self.start_version(&bound.binary).await {
            Err(error) if error.code == "auth_cleanup_unsafe" => Err(error),
            version => Ok(version.is_ok_and(|version| version.is_some())),
        }
    }

    /// The options check gets half of the time that is left, so that the
    /// selection can still be read when it does not finish.
    async fn fits(&self, binary: &Path, claimed: Option<&Store>) -> Result<Check, Failure> {
        let now = Instant::now();
        let deadline = now + self.deadline.saturating_duration_since(now) / 2;
        let check =
            qualify::fits(self.provider, binary, self.local_only, claimed, self.stop, deadline).await?;
        process::settle_orphans(self.deadline).await?;
        Ok(check)
    }
}

/// The result of an update that left no version to name.
fn settle(result: &mut Value, outcome: &str, check: Check) -> Result<(), Failure> {
    result["outcome"] = json!(outcome);
    result["check"] = json!(check);
    Ok(())
}
