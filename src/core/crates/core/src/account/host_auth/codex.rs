//! Codex account operations over one contained App Server per exchange.

use crate::system::policy::LocalOnly;
use crate::account::local_only::codex_start;
use super::{Action, Event, Identity, Method, Progress, Request, Snapshot, Status, interruption};
use crate::system::claims::{self, Store};
use crate::base::failure::{Failure, Result};
use crate::rules::run_rules::table;
use crate::run::operation;
use crate::system::process::{self, Spec, Stop};
use crate::providers::codex_app_server::rpc;
use crate::providers::{Provider, codex_auth_launch, config_path};
use serde_json::json;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;
use tokio::io::BufReader;
use tokio::time::Instant;

mod connection;
use connection::Connection;

const BROWSER_REFUSAL: &str = table::AUTH_MESSAGE_BROWSER_SIGN_IN;
const CANCEL_GRACE: Duration = Duration::from_secs(2);
const SNAPSHOT_GRACE: Duration = Duration::from_secs(3);
const LOGOUT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const EARLY_LIMIT: usize = 16;
const AUTH_FRAME_BYTES: usize = 64 * 1024;

fn failed() -> Failure {
    Failure::new(
        "auth_flow_failed",
        "Codex could not verify the authentication operation. Check the CLI and try again.",
    )
}

fn account_method_missing() -> Failure {
    Failure::unsupported("The Codex App Server does not support the requested account method.")
}

pub(super) async fn execute(
    id: &Identity,
    request: Request,
    events: &Event<'_>,
    deadline: Instant,
    snapshot: &mut Snapshot,
    (cancellation, local_only): (&mut Option<&'static str>, LocalOnly),
) -> Result<()> {
    if matches!(request.method, Some(Method::Terminal | Method::Gui | Method::Code)) {
        return Err(Failure::unsupported("This provider authentication route is unavailable.").into());
    }
    if request.method == Some(Method::Browser) {
        return Err(Failure::unsupported(BROWSER_REFUSAL).into());
    }
    let context = Context::new(id.action, local_only, events.stop, deadline).await?;
    let _locks = if id.action != Action::Status {
        Some(claims::auth_mutation(&context.store, events.stop, deadline).await?)
    } else {
        None
    };
    let started = std::cell::Cell::new(false);
    let emit_started = || {
        if started.replace(true) {
            return Ok(());
        }
        events.emit(Progress::Started, deadline)
    };
    context
        .select(
            request.executable.as_deref(),
            events.stop,
            deadline,
            &mut super::Detection::default(),
            async |bound, probe_deadline| {
                operate(
                    &bound,
                    Exchange {
                        action: id.action,
                        method: request.method,
                        include_identity: request.asks_identity(),
                        deadline,
                        stop: events.stop,
                        emit: &|progress| events.emit(progress, deadline),
                    },
                    probe_deadline,
                    &emit_started,
                    request.executable.is_none(),
                    snapshot,
                    cancellation,
                )
                .await
            },
        )
        .await?
}

async fn operate(
    bound: &Bound<'_>,
    operation: Exchange<'_>,
    probe_deadline: Instant,
    started: &dyn Fn() -> Result<()>,
    allow_fallback: bool,
    snapshot: &mut Snapshot,
    cancellation: &mut Option<&'static str>,
) -> Result<Result<()>> {
    let committed = std::cell::Cell::new(false);
    let ready = || {
        committed.set(true);
        started()
    };
    let Exchange {
        action,
        deadline,
        stop,
        ..
    } = operation;
    let result = exchange(
        bound,
        operation,
        snapshot,
        cancellation,
        probe_deadline,
        &ready,
    )
    .await;
    // A matching rejection of the initial mutation request proves it did not run.
    let result = if matches!(&result, Err(error) if error.code() == Some("auth_method_missing")) {
        let failure = account_method_missing();
        if allow_fallback && !stop.is_set() && Instant::now() < deadline {
            return Err(failure.into());
        }
        Err(failure.into())
    } else {
        result
    };
    if !committed.get() {
        return result.map(Ok);
    }
    // A qualified exchange can already have mutated the store. Its result
    // must stop discovery even when the provider or subsequent cleanup fails.
    Ok(async {
        let recover = match action {
            Action::SignIn => cancellation.is_some() || result.is_err(),
            Action::SignOut => result.is_err() && !stop.is_set() && Instant::now() < deadline,
            Action::Status => false,
        };
        let mut cleanup_deadline = deadline;
        if recover {
            process::settle_orphans(deadline).await?;
            let clean_stop;
            let recovery = match action {
                Action::SignIn => {
                    // A device login can complete while its cancellation is in flight.
                    clean_stop = process::stop_channel();
                    cleanup_deadline = Instant::now() + SNAPSHOT_GRACE;
                    Some((&clean_stop.1, cleanup_deadline))
                }
                Action::SignOut if !stop.is_set() && Instant::now() < deadline => {
                    Some((stop, (Instant::now() + SNAPSHOT_GRACE).min(deadline)))
                }
                _ => None,
            };
            if let Some((stop, deadline)) = recovery {
                let _ = exchange(
                    bound,
                    Exchange {
                        action: Action::Status,
                        method: None,
                        include_identity: false,
                        deadline,
                        stop,
                        emit: &|_| Ok(()),
                    },
                    snapshot,
                    &mut None,
                    deadline,
                    &|| Ok(()),
                )
                .await;
            }
        }
        let cleanup = process::settle_orphans(cleanup_deadline).await;
        result.and(cleanup.map_err(Into::into))
    }
    .await)
}

struct Context {
    directory: crate::system::platform::TemporaryDirectory,
    store: Store,
    env: Vec<(OsString, OsString)>,
    /// The decision every process of this operation starts under.
    local_only: LocalOnly,
}

struct Bound<'a> {
    context: &'a Context,
    argv: Vec<OsString>,
}

