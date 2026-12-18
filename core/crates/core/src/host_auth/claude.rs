//! Claude authentication leaves interactive input and output with the native terminal.

use super::{Action, Event, Identity, Method, Progress, Request, Snapshot, Status};
use crate::auth::{self, ClaudeAccount};
use crate::claims::{self, Store};
use crate::failure::{Failure, Result};
use crate::operation::{self, ProviderInfo};
use crate::process::{self, Invocation, Reply, Spec, Stop};
use crate::providers::Provider;
use serde_json::json;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

const TERMINAL_REFUSAL: &str = "The caller has no controlling terminal or console.";
const STORE: &str = "CLAUDE_CONFIG_DIR";

fn unsupported(message: &'static str) -> Failure {
    Failure::new("unsupported_setting", message)
}

fn failed() -> Failure {
    Failure::new(
        "auth_flow_failed",
        "Claude Code could not verify the authentication operation. Check the CLI and try again.",
    )
}

struct Bound {
    directory: crate::platform::TemporaryDirectory,
    store: Store,
    argv: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    version: Option<String>,
    login: bool,
    logout: bool,
}

impl Bound {
    async fn new(
        executable: Option<&[String]>,
        action: Action,
        stop: &Stop,
        deadline: Instant,
    ) -> Result<Self> {
        let platform = operation::check_platform()?;
        operation::check_executable(executable)?;
        if executable.is_some_and(|argv| argv.len() != 1) {
            return Err(unsupported(
                "Authentication requires an executable without argument prefixes.",
            )
            .into());
        }
        let directory = operation::probe_directory(Provider::Claude)?;
        let cwd = directory.path();
        let host_cwd = std::env::current_dir()?;
        let mut env = process::restricted_environment();
        let configured = std::env::var_os(STORE).filter(|path| !path.is_empty());
        let explicit = configured.is_some();
        if let Some(path) = configured {
            env.push((STORE.into(), path));
        }
        let home = Provider::Claude.store(&env, &host_cwd).ok_or_else(failed)?;
        let store = Store::new(Provider::Claude, Some(home.clone()));
        let prepare = process::bounded_fs(
            "claude-auth-store",
            deadline,
            "Claude Code's credential store could not be bound.",
            {
                let store = store.clone();
                let home = home.clone();
                move || {
                    if !explicit
                        && action != Action::Status
                        && std::fs::symlink_metadata(&home)
                            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                    {
                        crate::platform::create_private_directory(&home)
                            .or_else(|error| {
                                if error.kind() == std::io::ErrorKind::AlreadyExists {
                                    Ok(())
                                } else {
                                    Err(error)
                                }
                            })
                            .map_err(|_| {
                                unsupported("Claude Code's credential store could not be created.")
                            })?;
                    }
                    store.bind(false, action == Action::Status)
                }
            },
        );
        process::before_stop(prepare, stop, deadline).await??;
        let home = store.bound_path().unwrap_or(&home);
        if home.to_str().is_none() {
            return Err(unsupported("CLAUDE_CONFIG_DIR must be valid Unicode.").into());
        }
        env.retain(|(key, _)| !key.eq_ignore_ascii_case(STORE));
        env.push((STORE.into(), home.as_os_str().into()));
        let (argv, version, login, logout) = process::CHILD_ENVIRONMENT
            .scope(env.clone(), async {
                // The restricted status response establishes compatibility. Subcommand
                // help can be intercepted by the CLI's host-session sign-in checks.
                let mut installation = operation::find_installation(
                    Provider::Claude,
                    platform,
                    executable,
                    &[],
                    cwd,
                    stop,
                    deadline,
                )
                .await?;
                installation.argv[0] =
                    crate::platform::resolve(Path::new(&installation.argv[0]))?.into_os_string();
                installation
                    .require_version([2, 1, 351], "host authentication")
                    .await?;
                let version = installation.version_facts().await?.version();
                let commands = installation.declared_commands("auth").await?;
                Ok::<_, crate::failure::Error>((
                    installation.argv,
                    version,
                    commands.contains("login"),
                    commands.contains("logout"),
                ))
            })
            .await?;
        Ok(Self {
            directory,
            store,
            argv,
            env,
            version,
            login,
            logout,
        })
    }

    async fn snapshot(&self, stop: &Stop, deadline: Instant) -> Result<Snapshot> {
        let account = auth::claude_account(
            &self.argv,
            self.directory.path(),
            stop,
            deadline,
            Some(&self.store),
        )
        .await?;
        Ok(match account {
            ClaudeAccount::Out => Snapshot {
                status: Status::Out,
                plan: None,
            },
            ClaudeAccount::Eligible(plan) => Snapshot {
                status: Status::Eligible,
                plan: crate::run_rules::AUTH_PLANS
                    .iter()
                    .copied()
                    .find(|known| *known == plan),
            },
            ClaudeAccount::Ineligible => Snapshot {
                status: Status::Ineligible,
                plan: None,
            },
        })
    }

