use super::{Sandbox, ThreadSettings, launch, rpc, trust};
use crate::claims::Store;
use crate::failure::{Error, Failure, Result};
use crate::operation::{check_executable, check_platform, find_installation};
use crate::process::{self, ChildInput, ChildOutput, Spec, Stop, StopReason};
use crate::protocol::ModelSelection;
use crate::providers::{Provider, is_session_id, missing_session_failure};
use crate::session::{
    Adapter, CONTROL_QUEUE, CONTROL_TIMEOUT, Control, OpenSession, ProviderEvent, ProviderEvents,
    Transport,
};
use rpc::{ExchangeError, Message, Received, RemoteError, RequestId};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::io::BufReader;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

pub(super) struct AppServer {
    argv: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
    store: Store,
}

pub(crate) async fn prepare(
    request: &OpenSession,
    stop: &Stop,
    startup: Instant,
) -> std::result::Result<impl Adapter + use<>, Failure> {
    let launch = launch();
    let platform = check_platform()?;
    let executable = request.executable.as_deref();
    check_executable(executable)?;
    let installation = find_installation(
        Provider::Codex,
        platform,
        executable,
        &[&launch],
        Path::new(&request.cwd),
        stop,
        startup,
    )
    .await
    .map_err(Error::into_failure)?;
    if let Some(problem) = installation.problem {
        return Err(Failure::new("unsupported_setting", problem));
    }
    let environment = request.environment.clone();
    let store = Store::new(
        Provider::Codex,
        Provider::Codex.store(&environment, Path::new(&request.cwd)),
    );
    let resume = request.resume.is_some();
    let implicit_home = !environment.iter().any(|(key, value)| {
        key == "CODEX_HOME" && value.to_str().is_some_and(|path| !path.is_empty())
    });
    let binding = tokio::task::spawn_blocking(move || {
        store.bind(resume, !resume && implicit_home)?;
        Ok::<_, Failure>(store)
    });
    let store = process::before_stop(binding, stop, startup)
        .await?
        .map_err(|_| {
            Failure::new(
                "core_error",
                "The Codex session store lookup could not finish.",
            )
        })??;
    Ok(AppServer {
        argv: process::command(&installation.argv, launch.argv()),
        environment,
        store,
    })
}

struct NativeSession {
    cwd: PathBuf,
    selection: ModelSelection,
    reopened: bool,
    trust_workspace: bool,
    mode: String,
    resume: Option<String>,
}

enum Next {
    Close,
    Reopen {
        mode: String,
        deadline: Instant,
        thread: String,
    },
}

impl Adapter for AppServer {
    fn store(&self, _provider: Provider, _cwd: &Path) -> Store {
        self.store.clone()
    }

    fn start(
        self: Box<Self>,
        request: &OpenSession,
        events: ProviderEvents,
        startup: Instant,
    ) -> Transport {
        let (control, mut controls) = mpsc::channel(CONTROL_QUEUE);
        let (shutdown, stop) = process::stop_channel();
        let requested = NativeSession {
            cwd: PathBuf::from(&request.cwd),
            selection: request.selection.clone(),
            reopened: false,
            trust_workspace: request.trust_workspace,
            mode: request.mode.clone(),
            resume: request.resume.clone(),
        };
        let worker = tokio::spawn(async move {
            if let Err(error) = self
                .run(requested, startup, &mut controls, &events, &stop)
                .await
                && !stop.is_set()
                && events
                    .send(ProviderEvent::Failed(error.into_failure()))
                    .await
                    .is_ok()
            {
                // Keep the control channel alive until the driver consumes the
                // failure and enters its normal drain.
                loop {
                    tokio::select! {
                        () = stop.wait() => break,
                        command = controls.recv() => {
                            if matches!(command, Some(Control::Close) | None) {
                                let _ = events.close_input(|| {}).await;
                                break;
                            }
                        }
                    }
                }
            }
        });
        Transport::managed(control, async move {
            shutdown.request(StopReason::Cancel);
            let _ = worker.await;
        })
    }
}

