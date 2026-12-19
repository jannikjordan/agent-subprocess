//! Claude authentication leaves interactive input and output with the native terminal.

use super::{Action, Event, Identity, Method, Progress, Request, Snapshot, Status};
use crate::auth::{self, ClaudeAccount};
use crate::claims::{self, Store};
use crate::failure::{Failure, Result};
use crate::operation::{self, ProviderInfo};
use crate::process::{self, Spec, Stop};
use crate::providers::Provider;
use serde_json::json;
use std::ffi::OsString;
use std::time::Duration;
use tokio::time::Instant;

const TERMINAL_REFUSAL: &str =
    "A foreground terminal with supported process containment is unavailable.";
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

struct Context {
    directory: crate::platform::TemporaryDirectory,
    store: Store,
    env: Vec<(OsString, OsString)>,
}

struct Bound<'a> {
    context: &'a Context,
    argv: Vec<OsString>,
    login: bool,
    logout: bool,
}

impl Context {
    async fn new(action: Action, stop: &Stop, deadline: Instant) -> Result<Self> {
        let directory = operation::probe_directory(Provider::Claude)?;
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
        // The default store is not exported: on macOS Claude Code keys its keychain
        // entry by CLAUDE_CONFIG_DIR, so forcing it would hide the user's login and
        // make sign-in write an entry the plain CLI never reads. The CLI resolves
        // ~/.claude itself; the reported configDirectory is still checked.
        if explicit {
            env.push((STORE.into(), home.as_os_str().into()));
        }
        Ok(Self {
            directory,
            store,
            env,
        })
    }

    async fn select(
        &self,
        executable: Option<&[String]>,
        action: Action,
        stop: &Stop,
        deadline: Instant,
        detected: &mut super::Detection,
    ) -> Result<(Bound<'_>, Snapshot)> {
        process::CHILD_ENVIRONMENT
            .scope(
                self.env.clone(),
                super::select(
                    Provider::Claude,
                    executable,
                    self.directory.path(),
                    stop,
                    deadline,
                    detected,
                    async |installation, candidate_deadline| {
                        let commands = installation.declared_commands("auth").await?;
                        let bound = Bound {
                            context: self,
                            argv: installation.argv,
                            login: commands.contains("login"),
                            logout: commands.contains("logout"),
                        };
                        if (action == Action::SignIn && !bound.login)
                            || (action == Action::SignOut && !bound.logout)
                        {
                            return Err(unsupported(
                                "Claude Code does not declare the requested auth command.",
                            )
                            .into());
                        }
                        // Restricted status also works when host-session checks intercept subcommand help.
                        let snapshot = bound.snapshot(stop, candidate_deadline).await;
                        process::settle_orphans(candidate_deadline).await?;
                        Ok((bound, snapshot?))
                    },
                ),
            )
            .await
    }
}

impl Bound<'_> {
    async fn snapshot(&self, stop: &Stop, deadline: Instant) -> Result<Snapshot> {
        let account = auth::claude_account(
            &self.argv,
            self.context.directory.path(),
            stop,
            deadline,
            Some(&self.context.store),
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
        let store = self.context.store.clone();
        let verify = process::bounded_fs(
            "claude-auth-verify-launch",
            deadline,
            "Claude Code's credential store could not be verified.",
            move || store.verify_launch_path(),
        );
        process::before_stop(verify, stop, deadline).await??;
        Ok(())
    }

    fn command(&self, action: Action) -> Spec {
        let (command, label) = if action == Action::SignIn {
            ("login", "claude-auth-terminal")
        } else {
            ("logout", "claude-auth-logout")
        };
        Spec {
            argv: process::command(&self.argv, ["auth", command]),
            cwd: self.context.directory.path().to_owned(),
            env: self.context.env.clone(),
            label,
        }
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
    let context = Context::new(id.action, stop, deadline).await?;
    let _locks = if id.action != Action::Status {
        Some(claims::auth_mutation(&context.store, stop, deadline).await?)
    } else {
        None
    };
    let (bound, initial) = context
        .select(
            request.executable.as_deref(),
            id.action,
            stop,
            deadline,
            &mut super::Detection::default(),
        )
        .await?;
    process::CHILD_ENVIRONMENT
        .scope(context.env.clone(), async {
            events.emit(Progress::Started, deadline)?;
            if id.action == Action::Status {
                *snapshot = initial;
                return Ok(());
            }
            bound.verify_launch(stop, deadline).await?;
            let terminal_started = || events.emit(Progress::Terminal, deadline);
            let started: Option<&dyn Fn() -> Result<()>> =
                (id.action == Action::SignIn).then_some(&terminal_started);
            let result =
                process::run_auth_command(bound.command(id.action), stop, deadline, started).await;
            if matches!(&result, Err(crate::failure::Error::Fail(failure))
                if failure.message == process::AUTH_VERIFICATION_UNSAFE)
            {
                return result;
            }
            let (_handle, clean_stop) = process::stop_channel();
            let verification_deadline = Instant::now() + Duration::from_secs(3);
            let fresh = bound.snapshot(&clean_stop, verification_deadline).await;
            process::settle_orphans(verification_deadline).await?;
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
    sign_in: bool,
    info: &mut ProviderInfo,
    executable: Option<&[String]>,
    stop: &Stop,
    deadline: Instant,
) {
    let mut login = false;
    let mut logout = false;
    let mut detected = super::Detection::default();
    let outcome = async {
        let context = Context::new(Action::Status, stop, deadline).await?;
        let (bound, snapshot) = context
            .select(
                executable,
                if sign_in {
                    Action::SignIn
                } else {
                    Action::Status
                },
                stop,
                deadline,
                &mut detected,
            )
            .await?;
        login = bound.login;
        logout = bound.logout;
        Ok::<_, crate::failure::Error>(snapshot)
    }
    .await;
    if let Ok(snapshot) = &outcome {
        info.compatible = true;
        info.plan = snapshot.plan.map(str::to_owned);
        info.auth_status = match snapshot.status {
            Status::Out => "signed_out",
            Status::Eligible => "signed_in",
            Status::Ineligible => "subscription_required",
            Status::Unknown => "unknown",
        };
    }
    detected.apply(info, outcome.err());
    let unavailable = info.error.as_ref().map(|error| error.message.as_str());
    info.feature_checks = Some(json!({"auth":{
        "auth_status":unavailable,
        "browser_sign_in":"Claude Code owns the browser flow from its terminal.",
        "device_sign_in":"This provider has no device sign-in route.",
        "terminal_sign_in":if !process::native_auth_terminal() { TERMINAL_REFUSAL } else { unavailable.unwrap_or(if login { "not live-verified" } else { "The CLI does not declare auth login." }) },
        "sign_out":unavailable.unwrap_or(if logout { "not live-verified" } else { "The CLI does not declare auth logout." }),
    }}));
}