impl Context {
    async fn new(action: Action, local_only: LocalOnly, stop: &Stop, deadline: Instant) -> Result<Self> {
        let directory = operation::probe_directory(Provider::Codex)?;
        let mut env = process::restricted_environment();
        let configured = std::env::var_os("CODEX_HOME").filter(|path| !path.is_empty());
        let explicit_home = configured.is_some();
        let host_cwd = std::env::current_dir()?;
        if let Some(home) = configured {
            crate::account::folder::require_unicode(Provider::Codex, &home)?;
            env.retain(|(name, _)| !name.eq_ignore_ascii_case("CODEX_HOME"));
            env.push(("CODEX_HOME".into(), home));
        }
        crate::providers::restrict_environment(&mut env, Provider::Codex, local_only);
        let home = Provider::Codex.store(&env, &host_cwd).ok_or_else(failed)?;
        let store = Store::new(Provider::Codex, Some(home.clone()));
        let prepare = process::bounded_fs(
            "auth-store",
            deadline,
            "The Codex credential store lookup did not finish.",
            {
                let store = store.clone();
                move || {
                    if !explicit_home && action != Action::Status {
                        super::create_missing_home(&home).map_err(|_| {
                            Failure::unsupported("The Codex credential store could not be created.")
                        })?;
                    }
                    store
                        .bind(false, !explicit_home && action == Action::Status)
                        .map_err(|_| crate::account::folder::unbound(Provider::Codex))
                }
            },
        );
        process::before_stop(prepare, stop, deadline).await??;
        env.retain(|(name, _)| !name.eq_ignore_ascii_case("CODEX_HOME"));
        if let Some(home) = store.bound_path() {
            env.push(("CODEX_HOME".into(), home.as_os_str().into()));
        }
        Ok(Self { directory, store, env, local_only })
    }