impl AppServer {
    async fn run(
        &self,
        mut request: NativeSession,
        mut startup: Instant,
        controls: &mut mpsc::Receiver<Control>,
        events: &ProviderEvents,
        stop: &Stop,
    ) -> Result<()> {
        loop {
            let store = self.store.clone();
            tokio::select! {
                biased;
                command = controls.recv() => {
                    if !matches!(command, Some(Control::Close) | None) {
                        return Err(unexpected_control().into());
                    }
                    events.close_input(|| {}).await?;
                    return Ok(());
                }
                () = stop.wait() => return Ok(()),
                result = bounded_fs("store-spawn", startup, move || store.verify()) => result?,
            }
            let mut env = self.environment.clone();
            env.retain(|(key, _)| key != "CODEX_HOME");
            if let Some(home) = self.store.bound_path() {
                env.push(("CODEX_HOME".into(), super::config_path(home)?.into()));
            }
            let spec = Spec {
                argv: self.argv.clone(),
                env,
                cwd: request.cwd.clone(),
                label: "session",
            };
            let context = &mut request;
            let controls = &mut *controls;
            match process::with_session_child(spec, stop, startup, |stdin, stdout| async move {
                let opened = Connection::open(stdin, stdout, context, self, startup);
                let connection = tokio::select! {
                    biased;
                    control = controls.recv() => return match control {
                        Some(Control::Close) | None => Ok(Next::Close),
                        _ => Err(unexpected_control().into()),
                    },
                    result = opened => result?,
                };
                // Empty threads may lack a rollout, and null effort cannot be pinned.
                let mode_changes_after = context
                    .selection
                    .effort
                    .as_ref()
                    .map(|_| u64::from(context.resume.is_none()));
                events
                    .send(ProviderEvent::Ready(
                        connection.report(context),
                        mode_changes_after,
                    ))
                    .await?;
                connection.drive(controls, events, &self.store).await
            })
            .await?
            {
                Next::Close => {
                    events.close_input(|| {}).await?;
                    return Ok(());
                }
                Next::Reopen {
                    mode,
                    deadline,
                    thread,
                } => {
                    request.mode = mode;
                    request.resume = Some(thread);
                    request.reopened = true;
                    startup = deadline;
                }
            }
        }
    }
}

struct Connection {
    reader: rpc::Reader<BufReader<ChildOutput>>,
    writer: rpc::Writer,
    home: PathBuf,
    thread: String,
    model: Value,
    title: Value,
}

