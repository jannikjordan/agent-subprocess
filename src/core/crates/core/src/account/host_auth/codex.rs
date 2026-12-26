//! Codex account operations over one contained App Server per exchange.

use super::{Action, Event, Identity, Method, Progress, Request, Snapshot, Status, interruption};
use crate::system::claims::{self, Store};
use crate::base::failure::{Failure, Result};
use crate::run::operation;
use crate::system::process::{self, Spec, Stop};
use crate::providers::codex_app_server::rpc::{self, Message, Received, RequestId};
use crate::providers::{Provider, codex_auth_launch, config_path};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufRead, BufReader};
use tokio::time::{Instant, sleep, timeout_at};

const BROWSER_REFUSAL: &str =
    "Codex's loopback callback on ports 1455 and 1457 can cancel another login on the same host.";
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

fn unsupported(message: &'static str) -> Failure {
    Failure::new("unsupported_setting", message)
}

fn account_method_missing() -> Failure {
    unsupported("The Codex App Server does not support the requested account method.")
}

fn logout_failed(error: &rpc::RemoteError) -> Failure {
    let message = match error.code {
        -32600
            if error.message
                == "Configured external authentication is owned by the app-server host and cannot be changed through account RPCs." =>
        {
            "Codex logout failed because the App Server host owns the configured authentication."
        }
        -32600 => "The Codex App Server rejected the logout request (JSON-RPC error -32600).",
        -32603 => {
            let detail = error.message.strip_prefix("logout failed: ").unwrap_or("");
            // Only emit fixed descriptions. Native error chains can contain credentials.
            let reason = detail.split_once(": ").map_or(detail, |(reason, _)| reason);
            match reason {
                "failed to delete auth from keyring" => {
                    "Codex logout failed to delete auth from the keyring."
                }
                "failed to delete auth from encrypted auth storage" => {
                    "Codex logout failed to delete auth from encrypted storage."
                }
                "failed to load CLI auth from keyring" => {
                    "Codex logout failed to load auth from the keyring."
                }
                "failed to load CLI auth from encrypted auth storage" => {
                    "Codex logout failed to load auth from encrypted storage."
                }
                "failed to deserialize CLI auth from file"
                | "failed to deserialize CLI auth from keyring"
                | "failed to deserialize CLI auth from encrypted auth storage" => {
                    "Codex logout failed to parse stored authentication."
                }
                "Permission denied (os error 13)" | "Operation not permitted (os error 1)" => {
                    "Codex logout was denied access to the authentication store."
                }
                _ => "The Codex App Server could not complete logout (JSON-RPC error -32603).",
            }
        }
        _ => return failed(),
    };
    Failure::new("auth_flow_failed", message)
}

pub(super) async fn execute(
    id: &Identity,
    request: Request,
    events: &Event<'_>,
    deadline: Instant,
    snapshot: &mut Snapshot,
    cancellation: &mut Option<&'static str>,
) -> Result<()> {
    if matches!(request.method, Some(Method::Terminal | Method::Gui)) {
        return Err(unsupported("This provider authentication route is unavailable.").into());
    }
    if request.method == Some(Method::Browser) {
        return Err(unsupported(BROWSER_REFUSAL).into());
    }
    let context = Context::new(id.action, events.stop, deadline).await?;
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
}

struct Bound<'a> {
    context: &'a Context,
    argv: Vec<OsString>,
}

