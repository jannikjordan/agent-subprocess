//! Report and run the CLI's own update for the two official layouts.

use crate::account::local_only::admit_start;
use crate::rules::local_only;
use crate::system::policy::LocalOnly;
use super::verify::{self, Context, Destination, destination_failure, stage_failure};
use super::{channel, claim, offer_manual_route, refusal, report_error, settled, transport};
use crate::install::compat::{self, HelpCache, Installation};
use crate::install::discovery;
use crate::base::failure::{Error, Failure};
use crate::providers::claude_session::closed_check;
use crate::system::claims::{self, LockedFile, Store};
use crate::system::platform::schema_file::profile_directory::ProfileDirectory;
use crate::system::platform::{self, Environment, TemporaryDirectory};
use crate::system::process::{self, CHILD_ENVIRONMENT, Spec, Stop, restricted_environment};
use crate::providers::{Provider, local_only_update_arguments};
use crate::{run::operation, wire::protocol};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use tokio::time::Instant;

const CLAUDE_RELEASES: &str = "https://downloads.claude.ai/claude-code-releases";
const CODEX_LATEST: &str = "https://releases.openai.com/codex/channels/latest";
/// Set for the update process only, so `codex update` leaves its managed
/// background server alone instead of restarting it inside our process tree.
const SKIP_SERVER_RESTART: (&str, &str) = ("CODEX_EXEC_SERVER_URL", "none");

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Check,
    Update,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(rename = "type")]
    _kind: String,
    #[serde(rename = "operation_id")]
    _id: String,
    #[serde(rename = "provider")]
    _provider: String,
    action: Action,
    deadline_seconds: f64,
    #[serde(default)]
    custom_executable: bool,
    /// Sent by an SDK that reads the result of the check after an update.
    #[serde(default)]
    version_check: bool,
    /// Read by the stdin reader.
    #[serde(default, rename = "local_only")]
    _local_only: bool,
    #[serde(default, rename = "require_local_only")]
    _require_local_only: bool,
}

impl Request {
    /// What "local calls only" is asked about.
    pub(crate) fn operation(&self) -> local_only::Operation {
        match self.action {
            Action::Check => local_only::Operation::UpdateCheck,
            Action::Update => local_only::Operation::Update,
        }
    }

    /// The action the result of a refused request echoes.
    pub(crate) fn refused(&self, id: &protocol::RunIdentity, failure: &Failure) -> Value {
        json!({
            "operation_id": id.run_id, "provider": id.provider.name(), "action": self.action,
            "outcome": "error", "error": failure.to_json(),
        })
    }
}

pub(crate) async fn run(
    id: protocol::RunIdentity,
    request: Option<Request>,
    stop: &Stop,
    start: Instant,
    local_only: LocalOnly,
) -> Value {
    let mut result = json!({"operation_id": id.run_id, "provider": id.provider.name()});
    // A request the core cannot read ran no stage and names no action.
    let Some(request) = request else {
        report_error(&mut result, id.provider, &Failure::invalid_frame());
        return result;
    };
    result["action"] = json!(request.action);
    let outcome = async {
        if !(request.deadline_seconds.is_finite() && request.deadline_seconds > 0.0) {
            return Err(Failure::invalid_frame());
        }
        let deadline = operation::deadline_after(request.deadline_seconds, start);
        process::check_deadline(deadline)?;
        if request.custom_executable {
            return Err(refusal("custom_executable"));
        }
        let operation = Operation {
            provider: id.provider,
            stop,
            deadline,
            local_only,
            version_check: request.version_check,
        };
        if local_only.is_on() && matches!(request.action, Action::Update) && !request.version_check {
            let rule = "the app's SDK cannot read the check of the new version";
            return Err(local_only::refused("Updating a CLI", rule));
        }
        operation
            .in_mode_environment(async {
                match request.action {
                    Action::Check => operation.check(&mut result).await,
                    Action::Update => operation.update(&mut result).await,
                }
            })
            .await
    }
    .await;
    if let Err(error) = settled(outcome, stop) {
        report_error(&mut result, id.provider, &error);
        trim_failed(&mut result, error.code);
    }
    result
}

