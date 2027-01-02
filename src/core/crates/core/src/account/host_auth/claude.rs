//! Claude authentication delegates sign-in to the native CLI.

use super::{Action, Codes, Event, Identity, Method, Progress, Request, Snapshot, Status};
use crate::account::auth::{self, ClaudeAccount};
use crate::account::local_only::admit_start;
use crate::providers::{local_only_account_arguments, restrict_environment};
use crate::system::platform::schema_file::profile_directory::ProfileDirectory;
use crate::system::policy::LocalOnly;
use crate::system::claims::{self, Store};
use crate::base::failure::{Failure, Result};
use crate::run::operation::{self, ProviderInfo};
use crate::system::process::{self, AuthProgress, Spec, Stop};
use crate::providers::Provider;
use crate::rules::run_rules::table::{self, AUTH_STATUS_TERMINAL_REMEDY};
use serde_json::json;
use std::ffi::OsString;
use std::time::Duration;
use tokio::time::Instant;

mod code;

const TERMINAL_REFUSAL: &str =
    "A foreground terminal with supported process containment is unavailable.";
const STORE: &str = "CLAUDE_CONFIG_DIR";

fn gui_platform() -> Result<()> {
    if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        Ok(())
    } else {
        Err(Failure::new("unqualified_platform", AUTH_STATUS_TERMINAL_REMEDY).into())
    }
}

