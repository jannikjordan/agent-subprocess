//! The steps every installer recipe runs: claim, fetch, execute and verify.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::unix as host;
use super::verify::{Artifact, Context, destination_failure, failure};
#[cfg(windows)]
use super::windows as host;
use super::transport;
use crate::failure::Failure;
use crate::process::{self, Stop};
use crate::providers::Provider;
use host::{Account, Script};
use serde_json::{Value, json};
use tokio::time::Instant;

pub(super) async fn run(
    provider: Provider,
    result: &mut Value,
    stop: &Stop,
    deadline: Instant,
) -> Result<(), Failure> {
    let account = host::prerequisites(provider, stop, deadline).await?;
    install(provider, &account, result, stop, deadline).await
}

async fn install(
    provider: Provider,
    account: &Account,
    result: &mut Value,
    stop: &Stop,
    deadline: Instant,
) -> Result<(), Failure> {
    let recipe = super::recipe(provider);
    // Lock the account directory itself so aliases and separate core processes
    // share one claim, without creating a mutable lock file. Windows has a
    // claim file per account.
    let _claim = super::claim(&account.home)?;
    let destination = host::destination(provider, account);
    host::preflight(&destination, provider, account, stop, deadline).await?;
    let scratch = host::scratch(account)?;
    let script_path = scratch.path().join(recipe.script.unwrap_or_default());
    let ctx = Context {
        cwd: scratch.path(),
        env: host::installer_environment(provider, account),
        stop,
        deadline,
    };
    let before = destination.fingerprint("destination-inspect", &ctx).await?;

    if recipe.script.is_some() {
        let script = Script::new(script_path.clone())?;
        transport::download(&recipe, async |url| ctx.fetch(&script, url).await).await?;
        #[cfg(debug_assertions)]
        process::before_stop(
            crate::hooks::pause_at("installer-downloaded"),
            stop,
            deadline,
        )
        .await?;
        host::preflight(&destination, provider, account, stop, deadline).await?;
        script.check()?;
    }
    ctx.execute(&recipe, &script_path).await?;
    destination.check_roots(account)?;

    let after = changed(
        before.as_ref(),
        destination.fingerprint("destination-inspect", &ctx).await?,
    )?;
    let argv = [after
        .binary
        .to_str()
        .ok_or_else(destination_failure)?
        .to_owned()];
    let exact = operation_probe(provider, Some(&argv), stop, deadline).await?;
    let selected = operation_probe(provider, None, stop, deadline).await;
    if destination.fingerprint("destination-inspect", &ctx).await?.as_ref() != Some(&after) {
        return Err(destination_failure());
    }
    let mismatch = selected.as_ref().ok() != Some(&exact);
    result["destination"] = json!({"executable": exact.0, "version": exact.1});
    if let Ok((path, version)) = selected {
        result["selected"] = json!({"executable": path, "version": version});
    }
    if mismatch {
        result["remedy"] = json!("use_verified_executable");
        return Err(failure("installer_selection_mismatch"));
    }
    Ok(())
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

async fn operation_probe(
    provider: Provider,
    executable: Option<&[String]>,
    stop: &Stop,
    deadline: Instant,
) -> Result<(String, String), Failure> {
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
    if !info.compatible {
        return Err(destination_failure());
    }
    info.executable
        .zip(info.version)
        .ok_or_else(destination_failure)
}