/// Drop what a failure's code does not carry. A failed check still names the
/// installed CLI, and a failed update the version it started from.
fn trim_failed(result: &mut Value, code: &str) {
    let kept: &[&str] = match code {
        "update_check_failed" => &["installed"],
        "installer_selection_mismatch" => &["before", "after", "selected", "remedy", "check"],
        "installer_unavailable" => &["setup_url", "remedy"],
        _ => &["before"],
    };
    result.as_object_mut().unwrap().retain(|name, _| {
        ["operation_id", "provider", "action", "outcome", "error"].contains(&name.as_str())
            || kept.contains(&name.as_str())
    });
}

/// The CLI discovery offers first, whatever its compatibility or sign-in.
struct Selected {
    launcher: PathBuf,
    binary: PathBuf,
    version: String,
}

struct Operation<'a> {
    provider: Provider,
    stop: &'a Stop,
    deadline: Instant,
    local_only: LocalOnly,
    version_check: bool,
}

/// The account home and the CLI's effective configuration folder, both absolute.
struct Account {
    home: PathBuf,
    store: PathBuf,
}

impl Operation<'_> {
    /// In "local calls only" the updater, every probe and the reading of the
    /// update source get one closed environment, bound to the account folder of
    /// this call.
    async fn in_mode_environment<T>(
        &self,
        work: impl Future<Output = Result<T, Failure>>,
    ) -> Result<T, Failure> {
        if !self.local_only.is_on() {
            return work.await;
        }
        let folder = crate::account::folder::environment(self.provider, self.stop, self.deadline)
            .await
            .map_err(Error::into_failure)?;
        let profiles = (self.provider == Provider::Claude)
            .then(ProfileDirectory::new)
            .transpose()?;
        let mut environment = operation::probe_environment(
            &folder,
            profiles.as_ref(),
            self.provider,
            self.local_only,
        );
        environment.extend(verify::host_proxies());
        CHILD_ENVIRONMENT.scope(environment, folder.keep(work)).await
    }

    async fn check(&self, result: &mut Value) -> Result<(), Failure> {
        let account = self.account().await?;
        let selected = self.select("update-discovery").await?;
        result["installed"] = artifact(&selected.binary, &selected.version)?;
        result["outcome"] = json!("checked");
        if self.official_root(&account, &selected).await?.is_none() {
            let reason = "package_managed_installation";
            result["reason"] = json!(reason);
            offer_manual_route(result, self.provider, reason);
            return Ok(());
        }
        let source = match self.provider {
            Provider::Codex => CODEX_LATEST.to_owned(),
            Provider::Claude => {
                let channel = if self.local_only.is_on() {
                    let own = channel::own(&account.store, self.stop, self.deadline).await?;
                    let off = self.updates_off(&own)
                        || channel::managed_blocks_updates(&account.store, self.stop, self.deadline)
                            .await?;
                    // An SDK that reads the check also knows this reason.
                    if off && self.version_check {
                        result["reason"] = json!("updates_disabled");
                    }
                    Some(own.channel().to_owned())
                } else {
                    let found = channel::read(&account.store, self.stop, self.deadline).await?;
                    found.map(str::to_owned)
                };
                let Some(channel) = channel else {
                    result["reason"] = json!("update_channel_unknown");
                    return Ok(());
                };
                format!("{CLAUDE_RELEASES}/{channel}")
            }
        };
        let available = self.available_version(&account.home, &source).await?;
        let newer = compat::is_newer_release(self.provider, &available, &selected.version)
            .ok_or_else(check_failed)?;
        result["available_version"] = json!(available);
        result["update_available"] = json!(newer);
        Ok(())
    }

    async fn update(&self, result: &mut Value) -> Result<(), Failure> {
        let account = self.account().await?;
        let home = account.home.clone();
        let _claim = self.bounded("update-claim", move || claim(&home)).await?;
        // In the mode, held from the plan check through the updater and the
        // proof, so that no sign-in by the library changes the account.
        let _sign_ins = match self.local_only.is_on() {
            true => Some(self.hold_sign_ins(&account.store).await?),
            false => None,
        };
        let selected = self.select("update-discovery").await?;
        // The launcher and the root are bound here for the whole operation.
        let destination = Destination {
            launcher: selected.launcher.clone(),
            root: self
                .official_root(&account, &selected)
                .await?
                .ok_or_else(|| refusal("package_managed_installation"))?,
        };
        self.in_folder(
            "update-work-removal",
            destination_failure,
            TemporaryDirectory::new,
            async |folder| self.apply(&account, &destination, folder, result).await,
        )
        .await
    }

    /// Bind the CLI, run its update and verify what it left behind.
    async fn apply(
        &self,
        account: &Account,
        destination: &Destination,
        folder: &Path,
        result: &mut Value,
    ) -> Result<(), Failure> {
        let ctx = Context {
            cwd: folder,
            env: verify::environment(&account.home),
            stop: self.stop,
            deadline: self.deadline,
            local_only: self.local_only,
        };
        let bound = destination
            .fingerprint("update-bind", &ctx)
            .await?
            .ok_or_else(destination_failure)?;
        let before = self
            .version(&bound.binary)
            .await?
            .ok_or_else(destination_failure)?;
        result["before"] = artifact(&bound.binary, &before)?;

        // Nothing runs unless the launcher still reaches the bound binary. The
        // update starts that file itself, so a later switch changes nothing.
        if self.local_only.is_on() {
            self.check_sign_in(&bound.binary, folder).await?;
        }
        if destination.fingerprint("update-revalidate", &ctx).await?.as_ref() != Some(&bound) {
            return Err(destination_failure());
        }
        self.launch(account, &bound.binary, folder).await?;
        self.verify(destination, &ctx, (&bound, &before), result).await
    }

    async fn hold_sign_ins(&self, store: &Path) -> Result<Vec<LockedFile>, Failure> {
        let store = Store::new(self.provider, Some(store.to_owned()));
        claims::auth_mutation(&store, self.stop, self.deadline).await.map_err(|error| {
            let error = error.into_failure();
            match error.code {
                "auth_busy" => error,
                _ => stage_failure(error, destination_failure()),
            }
        })
    }

    /// Nobody, or a plan the mode offers, may be signed in when the updater
    /// starts. A plan that cannot be told refuses the update.
    async fn check_sign_in(&self, binary: &Path, cwd: &Path) -> Result<(), Failure> {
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

    async fn bounded<T: Send + 'static>(
        &self,
        stage: &'static str,
        work: impl FnOnce() -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        verify::bounded(stage, self.stop, self.deadline, work).await
    }

    async fn account(&self) -> Result<Account, Failure> {
        let provider = self.provider;
        // In the mode this is the folder bound for this call, already resolved.
        let scoped = self.local_only.is_on().then(restricted_environment);
        self.bounded("update-home", move || {
            let home = platform::home_directory()
                .and_then(|path| platform::resolve(&path).ok())
                .ok_or_else(destination_failure)?;
            let variables: Vec<(OsString, OsString)> =
                scoped.unwrap_or_else(|| platform::environment().into_iter().collect());
            // A relative setting counts from the working directory, as it does
            // for the CLI, and every later stage gets the resolved folder.
            let cwd = std::env::current_dir().map_err(|_| destination_failure())?;
            let store = provider
                .store(&variables, &cwd)
                .ok_or_else(destination_failure)?;
            Ok(Account { home, store })
        })
        .await
    }

    /// Work in a private folder that is made and removed like every other file
    /// access. A stopped removal finishes on its own thread.
    async fn in_folder<T>(
        &self,
        removal_stage: &'static str,
        fallback: fn() -> Failure,
        make: impl FnOnce() -> std::io::Result<TemporaryDirectory> + Send + 'static,
        work: impl AsyncFnOnce(&Path) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let folder = self
            .bounded("update-folder", move || make().map_err(|_| fallback()))
            .await?;
        let outcome = work(folder.path()).await;
        let removal = self
            .bounded(removal_stage, move || {
                drop(folder);
                Ok(())
            })
            .await;
        // An earlier error keeps precedence over a removal that timed out.
        outcome.and_then(|value| removal.map(|()| value))
    }

    /// Whether the call's environment or the person's settings block updates.
    fn updates_off(&self, own: &channel::Own) -> bool {
        let called = platform::environment()
            .get(OsStr::new(channel::UPDATES_OFF))
            .and_then(|value| value.to_str())
            .is_some_and(channel::is_on);
        called || own.updates_off
    }

    fn check_running(&self) -> Result<(), Failure> {
        if self.stop.is_set() {
            return Err(crate::account::host_auth::interruption(self.stop));
        }
        process::check_deadline(self.deadline)
    }

    /// The version banner of one binary, None when it reports none.
    async fn version(&self, binary: &Path) -> Result<Option<String>, Failure> {
        self.probe(binary, async |installation| {
            installation.version_facts().await.map(|facts| facts.version())
        })
        .await
    }

    /// Like [`Self::version`], but a binary that could not be asked is an error.
    async fn start_version(&self, binary: &Path) -> Result<Option<String>, Failure> {
        self.probe(binary, async |installation| installation.start_version().await)
            .await
    }

    async fn probe(
        &self,
        binary: &Path,
        ask: impl AsyncFnOnce(Installation<'_>) -> crate::base::failure::Result<Option<String>>,
    ) -> Result<Option<String>, Failure> {
        let provider = self.provider;
        let make = move || operation::probe_directory(provider);
        let removal = "update-probe-removal";
        self.in_folder(removal, destination_failure, make, async |folder| {
            let installation = Installation::new(
                self.provider,
                vec![binary.as_os_str().into()],
                folder,
                self.stop,
                self.deadline,
                HelpCache::default(),
            )
            .local_only(self.local_only);
            let version = ask(installation).await.map_err(Error::into_failure);
            process::settle_orphans(self.deadline).await?;
            // A probe that was stopped says nothing about the binary.
            self.check_running()?;
            version
        })
        .await
    }

    /// The CLI discovery offers first that reports a version.
    async fn select(&self, stage: &'static str) -> Result<Selected, Failure> {
        let platform = operation::check_platform()?;
        let provider = self.provider;
        let candidates = self
            .bounded(stage, move || {
                Ok(discovery::host_launchers(provider, platform))
            })
            .await?;
        for (launcher, binary) in candidates {
            if let Some(version) = self.version(&binary).await? {
                return Ok(Selected {
                    launcher,
                    binary,
                    version,
                });
            }
        }
        Err(crate::base::failure::os_failure(
            &std::io::ErrorKind::NotFound.into(),
        ))
    }

    /// The official installer's root, when the selected file lies inside it.
    async fn official_root(
        &self,
        account: &Account,
        selected: &Selected,
    ) -> Result<Option<PathBuf>, Failure> {
        let single_file = self.provider == Provider::Claude && cfg!(windows);
        let root = verify::official_root(self.provider, &account.home, &account.store);
        let binary = selected.binary.clone();
        self.bounded("update-root", move || {
            let root = verify::bound_root(&root, single_file);
            Ok(verify::holds(&root, &binary).then_some(root))
        })
        .await
    }

    /// Ask the vendor's release host which version it offers.
    async fn available_version(&self, home: &Path, source: &str) -> Result<String, Failure> {
        let (removal, make) = ("update-source-removal", TemporaryDirectory::new);
        self.in_folder(removal, check_failed, make, async |folder| {
            let ctx = Context {
                cwd: folder,
                env: verify::environment(home),
                stop: self.stop,
                deadline: self.deadline,
                local_only: self.local_only,
            };
            let keep_interruption = |error| stage_failure(error, check_failed());
            #[cfg(any(target_os = "linux", windows))]
            ctx.require_bounded_curl(check_failed())
                .await
                .map_err(keep_interruption)?;
            let output = folder.join("version");
            let response = ctx
                .request(source, &output)
                .await
                .map_err(keep_interruption)?;
            let body = self
                .bounded("update-response", move || {
                    let mut body = Vec::new();
                    File::open(&output)
                        .and_then(|file| file.take(transport::MAX_BYTES + 1).read_to_end(&mut body))
                        .map_err(|_| check_failed())?;
                    Ok(body)
                })
                .await?;
            if response != "200 " || body.len() as u64 > transport::MAX_BYTES {
                return Err(check_failed());
            }
            match self.provider {
                Provider::Claude => std::str::from_utf8(&body).ok().and_then(claude_version),
                Provider::Codex => codex_version(&body),
            }
            .ok_or_else(check_failed)
        })
        .await
    }

    async fn launch(&self, account: &Account, binary: &Path, cwd: &Path) -> Result<(), Failure> {
        self.check_running()?;
        // The mode's environment is already the closed one. What the person and
        // the call say about updates has to reach the updater all the same.
        let (base, kept) = match self.local_only.is_on() {
            true => {
                let own = channel::own(&account.store, self.stop, self.deadline).await?;
                let mut base: Environment = restricted_environment().into_iter().collect();
                if self.updates_off(&own) {
                    base.insert(channel::UPDATES_OFF.into(), "1".into());
                }
                (base, own.into_settings())
            }
            false => (platform::environment(), Default::default()),
        };
        let mut argv = vec![binary.as_os_str().into()];
        argv.extend(local_only_update_arguments(self.local_only, kept).into_iter().map(OsString::from));
        argv.push("update".into());
        let spec = Spec {
            argv,
            cwd: cwd.into(),
            env: update_environment(self.provider, base, &account.store),
            label: hook_label!("update-command"),
        };
        // Codex is refused in the mode before this, so only Claude is admitted.
        let gate = admit_start(self.local_only, "Updating a CLI", cwd, self.stop, self.deadline)
            .await
            .map_err(Error::into_failure)?;
        verify::vendor_command(spec, gate, (self.stop, self.deadline)).await
    }
}

fn artifact(binary: &Path, version: &str) -> Result<Value, Failure> {
    let executable = binary.to_str().ok_or_else(destination_failure)?;
    Ok(json!({"executable": executable, "version": version}))
}

/// The core's environment, with the settings that apply to an update only.
fn update_environment(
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
        set(SKIP_SERVER_RESTART.0, SKIP_SERVER_RESTART.1);
    }
    let mut env = env.into_iter().collect();
    platform::set_system_drive(&mut env);
    env
}

fn check_failed() -> Failure {
    Failure::new(
        "update_check_failed",
        "The available version could not be read from the official source.",
    )
}

/// The Claude channel file holds one version and nothing else.
fn claude_version(text: &str) -> Option<String> {
    compat::is_release(text).then(|| text.to_owned())
}

/// The Codex channel names one release tag, `rust-vX.Y.Z`.
fn codex_version(body: &[u8]) -> Option<String> {
    let latest = crate::screening::user_cli::screen::claude::parse(body).ok()?;
    let version = latest.get("tag_name")?.as_str()?.strip_prefix("rust-v")?;
    compat::is_release(version).then(|| version.to_owned())
}

mod replacement;
#[cfg(test)]
mod tests;