fn gui_desktop() -> Result<()> {
    #[cfg(target_os = "linux")]
    let headless = ["DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"]
        .iter()
        .all(|name| std::env::var_os(name).is_none_or(|value| value.is_empty()));
    #[cfg(windows)]
    let headless = process::auth_in_session_zero();
    #[cfg(target_os = "macos")]
    let headless = !caller_has_graphic_session();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let headless = false;
    if headless {
        return Err(terminal_required().into());
    }
    #[cfg(target_os = "linux")]
    if !process::auth_gui_containment_available() {
        return Err(
            Failure::unsupported("The core cannot supervise the Claude Code sign-in process tree.").into(),
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn caller_has_graphic_session() -> bool {
    const CALLER_SECURITY_SESSION: u32 = u32::MAX;
    const SESSION_HAS_GRAPHIC_ACCESS: u32 = 0x0010;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SessionGetInfo(session: u32, session_id: *mut u32, attributes: *mut u32) -> i32;
    }

    #[cfg(debug_assertions)]
    if crate::base::hooks::enabled(crate::base::hooks::AUTH_HEADLESS) {
        return false;
    }
    // Query the caller's login session even if another user owns the console.
    // SAFETY: The session ID output is optional and attributes is writable.
    let mut attributes = 0;
    let status = unsafe {
        SessionGetInfo(
            CALLER_SECURITY_SESSION,
            std::ptr::null_mut(),
            &mut attributes,
        )
    };
    status == 0 && attributes & SESSION_HAS_GRAPHIC_ACCESS != 0
}

fn terminal_required() -> Failure {
    Failure::new("auth_terminal_required", AUTH_STATUS_TERMINAL_REMEDY)
}

fn failed() -> Failure {
    Failure::new(
        "auth_flow_failed",
        "Claude Code could not verify the authentication operation. Check the CLI and try again.",
    )
}

struct Context {
    /// Whether this status was asked for the account address.
    include_identity: bool,
    directory: crate::system::platform::TemporaryDirectory,
    store: Store,
    env: Vec<(OsString, OsString)>,
    local_only: LocalOnly,
    /// The empty Anthropic profile of "local calls only".
    _profiles: Option<ProfileDirectory>,
}

struct Bound<'a> {
    context: &'a Context,
    argv: Vec<OsString>,
    login: bool,
    logout: bool,
}

impl Context {
    async fn new(
        action: Action,
        local_only: LocalOnly,
        stop: &Stop,
        deadline: Instant,
    ) -> Result<Self> {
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
                    if !explicit && action != Action::Status {
                        super::create_missing_home(&home).map_err(|_| {
                            Failure::unsupported("Claude Code's credential store could not be created.")
                        })?;
                    }
                    store.bind_claude_auth(action != Action::SignOut, explicit)
                }
            },
        );
        process::before_stop(prepare, stop, deadline).await??;
        let home = store.bound_path().unwrap_or(&home);
        if home.to_str().is_none() {
            crate::account::folder::require_unicode(Provider::Claude, home.as_os_str())?;
        }
        env.retain(|(key, _)| !key.eq_ignore_ascii_case(STORE));
        // The default store is not exported: on macOS Claude Code keys its keychain
        // entry by CLAUDE_CONFIG_DIR, so forcing it would hide the user's login and
        // make sign-in write an entry the plain CLI never reads. The CLI resolves
        // ~/.claude itself; the reported configDirectory is still checked.
        if explicit {
            env.push((STORE.into(), home.as_os_str().into()));
        }
        restrict_environment(&mut env, Provider::Claude, local_only);
        let profiles = (local_only != LocalOnly::Off).then(ProfileDirectory::new).transpose()?;
        if let Some(profiles) = &profiles {
            operation::isolate_profile(&mut env, profiles);
        }
        Ok(Self {
            _profiles: profiles,
            include_identity: false,
            directory,
            store,
            env,
            local_only,
        })
    }

    /// Refuse a sign-in or sign-out before any probe, so that the message names it.
    async fn refuse_early(&self, action: Action, stop: &Stop, deadline: Instant) -> Result<()> {
        if action == Action::Status {
            return Ok(());
        }
        let cwd = self.directory.path();
        let early = admit_start(self.local_only, function_of(action), cwd, stop, deadline);
        process::CHILD_ENVIRONMENT.scope(self.env.clone(), early).await?;
        Ok(())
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
                    (detected, self.local_only, "host authentication"),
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
                            return Err(Failure::unsupported(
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
        let (account, data) = auth::claude_status(
            &self.argv,
            self.context.directory.path(),
            stop,
            deadline,
            Some(&self.context.store),
            self.context.local_only,
            None,
            auth::Members::Lenient,
        )
        .await?;
        let auth_source = account.auth_source();
        Ok(match account {
            ClaudeAccount::Out => Snapshot {
                status: Status::Out,
                auth_source,
                plan: None,
                details: Default::default(),
            },
            ClaudeAccount::Eligible(plan) => Snapshot {
                status: Status::Eligible,
                auth_source,
                plan: crate::rules::run_rules::AUTH_PLANS
                    .iter()
                    .copied()
                    .find(|known| *known == plan),
                details: auth::SignInDetails::claude(&data, self.context.include_identity),
            },
            ClaudeAccount::Ineligible(_) => Snapshot {
                status: Status::Ineligible,
                auth_source,
                plan: None,
                details: Default::default(),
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

    fn command(&self, action: Action, gui: bool) -> Spec {
        let (command, label) = if gui {
            ("login", "claude-auth-gui")
        } else if action == Action::SignIn {
            ("login", "claude-auth-terminal")
        } else {
            ("logout", "claude-auth-logout")
        };
        let env = self.context.env.clone();
        #[cfg(target_os = "linux")]
        let env = {
            let mut env = env;
            if gui {
                // These are the session variables exercised by the qualified desktop.
                env.extend(
                    ["DISPLAY", "DBUS_SESSION_BUS_ADDRESS"]
                        .into_iter()
                        .filter_map(|name| {
                            std::env::var_os(name).map(|value| (name.into(), value))
                        }),
                );
            }
            env
        };
        let mut arguments = local_only_account_arguments(self.context.local_only);
        arguments.extend(["auth", command].map(str::to_owned));
        Spec {
            argv: process::command(&self.argv, arguments),
            cwd: self.context.directory.path().to_owned(),
            env,
            label,
        }
    }
}

/// The function a refusal of the mode names.
fn function_of(action: Action) -> &'static str {
    if action == Action::SignOut { "Claude sign-out" } else { "Claude sign-in" }
}

pub(super) async fn execute(
    id: &Identity,
    request: Request,
    events: &Event<'_>,
    deadline: Instant,
    snapshot: &mut Snapshot,
    (codes, local_only): (&Codes, LocalOnly),
) -> Result<()> {
    let gui = request.method == Some(Method::Gui);
    match request.method {
        Some(Method::Gui) => gui_platform()?,
        Some(Method::Browser | Method::Device) => {
            return Err(Failure::unsupported("Claude Code sign-in requires its terminal route.").into());
        }
        Some(Method::Terminal) if !process::native_auth_terminal() => {
            return Err(Failure::unsupported(TERMINAL_REFUSAL).into());
        }
        _ => {}
    }
    let stop = events.stop;
    let mut context = Context::new(id.action, local_only, stop, deadline).await?;
    context.refuse_early(id.action, stop, deadline).await?;
    context.include_identity = request.asks_identity();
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
            if gui {
                bound.verify_launch(stop, deadline).await?;
                let desktop = gui_desktop();
                if desktop
                    .as_ref()
                    .err()
                    .is_none_or(|error| error.code() == Some("auth_terminal_required"))
                {
                    *snapshot = initial;
                }
                desktop?;
                events.emit(Progress::Started, deadline)?;
                return bound.gui_login(events, deadline, snapshot).await;
            }
            events.emit(Progress::Started, deadline)?;
            if id.action == Action::Status {
                *snapshot = initial;
                return Ok(());
            }
            bound.verify_launch(stop, deadline).await?;
            let terminal_started = || events.emit(Progress::Terminal, deadline);
            let progress = if id.action == Action::SignIn {
                AuthProgress::Terminal(&terminal_started)
            } else {
                AuthProgress::Quiet
            };
            let directory = bound.context.directory.path();
            let function = function_of(id.action);
            let start = admit_start(local_only, function, directory, stop, deadline).await?;
            let command = bound.command(id.action, false);
            let result = if request.method == Some(Method::Code) {
                code::login((command, start), events, deadline, codes).await
            } else {
                process::run_auth_command((command, start), stop, deadline, progress).await
            };
            if matches!(&result, Err(crate::base::failure::Error::Fail(failure))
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

impl Bound<'_> {
    async fn gui_login(
        &self,
        events: &Event<'_>,
        deadline: Instant,
        snapshot: &mut Snapshot,
    ) -> Result<()> {
        let launched = std::cell::Cell::new(false);
        let execution_possible = std::cell::Cell::new(false);
        let confirmed = || {
            launched.set(true);
            events.emit(Progress::Gui, deadline)
        };
        let report_unsafe = |error| events.finish(Snapshot::default(), None, Some(error));
        let (local_only, directory) = (self.context.local_only, self.context.directory.path());
        let function = function_of(Action::SignIn);
        let gate = admit_start(local_only, function, directory, events.stop, deadline).await?;
        let result = process::run_auth_command(
            (self.command(Action::SignIn, true), gate),
            events.stop,
            deadline,
            AuthProgress::Gui {
                confirmed: &confirmed,
                execution_possible: &execution_possible,
                cleanup_unsafe: &report_unsafe,
            },
        )
        .await;
        if result.as_ref().err().and_then(crate::base::failure::Error::code)
            == Some("auth_cleanup_unsafe")
        {
            *snapshot = Snapshot::default();
            return result;
        }
        if !execution_possible.get() {
            return result;
        }
        // Verify even when the caller cancelled or the outer deadline expired:
        // the CLI may already have committed its account change.
        let (_handle, clean_stop) = process::stop_channel();
        let verify_until = Instant::now() + Duration::from_secs(3);
        let verified = self.snapshot(&clean_stop, verify_until).await;
        *snapshot = Snapshot::default();
        if process::settle_orphans(verify_until).await.is_ok()
            && let Ok(fresh) = verified
            && Instant::now() < verify_until
        {
            *snapshot = fresh;
        }
        match snapshot.status {
            Status::Ineligible => Err(Failure::new(
                "subscription_required",
                table::AUTH_MESSAGE_SUBSCRIPTION_REQUIRED,
            )
            .into()),
            Status::Unknown => Err(Failure::new(
                "auth_check_failed",
                table::AUTH_MESSAGE_AUTH_CHECK_FAILED,
            )
            .into()),
            Status::Out if launched.get() => Err(terminal_required().into()),
            Status::Out | Status::Eligible => result,
        }
    }
}

fn gui_probe_reason(error: &crate::base::failure::Error) -> &'static str {
    match error {
        crate::base::failure::Error::Fail(failure) => match failure.code {
            code @ ("unqualified_platform"
            | "cli_missing"
            | "cli_too_old"
            | "unsupported_setting") => code,
            "auth_terminal_required" => "desktop_unavailable",
            _ => "auth_check_failed",
        },
        crate::base::failure::Error::Os(error) if error.kind() == std::io::ErrorKind::NotFound => {
            "cli_missing"
        }
        _ => "auth_check_failed",
    }
}

pub(super) async fn inventory(
    sign_in: bool,
    gui_facts: bool,
    info: &mut ProviderInfo,
    (executable, local_only): (Option<&[String]>, LocalOnly),
    stop: &Stop,
    deadline: Instant,
) {
    let mut login = false;
    let mut logout = false;
    let mut detected = super::Detection::default();
    if gui_facts {
        info.gui_sign_in_reason = Some(
            gui_platform()
                .err()
                .as_ref()
                .map_or("auth_check_failed", gui_probe_reason),
        );
    }
    let outcome = async {
        let context = Context::new(Action::Status, local_only, stop, deadline).await?;
        let selected = context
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
            .await;
        if gui_facts {
            let check = async {
                gui_platform()?;
                match &selected {
                    Ok((bound, _)) if !bound.login => {
                        context
                            .select(
                                executable,
                                Action::SignIn,
                                stop,
                                deadline,
                                &mut super::Detection::default(),
                            )
                            .await?;
                    }
                    Err(error) => {
                        return Ok::<_, crate::base::failure::Error>(Some(gui_probe_reason(error)));
                    }
                    _ => {}
                }
                gui_desktop()?;
                Ok(None)
            }
            .await;
            info.gui_sign_in_reason = check.unwrap_or_else(|error| Some(gui_probe_reason(&error)));
        }
        let (bound, snapshot) = selected?;
        login = bound.login;
        logout = bound.logout;
        Ok::<_, crate::base::failure::Error>(snapshot)
    }
    .await;
    if let Ok(snapshot) = &outcome {
        info.compatible = true;
        info.plan = snapshot.plan.map(str::to_owned);
        info.auth_source = snapshot.auth_source;
        info.auth_status = snapshot.status.inventory_name();
    }
    detected.apply(info, outcome.err());
    let unavailable = info.error.as_ref().map(|error| error.message.as_str());
    info.feature_checks = Some(json!({"auth":{
        "auth_status":unavailable,
        "browser_sign_in":"Claude Code owns the browser flow from its terminal.",
        "device_sign_in":"This provider has no device sign-in route.",
        "terminal_sign_in":if !process::native_auth_terminal() { TERMINAL_REFUSAL } else { unavailable.unwrap_or(if login { "not live-verified" } else { "The CLI does not declare auth login." }) },
        "code_sign_in":unavailable.or((!login).then_some("The CLI does not declare auth login.")),
        "sign_out":unavailable.unwrap_or(if logout { "not live-verified" } else { "The CLI does not declare auth logout." }),
    }}));
}
