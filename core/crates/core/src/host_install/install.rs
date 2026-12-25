//! The steps every installer recipe runs: claim, fetch, execute and verify.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::unix as host;
use super::verify::{
    self, Artifact, Context, Destination, destination_failure, failure, stage_failure,
};
#[cfg(windows)]
use super::windows as host;
use super::transport;
use crate::failure::Failure;
use crate::process::{self, Stop};
use crate::providers::Provider;
use host::{Account, Script};
use serde_json::{Value, json};
use std::path::Path;
use tokio::time::{Duration, Instant};

/// How long a run waits for the removal of its private folder.
const REMOVAL_WAIT: Duration = Duration::from_secs(5);

pub(super) async fn run(
    provider: Provider,
    result: &mut Value,
    stop: &Stop,
    deadline: Instant,
) -> Result<(), Failure> {
    let account = host::prerequisites(provider, stop, deadline).await?;
    // Lock the account directory itself so aliases and separate core processes
    // share one claim, without creating a mutable lock file. Windows has a
    // claim file per account.
    let _claim = super::claim(&account.home)?;
    let destination = host::destination(provider, &account);
    host::preflight(&destination, provider, &account, stop, deadline).await?;
    let scratch = host::scratch(&account)?;
    let run = Run {
        provider,
        account: &account,
        destination: &destination,
        stop,
        deadline,
    };
    let outcome = run.install(scratch.path(), result).await;
    // A cancelled or expired run still removes its folder before it answers, so
    // only a stall of the filesystem abandons the removal.
    let (_handle, running) = process::stop_channel();
    let waited = Instant::now() + REMOVAL_WAIT;
    let _ = verify::bounded("installer-removal", &running, waited, move || {
        drop(scratch);
        Ok(())
    })
    .await;
    outcome
}

/// One installer run, after its claim and first destination check.
struct Run<'a> {
    provider: Provider,
    account: &'a Account,
    destination: &'a Destination,
    stop: &'a Stop,
    deadline: Instant,
}

impl Run<'_> {
    async fn preflight(&self) -> Result<(), Failure> {
        let (destination, account) = (self.destination, self.account);
        host::preflight(destination, self.provider, account, self.stop, self.deadline).await
    }

    async fn install(&self, folder: &Path, result: &mut Value) -> Result<(), Failure> {
        let Run {
            provider,
            account,
            destination,
            stop,
            deadline,
        } = *self;
        let recipe = super::recipe(provider);
        let script_path = folder.join(recipe.script.unwrap_or_default());
        let ctx = Context {
            cwd: folder,
            env: host::installer_environment(provider, account),
            stop,
            deadline,
        };
        let before = destination.fingerprint("destination-inspect", &ctx).await?;

        // The script stays held until the command has run.
        let script = match recipe.script {
            Some(_) => {
                let script = Script::new(script_path.clone())?;
                transport::download(&recipe, async |url| ctx.fetch(&script, url).await).await?;
                let script = script.seal()?;
                #[cfg(debug_assertions)]
                process::before_stop(
                    crate::hooks::pause_at("installer-downloaded"),
                    stop,
                    deadline,
                )
                .await?;
                Some(script)
            }
            None => None,
        };
        // Hashing and the download take time, in which a folder can change.
        self.preflight().await?;
        if let Some(script) = &script {
            script.check()?;
        }
        ctx.execute(&recipe, &script_path).await?;
        let (roots, owner) = (destination.clone(), account.clone());
        verify::bounded("installer-result", stop, deadline, move || {
            roots.check_roots(&owner)
        })
        .await?;

        let after = changed(
            before.as_ref(),
            destination.fingerprint("destination-inspect", &ctx).await?,
        )?;
        let argv = [after
            .binary
            .to_str()
            .ok_or_else(destination_failure)?
            .to_owned()];
        let exact = operation_probe(provider, Some(&argv), stop, deadline)
            .await?
            .ok_or_else(destination_failure)?;
        let selected = operation_probe(provider, None, stop, deadline).await?;
        if destination.fingerprint("destination-inspect", &ctx).await?.as_ref() != Some(&after) {
            return Err(destination_failure());
        }
        let mismatch = selected.as_ref() != Some(&exact);
        result["destination"] = json!({"executable": exact.0, "version": exact.1});
        if let Some((path, version)) = selected {
            result["selected"] = json!({"executable": path, "version": version});
        }
        if mismatch {
            result["remedy"] = json!("use_verified_executable");
            return Err(failure("installer_selection_mismatch"));
        }
        Ok(())
    }
}

impl Context<'_> {
    async fn fetch(&self, script: &Script, url: &str) -> Result<(String, u64), Failure> {
        script.check()?;
        script.truncate()?;
        let response = self.request(url, &script.path).await?;
        let length = script.check()?;
        Ok((response, length))
    }
}

/// The artifact an installer run must leave behind: present, and not the one it
/// started with.
pub(super) fn changed(
    before: Option<&Artifact>,
    after: Option<Artifact>,
) -> Result<Artifact, Failure> {
    if before.is_some() && after.is_none() {
        return Err(destination_failure());
    }
    after
        .filter(|after| before.is_none_or(|before| before.digest != after.digest))
        .ok_or_else(|| failure("installer_no_change"))
}

/// The CLI an operation would use, None when none qualifies. Only an
/// interruption or an unsafe cleanup is an error.
async fn operation_probe(
    provider: Provider,
    executable: Option<&[String]>,
    stop: &Stop,
    deadline: Instant,
) -> Result<Option<(String, String)>, Failure> {
    let info = crate::operation::provider_info_for(
        provider,
        executable,
        false,
        Some("auth_sign_in_probe"),
        stop,
        deadline,
    )
    .await;
    process::settle_orphans(deadline).await?;
    if info.compatible {
        return Ok(info.executable.zip(info.version));
    }
    match info
        .error
        .map(|error| stage_failure(error, destination_failure()))
    {
        Some(error) if error.code != destination_failure().code => Err(error),
        _ => Ok(None),
    }
}