impl Connection {
    async fn open(
        stdin: ChildInput,
        stdout: ChildOutput,
        request: &mut NativeSession,
        server: &AppServer,
        startup: Instant,
    ) -> Result<Self> {
        let reader = rpc::Reader::new(BufReader::new(stdout));
        let writer = rpc::Writer::new(stdin);
        let (reader, writer, initialize) = rpc::initialize(reader, writer, startup, |_| {})
            .await
            .map_err(|error| {
            if matches!(error, ExchangeError::Timeout) && Instant::now() < startup {
                control_timeout()
            } else {
                exchange_failure(error)
            }
        })?;
        let mut connection = Self {
            reader,
            writer,
            home: initialize.codex_home.into(),
            thread: String::new(),
            model: Value::Null,
            title: Value::Null,
        };
        Self::verify_store(&connection.home, &server.store, "store-initialize", startup).await?;
        let requirements = connection
            .call("configRequirements/read", Value::Null, startup, None)
            .await?;
        let sqlite_home = connection.check_trust(request, server, startup).await?;
        let launch_home = server
            .store
            .bound_path()
            .expect("verified Codex home")
            .to_owned();
        let cwd = request.cwd.clone();
        let environment = server.environment.clone();
        bounded_fs("sqlite-home", startup, move || {
            super::store::verify_sqlite_home(
                &requirements,
                &sqlite_home,
                &environment,
                &cwd,
                &launch_home,
            )
        })
        .await?;

        let sandbox = if request.mode == "plan" {
            Sandbox::ReadOnly
        } else {
            Sandbox::WorkspaceWrite
        };
        let settings = ThreadSettings::new(&request.cwd, sandbox, request.resume.as_deref())?;
        let (method, mut params) = settings.request(
            request.selection.model.as_deref(),
            request.selection.effort.as_deref(),
        );
        let guarded_start = request.resume.is_none() && !request.trust_workspace;
        if guarded_start {
            // Codex uses the process directory when cwd is omitted. Its native
            // auto-trust branch requires an explicit request cwd.
            // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/request_processors/thread_processor.rs#L1440-L1477
            params.as_object_mut().expect("thread params").remove("cwd");
        }
        Self::verify_store(&connection.home, &server.store, "store-open", startup).await?;
        let opened = connection
            .call(method, params, startup, request.resume.as_deref())
            .await?;
        settings
            .attest(&opened)
            .map_err(super::AttestationRefusal::failure)?;
        if guarded_start {
            connection.check_trust(request, server, startup).await?;
        }
        process::check_deadline(startup)?;
        let thread = opened["thread"]["id"]
            .as_str()
            .filter(|id| {
                is_session_id(id) && request.resume.as_deref().is_none_or(|resume| id == &resume)
            })
            .ok_or_else(|| Failure::protocol("Codex returned an invalid session ID."))?;
        connection.thread = thread.to_owned();
        let effective = ModelSelection {
            model: opened["model"].as_str().map(str::to_owned),
            effort: opened["reasoningEffort"].as_str().map(str::to_owned),
        };
        if effective.model.as_deref().is_none_or(str::is_empty) {
            return Err(Failure::protocol("Codex returned an invalid effective model.").into());
        }
        if request.reopened && request.selection != effective {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex changed the model or effort during reopen.",
            )
            .into());
        }
        connection.model = json!(effective.model);
        request.selection = effective;
        connection.title = string_value(&opened["thread"]["name"]);
        Ok(connection)
    }

    async fn verify_store(
        home: &Path,
        store: &Store,
        stage: &'static str,
        until: Instant,
    ) -> Result<()> {
        let home = home.to_owned();
        let store = store.clone();
        bounded_fs(stage, until, move || store.verify_reported(&home)).await
    }

    async fn check_trust(
        &mut self,
        request: &NativeSession,
        server: &AppServer,
        startup: Instant,
    ) -> Result<Value> {
        let (method, params) = trust::config_read(&request.cwd)?;
        let config = self.call(method, params, startup, None).await?;
        let sqlite_home = config["config"]["sqlite_home"].clone();
        let cwd = request.cwd.clone();
        let environment = server.environment.clone();
        let decision = bounded_fs("trust", startup, move || {
            trust::resolve(&config, &cwd, &environment).map_err(|error| match error {
                trust::TrustReadError::InvalidConfig => {
                    Failure::protocol("Codex returned invalid workspace trust settings.")
                }
                trust::TrustReadError::InspectRoot(error)
                    if error.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    Failure::new(
                        "permission_denied",
                        "The core could not inspect the Codex workspace.",
                    )
                }
                _ => Failure::new(
                    "core_error",
                    "The core could not determine Codex workspace trust.",
                ),
            })
        })
        .await?;
        decision.authorize(request.trust_workspace).map_err(|_| {
            Failure::new("unsupported_setting", "Codex workspace trust is required.")
                .with_reason("workspace_untrusted")
        })?;
        Ok(sqlite_home)
    }

    fn report(&self, request: &NativeSession) -> Value {
        json!({
            "native_session_id": self.thread, "state": "attested",
            "approval_mode": request.mode, "model": self.model, "cwd": request.cwd,
            "title": self.title, "title_source": if self.title.is_null() { "unknown" } else { "provider" },
        })
    }

    async fn call(
        &mut self,
        method: &str,
        params: Value,
        startup: Instant,
        resume: Option<&str>,
    ) -> Result<Value> {
        process::check_deadline(startup)?;
        let deadline = startup.min(Instant::now() + CONTROL_TIMEOUT);
        let pending = self.request(method, params)?;
        timeout_at(deadline, async {
            loop {
                match self.receive().await? {
                    Received::Message(Message::Response { id, result }) if id == pending => {
                        return Ok(result);
                    }
                    Received::Message(Message::Error { id, error }) if id == pending => {
                        return Err(remote_failure(&error, resume).into());
                    }
                    Received::Message(Message::Notification { .. })
                    | Received::UnsupportedRequest { .. } => {}
                    _ => return Err(unexpected_response().into()),
                }
            }
        })
        .await
        .map_err(|_| {
            if deadline == startup {
                exchange_failure(ExchangeError::Timeout)
            } else {
                control_timeout()
            }
        })?
    }

    fn request(&mut self, method: &str, params: Value) -> Result<RequestId> {
        self.writer
            .request(method, params)
            .map_err(|error| exchange_failure(ExchangeError::Write(error)).into())
    }

    async fn receive(&mut self) -> Result<Received> {
        // All server requests use the transport's refusal path until I3b
        // connects the typed approval handlers.
        rpc::receive(&mut self.reader, &mut self.writer, &[])
            .await
            .and_then(|frame| frame.ok_or(ExchangeError::Eof))
            .map_err(|error| exchange_failure(error).into())
    }

    async fn drive(
        mut self,
        controls: &mut mpsc::Receiver<Control>,
        events: &ProviderEvents,
        store: &Store,
    ) -> Result<Next> {
        let mut turn: Option<Turn> = None;
        loop {
            let start_by = turn.as_ref().and_then(|turn| turn.start_by);
            tokio::select! {
                () = tokio::time::sleep_until(start_by.unwrap_or_else(Instant::now)), if start_by.is_some() => {
                    return Err(control_timeout().into());
                }
                control = controls.recv() => match control {
                    Some(Control::SetMode { mode, deadline }) if turn.is_none() => {
                        return Ok(Next::Reopen { mode, deadline, thread: self.thread });
                    }
                    Some(Control::Send { turn: id, text }) if turn.is_none() => {
                        let checked = Self::verify_store(&self.home, store, "store-send", Instant::now() + CONTROL_TIMEOUT);
                        tokio::select! {
                            biased;
                            control = controls.recv() => match control {
                                Some(Control::Close) | None => return Ok(Next::Close),
                                Some(Control::Interrupt(turn)) if turn == id => {
                                    events.send(ProviderEvent::Interrupted(id)).await?;
                                    continue;
                                }
                                _ => return Err(unexpected_control().into()),
                            },
                            result = checked => result?,
                        }
                        let start = self.request("turn/start", json!({
                            "threadId": self.thread,
                            "input": [{"type":"text", "text":text}],
                        }))?;
                        turn = Some(Turn {
                            id, start: Some(start), start_by: Some(Instant::now() + CONTROL_TIMEOUT),
                            ..Turn::default()
                        });
                    }
                    Some(Control::Interrupt(id)) if turn.as_ref().is_some_and(|turn| turn.id == id) => {
                        turn.as_mut().unwrap().interrupt = true;
                    }
                    Some(Control::Interrupt(_)) => {}
                    Some(Control::Close) | None => return Ok(Next::Close),
                    _ => return Err(unexpected_control().into()),
                },
                incoming = self.receive() => {
                    if let Received::Message(message) = incoming? {
                        if let Some(turn) = turn.as_mut() {
                            turn.receive(message, &self.thread)?;
                        } else if !matches!(message, Message::Notification { .. }) {
                            return Err(unexpected_response().into());
                        }
                    }
                },
            }
            if let Some(active) = turn.as_mut() {
                if active.interrupt
                    && active.interrupt_request.is_none()
                    && let Some(id) = active.native.as_deref()
                {
                    active.interrupt_request = Some(self.request(
                        "turn/interrupt",
                        json!({
                            "threadId": self.thread, "turnId": id,
                        }),
                    )?);
                }
                if let Some(event) = active.finished() {
                    turn = None;
                    events.send(event).await?;
                }
            }
        }
    }
}