    async fn verify_launch(&self, stop: &Stop, deadline: Instant) -> Result<()> {
        let store = self.store.clone();
        let verify = process::bounded_fs(
            "claude-auth-verify-launch",
            deadline,
            "Claude Code's credential store could not be verified.",
            move || store.verify_launch_path(),
        );
        process::before_stop(verify, stop, deadline).await??;
        Ok(())
    }

    async fn logout(&self, stop: &Stop, deadline: Instant) -> Result<()> {
        let argv = process::command(&self.argv, ["auth", "logout"]);
        let invocation = Invocation {
            argv: &argv,
            cwd: self.directory.path(),
            input: Vec::new(),
            interactive: false,
            blank_records: false,
            label: "claude-auth-logout",
        };
        let exit = process::run_child(
            invocation,
            &mut |_| Ok(Reply::Nothing),
            stop,
            deadline,
            None,
        )
        .await?
        .complete()?;
        if exit.code != 0 {
            return Err(failed().into());
        }
        Ok(())
    }
}

pub(super) async fn execute(
    id: &Identity,
    request: Request,
    events: &Event<'_>,
    deadline: Instant,
    snapshot: &mut Snapshot,
) -> Result<()> {
    match request.method {
        Some(Method::Browser | Method::Device) => {
            return Err(unsupported("Claude Code sign-in requires its terminal route.").into());
        }
        Some(Method::Terminal) if !process::native_auth_terminal() => {
            return Err(unsupported(TERMINAL_REFUSAL).into());
        }
        _ => {}
    }
    let stop = events.stop;
    let bound = Bound::new(request.executable.as_deref(), id.action, stop, deadline).await?;
    if (id.action == Action::SignIn && !bound.login)
        || (id.action == Action::SignOut && !bound.logout)
    {
        return Err(unsupported("Claude Code does not declare the requested auth command.").into());
    }
    process::CHILD_ENVIRONMENT
        .scope(bound.env.clone(), async {
            events.emit(Progress::Started, deadline)?;
            if id.action == Action::Status {
                let result = bound.snapshot(stop, deadline).await;
                process::settle_orphans().await;
                *snapshot = result?;
                return Ok(());
            }
            let _locks = claims::auth_mutation(&bound.store, stop, deadline).await?;
            let initial = bound.snapshot(stop, deadline).await;
            process::settle_orphans().await;
            initial?;
            bound.verify_launch(stop, deadline).await?;
            let result = if id.action == Action::SignIn {
                let spec = Spec {
                    argv: process::command(&bound.argv, ["auth", "login"]),
                    cwd: bound.directory.path().to_owned(),
                    env: bound.env.clone(),
                    label: "claude-auth-terminal",
                };
                process::with_auth_terminal(spec, stop, deadline, || {
                    events.emit(Progress::Terminal, deadline)
                })
                .await
            } else {
                bound.logout(stop, deadline).await
            };
            process::settle_orphans().await;
            let (_handle, clean_stop) = process::stop_channel();
            let fresh = bound
                .snapshot(&clean_stop, Instant::now() + Duration::from_secs(3))
                .await;
            process::settle_orphans().await;
            let verification = fresh.map(|state| *snapshot = state);
            result?;
            process::check_deadline(deadline)?;
            verification?;
            if (id.action == Action::SignIn && snapshot.status == Status::Eligible)
                || (id.action == Action::SignOut && snapshot.status == Status::Out)
            {
                return Ok(());
            }
            Err(failed().into())
        })
        .await
}

pub(super) async fn inventory(
    info: &mut ProviderInfo,
    executable: Option<&[String]>,
    stop: &Stop,
    deadline: Instant,
) {
    let mut login = false;
    let mut logout = false;
    let outcome = async {
        let bound = Bound::new(executable, Action::Status, stop, deadline).await?;
        info.executable = bound
            .argv
            .first()
            .map(|path| path.to_string_lossy().into_owned());
        info.version = bound.version.clone();
        login = bound.login;
        logout = bound.logout;
        process::CHILD_ENVIRONMENT
            .scope(bound.env.clone(), bound.snapshot(stop, deadline))
            .await
    }
    .await;
    match outcome {
        Ok(snapshot) => {
            info.compatible = true;
            info.plan = snapshot.plan.map(str::to_owned);
            info.auth_status = match snapshot.status {
                Status::Out => "signed_out",
                Status::Eligible => "signed_in",
                Status::Ineligible => "subscription_required",
                Status::Unknown => "unknown",
            };
        }
        Err(error) => info.error = Some(error.into_failure()),
    }
    let unavailable = info.error.as_ref().map(|error| error.message.as_str());
    info.feature_checks = Some(json!({"auth":{
        "auth_status":unavailable,
        "browser_sign_in":"Claude Code owns the browser flow from its terminal.",
        "device_sign_in":"This provider has no device sign-in route.",
        "terminal_sign_in":if !process::native_auth_terminal() { TERMINAL_REFUSAL } else { unavailable.unwrap_or(if login { "not live-verified" } else { "The CLI does not declare auth login." }) },
        "sign_out":unavailable.unwrap_or(if logout { "not live-verified" } else { "The CLI does not declare auth logout." }),
    }}));
}