impl Context {
    async fn new(action: Action, stop: &Stop, deadline: Instant) -> Result<Self> {
        let directory = operation::probe_directory(Provider::Codex)?;
        let mut env = process::restricted_environment();
        let configured = std::env::var_os("CODEX_HOME").filter(|path| !path.is_empty());
        let explicit_home = configured.is_some();
        let host_cwd = std::env::current_dir()?;
        if let Some(home) = configured {
            if home.to_str().is_none() {
                return Err(unsupported("CODEX_HOME must be valid Unicode.").into());
            }
            env.retain(|(name, _)| !name.eq_ignore_ascii_case("CODEX_HOME"));
            env.push(("CODEX_HOME".into(), home));
        }
        let home = Provider::Codex.store(&env, &host_cwd).ok_or_else(failed)?;
        let store = Store::new(Provider::Codex, Some(home.clone()));
        let prepare = process::bounded_fs(
            "auth-store",
            deadline,
            "The Codex credential store lookup did not finish.",
            {
                let store = store.clone();
                move || {
                    if !explicit_home
                        && action != Action::Status
                        && std::fs::symlink_metadata(&home)
                            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                    {
                        crate::system::platform::create_private_directory(&home)
                            .or_else(|error| {
                                if error.kind() == std::io::ErrorKind::AlreadyExists {
                                    Ok(())
                                } else {
                                    Err(error)
                                }
                            })
                            .map_err(|_| {
                                unsupported("The Codex credential store could not be created.")
                            })?;
                    }
                    store
                        .bind(false, !explicit_home && action == Action::Status)
                        .map_err(|_| unsupported("The Codex credential store could not be bound."))
                }
            },
        );
        process::before_stop(prepare, stop, deadline).await??;
        env.retain(|(name, _)| !name.eq_ignore_ascii_case("CODEX_HOME"));
        if let Some(home) = store.bound_path() {
            env.push(("CODEX_HOME".into(), home.as_os_str().into()));
        }
        Ok(Self {
            directory,
            store,
            env,
        })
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
        let launch = codex_auth_launch(config_path(cwd)?);
        process::CHILD_ENVIRONMENT
            .scope(
                self.env.clone(),
                super::select(
                    Provider::Codex,
                    executable,
                    cwd,
                    stop,
                    deadline,
                    detected,
                    async |mut installation, probe_deadline| {
                        installation.check(&[&launch]).await?;
                        if !installation.compatible() {
                            return Err(unsupported(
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
    executable: Option<&[String]>,
    stop: &Stop,
    deadline: Instant,
) {
    let mut snapshot = Snapshot::default();
    let mut detected = super::Detection::default();
    let outcome = async {
        let context = Context::new(Action::Status, stop, deadline).await?;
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
        "sign_out":unavailable.unwrap_or("not live-verified"),
    }}));
    info.auth_status = match snapshot.status {
        Status::Eligible => "signed_in",
        Status::Ineligible => "subscription_required",
        Status::Out => "signed_out",
        Status::Unknown => "unknown",
    };
    info.plan = snapshot.plan.map(str::to_owned);
    if info.compatible {
        info.auth_source = snapshot.auth_source;
    }
}

struct Exchange<'a> {
    action: Action,
    method: Option<Method>,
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
        spec,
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
            .map_err(|_| unsupported("The Codex App Server handshake is incompatible."))?;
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
            operation.check()?;
            if operation.action == Action::SignIn {
                ready()?;
                return connection.sign_in(&operation, snapshot, cancellation).await;
            }
            let current = probe.until(connection.snapshot()).await??;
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

struct Connection<R> {
    reader: rpc::Reader<R>,
    writer: rpc::Writer,
    early: VecDeque<(String, Completion)>,
}

enum ReplyFor {
    Login(Method),
    Logout,
    Other,
}

impl<R: AsyncBufRead + Unpin> Connection<R> {
    async fn receive(&mut self) -> Result<Message> {
        loop {
            match rpc::receive(&mut self.reader, &mut self.writer, &[])
                .await
                .map_err(|_| failed())?
            {
                Some(Received::Message(frame)) => return Ok(frame),
                Some(Received::UnsupportedRequest { .. }) => {}
                None => return Err(failed().into()),
            }
        }
    }

    async fn reply(&mut self, expected: &RequestId, request: ReplyFor) -> Result<Value> {
        let login = match request {
            ReplyFor::Login(method) => Some(method),
            _ => None,
        };
        let mut account_updated = false;
        loop {
            match self.receive().await? {
                Message::Response { id, result } if &id == expected => return Ok(result),
                Message::Error { id, error } if &id == expected => {
                    let failure = if error.code == -32601 {
                        if !account_updated
                            && (matches!(request, ReplyFor::Logout)
                                || (login.is_some() && self.early.is_empty()))
                        {
                            Failure::new("auth_method_missing", account_method_missing().message)
                        } else {
                            account_method_missing()
                        }
                    } else if matches!(request, ReplyFor::Logout) {
                        logout_failed(&error)
                    } else if login == Some(Method::Device)
                        && error.code == -32600
                        && error
                            .message
                            .to_ascii_lowercase()
                            .contains("device code login is not enabled")
                    {
                        Failure::new(
                            "auth_device_disabled",
                            "Enable device code authorization for Codex in ChatGPT Settings > Security.",
                        )
                    } else if login == Some(Method::Browser)
                        && error.code == -32603
                        && error.message
                            == "failed to start login server: Port 127.0.0.1:1457 is already in use"
                    {
                        Failure::new(
                            "auth_port_conflict",
                            "Codex's browser callback port is in use.",
                        )
                    } else {
                        failed()
                    };
                    return Err(failure.into());
                }
                Message::Notification { method, .. } if method == "account/updated" => {
                    account_updated = true;
                }
                Message::Notification { method, params } if login.is_some() => {
                    if let Some((id, success)) = completed(&method, params.as_ref()) {
                        if self.early.len() == EARLY_LIMIT {
                            return Err(failed().into());
                        }
                        self.early.push_back((id.to_owned(), success));
                    }
                }
                Message::Response { .. } | Message::Error { .. } => return Err(failed().into()),
                _ => {}
            }
        }
    }

    async fn snapshot(&mut self) -> Result<Snapshot> {
        let id = self
            .writer
            .request("account/read", json!({"refreshToken":false}))
            .map_err(|_| failed())?;
        let data = self.reply(&id, ReplyFor::Other).await?;
        parse_snapshot(&data).ok_or_else(|| failed().into())
    }

    async fn sign_out(&mut self, op: &Exchange<'_>, snapshot: &mut Snapshot) -> Result<()> {
        op.check()?;
        let id = self
            .writer
            .request_without_params("account/logout")
            .map_err(|_| failed())?;
        let reply = op.until(self.reply(&id, ReplyFor::Logout)).await??;
        if !reply.as_object().is_some_and(Map::is_empty) {
            return Err(failed().into());
        }

        // Confirm the account even if its status lags the logout reply.
        let verify = async {
            loop {
                let current = self.snapshot().await?;
                if current.status == Status::Out {
                    *snapshot = current;
                    return Ok(());
                }
                sleep(LOGOUT_POLL_INTERVAL).await;
            }
        };
        op.until(timeout_at(Instant::now() + SNAPSHOT_GRACE, verify))
            .await?
            .map_err(|_| failed())?
    }

    async fn sign_in(
        &mut self,
        op: &Exchange<'_>,
        snapshot: &mut Snapshot,
        cancellation: &mut Option<&'static str>,
    ) -> Result<()> {
        let method = op.method.ok_or_else(failed)?;
        let variant = match method {
            Method::Browser => "chatgpt",
            Method::Device => "chatgptDeviceCode",
            Method::Terminal | Method::Gui => return Err(failed().into()),
        };
        op.check()?;
        let request = self
            .writer
            .request("account/login/start", json!({"type":variant}))
            .map_err(|_| failed())?;
        let mut login = None;
        let mut settled = false;
        let result = async {
            let response = op
                .until(self.reply(&request, ReplyFor::Login(method)))
                .await??;
            login = login_id(response.get("loginId")).map(str::to_owned);
            let id = login.as_deref().ok_or_else(failed)?;
            if response["type"] != variant {
                return Err(failed().into());
            }
            let progress = challenge(method, &response).ok_or_else(failed)?;
            op.check()?;
            (op.emit)(progress)?;
            let completion = op.until(self.completion(id)).await??;
            match completion {
                Completion::Success => {}
                Completion::Superseded => {
                    settled = true;
                    return Err(Failure::new(
                        "auth_superseded",
                        "The Codex account changed before sign-in completed.",
                    )
                    .into());
                }
                Completion::Failed => {
                    settled = true;
                    return Err(failed().into());
                }
                Completion::Invalid => return Err(failed().into()),
            }
            *snapshot = op.until(self.snapshot()).await??;
            settled = true;
            if snapshot.status != Status::Eligible {
                return Err(Failure::new(
                    "auth_flow_failed",
                    "Codex did not verify an eligible ChatGPT account after sign-in.",
                )
                .into());
            }
            Ok(())
        }
        .await;
        if result.is_err()
            && !settled
            && (login.is_some() || op.stop.is_set() || Instant::now() >= op.deadline)
        {
            let budget = Instant::now() + CANCEL_GRACE;
            if login.is_none() {
                let late = (Instant::now() + Duration::from_secs(1)).min(budget);
                if let Ok(Ok(response)) =
                    timeout_at(late, self.reply(&request, ReplyFor::Login(method))).await
                {
                    login = login_id(response.get("loginId")).map(str::to_owned);
                }
            }
            *cancellation = Some(match login {
                Some(id) => timeout_at(budget, self.cancel(&id))
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or("missing_acknowledgment"),
                None => "missing_attempt",
            });
        }
        result
    }

    async fn completion(&mut self, expected: &str) -> Result<Completion> {
        if let Some((_, completion)) = self.early.drain(..).find(|(id, _)| id == expected) {
            return Ok(completion);
        }
        loop {
            if let Message::Notification { method, params } = self.receive().await?
                && let Some((id, completion)) = completed(&method, params.as_ref())
                && id == expected
            {
                return Ok(completion);
            }
        }
    }

    async fn cancel(&mut self, login: &str) -> Option<&'static str> {
        let id = self
            .writer
            .request("account/login/cancel", json!({"loginId":login}))
            .ok()?;
        let reply = self.reply(&id, ReplyFor::Other).await.ok()?;
        if reply.as_object()?.len() != 1 {
            return None;
        }
        match reply["status"].as_str()? {
            "canceled" => Some("accepted"),
            "notFound" => Some("missing_attempt"),
            _ => None,
        }
    }
}

fn login_id(value: Option<&Value>) -> Option<&str> {
    let value = value?.as_str()?;
    crate::providers::is_session_id(value).then_some(value)
}

enum Completion {
    Success,
    Failed,
    Superseded,
    Invalid,
}

fn completed<'a>(method: &str, params: Option<&'a Value>) -> Option<(&'a str, Completion)> {
    if method != "account/login/completed" {
        return None;
    }
    let params = params?;
    let id = login_id(params.get("loginId"))?;
    let completion = match params["success"].as_bool() {
        Some(true) => Completion::Success,
        Some(false) if params["error"] == "account changed before sign-in completed" => {
            Completion::Superseded
        }
        Some(false) => Completion::Failed,
        None => Completion::Invalid,
    };
    Some((id, completion))
}

fn challenge(method: Method, answer: &Value) -> Option<Progress> {
    match method {
        Method::Browser => {
            let url = answer["authUrl"].as_str()?;
            browser_url(url).then(|| Progress::Browser(url.into()))
        }
        Method::Device => {
            let url = answer["verificationUrl"].as_str()?;
            let code = answer["userCode"].as_str()?;
            (url == "https://auth.openai.com/codex/device"
                && (4..=32).contains(&code.len())
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
            .then(|| Progress::Device(url.into(), code.into()))
        }
        Method::Terminal | Method::Gui => None,
    }
}

fn browser_url(value: &str) -> bool {
    if value.len() > 4096
        || value
            .bytes()
            .any(|byte| !byte.is_ascii_graphic() || b"#\\".contains(&byte))
    {
        return false;
    }
    let Some(query) = value.strip_prefix("https://auth.openai.com/oauth/authorize?") else {
        return false;
    };
    let mut keys = std::collections::HashSet::new();
    let mut redirect = false;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || !keys.insert(key)
            || !valid_query_value(value)
        {
            return false;
        }
        if key == "redirect_uri" {
            redirect = matches!(
                value.replace("%3a", "%3A").replace("%2f", "%2F").as_str(),
                "http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback"
                    | "http%3A%2F%2F127.0.0.1%3A1457%2Fauth%2Fcallback"
            );
        }
    }
    redirect
}

fn valid_query_value(value: &str) -> bool {
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'%' => {
                let decoded = bytes
                    .next()
                    .and_then(|byte| char::from(byte).to_digit(16))
                    .zip(bytes.next().and_then(|byte| char::from(byte).to_digit(16)))
                    .map(|(high, low)| high * 16 + low);
                if !decoded.is_some_and(|byte| {
                    (32..127).contains(&byte) && !b"%#\\".contains(&(byte as u8))
                }) {
                    return false;
                }
            }
            byte if byte.is_ascii_alphanumeric() || b"-._~+".contains(&byte) => {}
            _ => return false,
        }
    }
    true
}

