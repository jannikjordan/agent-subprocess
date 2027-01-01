//! What differs between the providers before and while their updater runs.

use super::super::verify::{self, destination_failure, stage_failure};
use super::super::{channel, refusal};
use super::{Account, Operation, Selected};
use crate::account::local_only::{admit_start, codex_start};
use crate::base::failure::{Error, Failure};
use crate::providers::claude_session::closed_check;
use crate::providers::{CODEX_NO_ENVIRONMENT, Provider, local_only_update_arguments};
use crate::rules::local_only;
use crate::system::platform::{self, Environment};
use crate::system::process::{self, Spec, restricted_environment};
use std::ffi::{OsStr, OsString};
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

/// Where the official installer of Codex puts its launcher, below the home.
const CODEX_LAUNCHERS: &str = ".local/bin";

impl Operation<'_> {
    /// With local calls only, nobody or a plan the mode offers may be signed in
    /// when Claude's updater starts. A plan that cannot be told refuses the
    /// update.
    pub(super) async fn check_sign_in(&self, binary: &Path, cwd: &Path) -> Result<(), Failure> {
        let checked =
            closed_check::check_sign_in(binary, cwd, self.local_only, true, self.stop, self.deadline)
                .await
                .map_err(Error::into_failure);
        process::settle_orphans(self.deadline).await?;
        self.check_running()?;
        checked.map_err(|error| {
            let rule = "the plan of the signed-in account could not be read as one the mode offers";
            stage_failure(error, local_only::refused("Updating a CLI", rule))
        })
    }

    /// With local calls only the updater of Codex gets the folder of the
    /// official launcher on its `PATH`, so discovery has to mean that launcher:
    /// the installer replaces no other one.
    pub(super) async fn require_official_launcher(
        &self,
        account: &Account,
        selected: &Selected,
    ) -> Result<(), Failure> {
        let official = account.home.join(CODEX_LAUNCHERS).join(self.provider.name());
        let launcher = selected.launcher.clone();
        self.bounded("update-launcher", move || {
            let place = |path: &Path| {
                Some(platform::canonical_lenient(path.parent()?).join(path.file_name()?))
            };
            (place(&launcher) == place(&official))
                .then_some(())
                .ok_or_else(|| refusal("package_managed_installation"))
        })
        .await
    }

    pub(super) async fn launch(&self, account: &Account, binary: &Path, cwd: &Path) -> Result<(), Failure> {
        self.check_running()?;
        let (base, options) = self.updater_setup(account, cwd).await?;
        let mut argv = vec![binary.as_os_str().into()];
        argv.extend(options.into_iter().map(OsString::from));
        argv.push("update".into());
        let spec = Spec {
            argv,
            cwd: cwd.into(),
            env: update_environment(self.provider, base, &account.store),
            label: hook_label!("update-command"),
        };
        let gate = match self.provider {
            Provider::Claude => {
                admit_start(self.local_only, "Updating a CLI", cwd, self.stop, self.deadline)
                    .await
                    .map_err(Error::into_failure)?
            }
            Provider::Codex => codex_start(self.local_only),
        };
        verify::vendor_command(spec, gate, (self.stop, self.deadline)).await
    }

    /// The environment and the options of the updater. With local calls only
    /// it starts from the closed environment of the call.
    async fn updater_setup(
        &self,
        account: &Account,
        private: &Path,
    ) -> Result<(Environment, Vec<String>), Failure> {
        if !self.local_only.is_on() {
            return Ok((platform::environment(), Vec::new()));
        }
        let mut base: Environment = restricted_environment().into_iter().collect();
        let kept = match self.provider {
            // What the person and the call say about updates has to reach the
            // updater all the same.
            Provider::Claude => {
                let own = channel::own(&account.store, self.stop, self.deadline).await?;
                if self.updates_off(&own) {
                    base.insert(channel::UPDATES_OFF.into(), "1".into());
                }
                own.into_settings()
            }
            // `codex update` reads no configuration, so no pin reaches it, and
            // a version that lacks a switch can still be updated.
            Provider::Codex => {
                self.close_codex_updater(&mut base, &account.home, private).await?;
                return Ok((base, Vec::new()));
            }
        };
        Ok((base, local_only_update_arguments(self.local_only, kept)))
    }

    /// The installer runs `sh` and `curl` from `PATH`, so the system's come
    /// first. The launcher's folder follows, or the installer writes it into
    /// the shell profile. `curl` reads the empty settings of the private folder
    /// and not the person's.
    async fn close_codex_updater(
        &self,
        env: &mut Environment,
        home: &Path,
        private: &Path,
    ) -> Result<(), Failure> {
        let settings = private.join(".curlrc");
        self.bounded("update-curlrc", move || {
            std::fs::File::create_new(settings)
                .map(drop)
                .map_err(|_| destination_failure())
        })
        .await?;
        env.insert("CURL_HOME".into(), private.into());
        env.insert("PATH".into(), updater_path(&home.join(CODEX_LAUNCHERS)));
        Ok(())
    }
}

#[cfg(unix)]
fn updater_path(launchers: &Path) -> OsString {
    let mut path = OsString::from(verify::SYSTEM_PATH);
    path.push(":");
    path.push(launchers);
    path
}

/// "Local calls only" is refused on Windows before any update.
#[cfg(windows)]
fn updater_path(launchers: &Path) -> OsString {
    PathBuf::from(launchers).into_os_string()
}

/// The core's environment, with the settings that apply to an update only.
pub(super) fn update_environment(
    provider: Provider,
    mut env: Environment,
    store: &Path,
) -> Vec<(OsString, OsString)> {
    // The updater runs in a private folder, where a relative setting would
    // name another store.
    let variable = OsString::from(provider.store_variable());
    if env.contains_key(&variable) {
        env.insert(variable, store.into());
    }
    // The SDK's instruction to the core, not a setting of the CLI.
    env.remove(OsStr::new(process::INHERIT_TERMINAL));
    let mut set = |name: &str, value: &str| env.insert(name.into(), value.into());
    set("DO_NOT_TRACK", "1");
    if provider == Provider::Codex {
        set("CODEX_NON_INTERACTIVE", "1");
        // `codex update` then leaves its managed background server alone
        // instead of restarting it inside our process tree.
        set(CODEX_NO_ENVIRONMENT.0, CODEX_NO_ENVIRONMENT.1);
    }
    let mut env = env.into_iter().collect();
    platform::set_system_drive(&mut env);
    env
}