async fn bounded_fs<T: Send + 'static>(
    stage: &'static str,
    deadline: Instant,
    check: impl FnOnce() -> std::result::Result<T, Failure> + Send + 'static,
) -> Result<T> {
    let task = tokio::task::spawn_blocking(move || {
        crate::hooks::exit_gate(stage);
        check()
    });
    timeout_at(deadline, task)
        .await
        .map_err(|_| Failure::timeout())?
        .map_err(|_| {
            Failure::new(
                "core_error",
                "The Codex filesystem lookup could not finish.",
            )
        })?
        .map_err(Into::into)
}

#[derive(Default)]
struct Turn {
    id: u64,
    start: Option<RequestId>,
    start_by: Option<Instant>,
    native: Option<String>,
    observed_end: Option<(String, &'static str)>,
    interrupt: bool,
    interrupt_request: Option<RequestId>,
    interrupt_ack: bool,
}

impl Turn {
    fn receive(&mut self, message: Message, thread: &str) -> Result<()> {
        match message {
            Message::Response { id, result } if self.start.as_ref() == Some(&id) => {
                self.start = None;
                self.start_by = None;
                let native = turn_id(&result)?;
                self.native = Some(native.to_owned());
            }
            Message::Response { id, .. } if self.interrupt_request.as_ref() == Some(&id) => {
                self.interrupt_ack = true;
            }
            Message::Error { id, error }
                if self.interrupt_request.as_ref() == Some(&id)
                    && error.code == -32600
                    && error.message == "no active turn to interrupt" =>
            {
                self.interrupt_ack = true;
            }
            Message::Notification {
                method,
                params: Some(params),
            } if method == "turn/completed" && params["threadId"] == thread => {
                let id = turn_id(&params)?;
                if self.native.as_deref().is_none_or(|native| native == id) {
                    let outcome = match params["turn"]["status"].as_str() {
                        Some("completed") => "completed",
                        Some("interrupted") => "interrupted",
                        Some("failed") => "failed",
                        _ => {
                            return Err(Failure::protocol(
                                "Codex returned an invalid turn outcome.",
                            )
                            .into());
                        }
                    };
                    self.observed_end = Some((id.to_owned(), outcome));
                }
            }
            Message::Error { id, error }
                if self.start.as_ref() == Some(&id)
                    || self.interrupt_request.as_ref() == Some(&id) =>
            {
                return Err(remote_failure(&error, None).into());
            }
            Message::Notification { .. } => {}
            _ => return Err(unexpected_response().into()),
        }
        Ok(())
    }