fn parse_snapshot(data: &Value) -> Option<Snapshot> {
    use crate::account::auth::AuthSource;
    let required = data["requiresOpenaiAuth"].as_bool()?;
    let account = data.get("account")?;
    let status = match (required, account.is_null()) {
        (true, true) => Status::Out,
        (false, true) => Status::Unknown,
        (false, false) => return None,
        (true, false) => match account["type"].as_str()? {
            "apiKey" | "amazonBedrock" | "gcp" => Status::Ineligible,
            "chatgpt" => {
                let plan = account["planType"].as_str()?;
                if !(1..=64).contains(&plan.len())
                    || !plan.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                    })
                {
                    return None;
                }
                let public_plan = crate::account::auth::public_codex_plan(plan);
                let status = if crate::account::auth::codex_account_plan(data.as_object()?).is_ok() {
                    Status::Eligible
                } else {
                    Status::Ineligible
                };
                return Some(Snapshot {
                    auth_source: (status == Status::Eligible).then_some(AuthSource::Subscription),
                    status,
                    plan: public_plan,
                });
            }
            _ => return None,
        },
    };
    Some(Snapshot {
        status,
        plan: None,
        auth_source: crate::account::auth::codex_api_key(data.as_object()?).then_some(AuthSource::ApiKey),
    })
}

#[cfg(test)]
mod tests;