    async fn select<T>(
        &self,
        executable: Option<&[String]>,
        stop: &Stop,
        deadline: Instant,
        detected: &mut super::Detection,
        mut use_candidate: impl AsyncFnMut(Bound<'_>, Instant) -> Result<T>,
    ) -> Result<T> {
        let cwd = self.directory.path();
        let mut launch = codex_auth_launch(config_path(cwd)?);
        crate::providers::restrict_codex_launch(&mut launch, self.local_only);
        process::CHILD_ENVIRONMENT
            .scope(
                self.env.clone(),
                super::select(
                    Provider::Codex,
                    executable,
                    cwd,
                    stop,
                    deadline,
                    (detected, self.local_only, "host authentication"),
                    async |mut installation, probe_deadline| {
                        installation.check(&[&launch]).await?;
                        if !installation.compatible() {
                            return Err(Failure::unsupported(
                                "The Codex App Server command is incompatible.",
                            )
                            .into());
                        }
                        let bound = Bound {
                            context: self,
                            argv: process::command(&installation.argv, launch.argv().cloned()),
                        };
                        use_candidate(bound, probe_deadline).await
                    },
                ),
            )
            .await
    }
}

/// Discover auth on the same candidate and read-only route the operation uses.
pub(crate) async fn inventory(
    info: &mut operation::ProviderInfo,
    (executable, local_only): (Option<&[String]>, LocalOnly),
    stop: &Stop,
    deadline: Instant,
) {
    let mut snapshot = Snapshot::default();
    let mut detected = super::Detection::default();
    let outcome = async {
        let context = Context::new(Action::Status, local_only, stop, deadline).await?;
        context
            .select(
                executable,
                stop,
                deadline,
                &mut detected,
                async |bound, deadline| {
                    exchange(
                        &bound,
                        Exchange {
                            action: Action::Status,
                            method: None,
                            include_identity: false,
                            deadline,
                            stop,
                            emit: &|_| Ok(()),
                        },
                        &mut snapshot,
                        &mut None,
                        deadline,
                        &|| Ok(()),
                    )
                    .await
                },
            )
            .await
    }
    .await;
    detected.apply(info, outcome.err());
    info.compatible = info.error.is_none();
    let unavailable = info.error.as_ref().map(|error| error.message.as_str());
    info.feature_checks = Some(json!({"auth":{
        "auth_status":unavailable,
        "browser_sign_in":BROWSER_REFUSAL,
        "device_sign_in":unavailable.unwrap_or("not live-verified"),
        "terminal_sign_in":"This provider has no terminal sign-in route.",
        "code_sign_in":"This provider has no code sign-in route.",
        "sign_out":unavailable.unwrap_or("not live-verified"),
    }}));
    info.auth_status = snapshot.status.inventory_name();
    info.plan = snapshot.plan.map(str::to_owned);
    if info.compatible {
        info.auth_source = snapshot.auth_source;
    }
}

struct Exchange<'a> {
    action: Action,
    method: Option<Method>,
    /// Whether a status was asked for the account address.
    include_identity: bool,
    deadline: Instant,
    stop: &'a Stop,
    emit: &'a dyn Fn(Progress) -> Result<()>,
}

async fn exchange(
    bound: &Bound<'_>,
    operation: Exchange<'_>,
    snapshot: &mut Snapshot,
    cancellation: &mut Option<&'static str>,
    probe_deadline: Instant,
    ready: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let spec = Spec {
        argv: bound.argv.clone(),
        cwd: bound.context.directory.path().to_owned(),
        env: bound.context.env.clone(),
        label: "host-auth",
    };
    let probe = Exchange {
        deadline: probe_deadline,
        ..operation
    };
    let store = bound.context.store.clone();
    probe
        .verify_store("auth-verify-launch", move || store.verify_launch_path())
        .await?;
    process::with_auth_child(
        (spec, codex_start(bound.context.local_only)),
        operation.stop,
        probe_deadline,
        |input, output| async move {
            let (reader, writer, initialized) = process::before_stop(
                rpc::initialize(
                    rpc::Reader::with_limit(BufReader::new(output), AUTH_FRAME_BYTES),
                    rpc::Writer::new(input),
                    probe_deadline,
                    false,
                    |_| {},
                ),
                operation.stop,
                probe_deadline,
            )
            .await?
            .map_err(|_| Failure::unsupported("The Codex App Server handshake is incompatible."))?;
            let store = bound.context.store.clone();
            probe
                .verify_store("auth-verify-reported", move || {
                    store.verify_reported(Path::new(&initialized.codex_home))
                })
                .await?;
            let mut connection = Connection {
                reader,
                writer,
                early: VecDeque::new(),
            };
            if bound.context.local_only != LocalOnly::Off {
                probe.until(connection.require_unmanaged()).await??;
            }
            operation.check()?;
            if operation.action == Action::SignIn {
                ready()?;
                return connection.sign_in(&operation, snapshot, cancellation).await;
            }
            let current = probe.until(connection.snapshot(operation.include_identity)).await??;
            ready()?;
            if operation.action == Action::SignOut && current.status != Status::Out {
                return connection.sign_out(&operation, snapshot).await;
            }
            *snapshot = current;
            Ok(())
        },
    )
    .await
}

impl Exchange<'_> {
    async fn verify_store(
        &self,
        stage: &'static str,
        verify: impl FnOnce() -> std::result::Result<(), Failure> + Send + 'static,
    ) -> Result<()> {
        self.until(process::bounded_fs(
            stage,
            self.deadline,
            "The Codex credential store could not be verified.",
            verify,
        ))
        .await?
    }

    fn check(&self) -> Result<()> {
        if self.stop.is_set() {
            return Err(interruption(self.stop).into());
        }
        process::check_deadline(self.deadline).map_err(Into::into)
    }

    async fn until<T>(&self, future: impl std::future::Future<Output = T>) -> Result<T> {
        tokio::select! {
            biased;
            () = self.stop.wait() => Err(interruption(self.stop).into()),
            () = tokio::time::sleep_until(self.deadline) => Err(Failure::timeout().into()),
            value = future => Ok(value),
        }
    }
}

#[cfg(test)]
mod tests;