    fn finished(&self) -> Option<ProviderEvent> {
        if self.interrupt && !self.interrupt_ack {
            return None;
        }
        let (id, outcome) = self.observed_end.as_ref()?;
        (self.native.as_deref() == Some(id)).then_some(ProviderEvent::Finished(self.id, outcome))
    }
}

fn turn_id(value: &Value) -> Result<&str> {
    value["turn"]["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .ok_or_else(|| Failure::protocol("Codex returned an invalid turn ID.").into())
}

fn string_value(value: &Value) -> Value {
    value.as_str().map_or(Value::Null, |value| json!(value))
}

fn unexpected_control() -> Failure {
    Failure::new(
        "core_error",
        "Codex received an unexpected session control.",
    )
}

fn unexpected_response() -> Failure {
    Failure::protocol("Codex returned an unexpected App Server response.")
}

fn control_timeout() -> Failure {
    Failure::new("provider_error", "A Codex App Server request timed out.")
}

fn exchange_failure(error: ExchangeError) -> Failure {
    match error {
        ExchangeError::Timeout => Failure::new("timeout", "The Codex startup request timed out."),
        ExchangeError::Read(rpc::ReadError::Io(..))
        | ExchangeError::Write(..)
        | ExchangeError::Eof => {
            Failure::new("provider_error", "The Codex App Server connection closed.")
        }
        ExchangeError::InitializeRejected(..) => Failure::new(
            "provider_error",
            "Codex rejected App Server initialization.",
        ),
        _ => Failure::protocol("Codex returned an invalid App Server response."),
    }
}

fn remote_failure(error: &RemoteError, resume: Option<&str>) -> Failure {
    if error.code == -32600
        && resume
            .is_some_and(|id| error.message == format!("thread {id} already has an active writer"))
    {
        return Failure::new(
            "session_busy",
            "Another Codex process is writing to this session.",
        );
    }
    resume
        .filter(|_| error.code == -32600)
        .and_then(|id| missing_session_failure(Provider::Codex, &error.message, id))
        .or_else(|| super::super::recognized_error(&error.message))
        .unwrap_or_else(|| Failure::new("provider_error", "Codex rejected an App Server request."))
}
