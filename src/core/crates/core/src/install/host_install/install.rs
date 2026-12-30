//! The steps every installer recipe runs: claim, fetch, execute and verify.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::unix as host;
use super::verify::{self, Artifact, Context, Destination, destination_failure, failure};
#[cfg(windows)]
use super::windows as host;
use super::transport;
use crate::base::failure::Failure;
use crate::system::process::{self, Stop};
use crate::providers::Provider;
use crate::system::policy::LocalOnly;
use host::{Account, Script};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use tokio::time::{Duration, Instant};

/// How long a run waits for the removal of its private folder.
const REMOVAL_WAIT: Duration = Duration::from_secs(5);

pub(super) async fn run(
    provider: Provider,
    result: &mut Value,
    (stop, deadline, local_only): (&Stop, Instant, LocalOnly),
) -> Result<(), Failure> {
    let account = host::prerequisites(provider, (stop, deadline, local_only)).await?;
    // Lock the account directory itself so aliases and separate core processes
    // share one claim, without creating a mutable lock file. Windows has a
    // claim file per account.
    let home = account.home.clone();
    let _claim = verify::bounded("installer-claim", stop, deadline, move || {
        super::claim(&home)
    })
    .await?;
    let owner = account.clone();
    let destination = verify::bounded("installer-bind", stop, deadline, move || {
        Ok(host::destination(provider, &owner))
    })
    .await?;
    host::preflight(&destination, provider, &account, stop, deadline).await?;
    let owner = account.clone();
    let scratch = verify::bounded("installer-folder", stop, deadline, move || {
        host::scratch(&owner)
    })
    .await?;
    let folder = scratch.path();
    let outcome = install(provider, &account, &destination, folder, result, (stop, deadline, local_only)).await;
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
async fn install(
    provider: Provider,
    account: &Account,
    destination: &Destination,
    folder: &Path,
    result: &mut Value,
    (stop, deadline, local_only): (&Stop, Instant, LocalOnly),
) -> Result<(), Failure> {
    let recipe = super::recipe(provider);
    let script_path = folder.join(recipe.script.unwrap_or_default());
    let ctx = Context {
        cwd: folder,
        env: host::installer_environment(provider, account),
        stop,
        deadline,
        local_only,
    };
    let before = destination.fingerprint("destination-inspect", &ctx).await?;

    // The script stays held until the command has run.
    let script = match recipe.script {
        Some(_) => {
            let path = script_path.clone();
            let script = verify::bounded("installer-file", stop, deadline, move || Script::new(path))
                .await
                .map(Arc::new)?;
            transport::download(&recipe, async |url| ctx.fetch(&script, url).await).await?;
            ctx.on_script(&script, Script::seal).await?;
            #[cfg(debug_assertions)]
            process::before_stop(
                crate::base::hooks::pause_at("installer-downloaded"),
                stop,
                deadline,
            )
            .await?;
            Some(script)
        }
        None => None,
    };
    // Hashing and the download take time, in which a folder can change.
    host::preflight(destination, provider, account, stop, deadline).await?;
    if let Some(script) = &script {
        ctx.on_script(script, Script::check).await?;
    }
    ctx.execute(&recipe, &script_path).await?;
    let (roots, owner) = (destination.clone(), account.clone());
    verify::bounded("installer-result", stop, deadline, move || {
        roots.check_roots(provider, &owner)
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

impl Context<'_> {
    async fn fetch(&self, script: &Arc<Script>, url: &str) -> Result<(String, u64), Failure> {
        self.on_script(script, |script| {
            script.check()?;
            script.truncate()
        })
        .await?;
        let response = self.request(url, &script.path).await?;
        let length = self.on_script(script, Script::check).await?;
        Ok((response, length))
    }

    /// A file step on the downloaded script.
    async fn on_script<T: Send + 'static>(
        &self,
        script: &Arc<Script>,
        work: impl FnOnce(&Script) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        let script = script.clone();
        verify::bounded("installer-file", self.stop, self.deadline, move || work(&script)).await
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
    let info = crate::run::operation::provider_info_for(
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
    // A candidate has its own shorter limit, so a timeout counts only once the
    // operation's time is up.
    process::check_deadline(deadline)?;
    match info.error {
        Some(error) if error.code == "auth_cleanup_unsafe" => Err(error),
        _ => Ok(None),
    }
}
