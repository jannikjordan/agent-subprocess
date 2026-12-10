//! Claude Code's persistent stream-json adapter.

mod codec;

use super::{
    Launch, Provider, config_path, is_session_id, missing_session_failure, recognized_error,
};
use crate::claims::Store;
use crate::failure::{Error, Failure, Result};
use crate::operation::{check_executable, check_platform, find_installation};
use crate::process::{self, ChildInput, ChildOutput, Spec, Stop, StopReason};
use crate::protocol::ModelSelection;
use crate::session::{
    Adapter, CONTROL_QUEUE, CONTROL_TIMEOUT, Control, OpenSession, ProviderEvent, ProviderEvents,
    Transport,
};
use codec::{Approval, Reader};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

fn native_mode(mode: &str) -> &str {
    match mode {
        "ask" => "manual",
        "accept_edits" => "acceptEdits",
        "plan" => "plan",
        _ => unreachable!("session validates approval modes"),
    }
}

fn check_mode(requested: &str, effective: &Value) -> Result<()> {
    if effective == native_mode(requested) || (requested == "ask" && effective == "default") {
        return Ok(());
    }
    Err(Failure::new(
        "unsupported_setting",
        "Claude reported a different permission mode.",
    )
    .into())
}

/// Check the visible options for both open and reopen using the installed CLI's help.
pub(crate) fn requirements(selection: &ModelSelection) -> Launch {
    launch("ask", selection, Some(""))
}

fn launch(mode: &str, selection: &ModelSelection, resume: Option<&str>) -> Launch {
    let mut args = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--permission-prompts",
        "host",
        "--permission-mode",
        native_mode(mode),
    ]
    .map(str::to_owned)
    .to_vec();
    for (flag, value) in [
        ("--model", selection.model.as_deref()),
        ("--effort", selection.effort.as_deref()),
        ("--resume", resume),
    ] {
        if let Some(value) = value {
            args.extend([flag.to_owned(), value.to_owned()]);
        }
    }
    Launch::new(&[], args)
}

struct Claude {
    executable: Vec<OsString>,
    store: Store,
}

pub(crate) async fn prepare(
    request: &OpenSession,
    stop: &Stop,
    startup: Instant,
) -> std::result::Result<impl Adapter + use<>, Failure> {
    let platform = check_platform()?;
    let executable = request.executable.as_deref();
    check_executable(executable)?;
    let cwd = Path::new(&request.cwd);
    let installation = find_installation(
        Provider::Claude,
        platform,
        executable,
        &[&requirements(&request.selection)],
        cwd,
        stop,
        startup,
    )
    .await
    .map_err(Error::into_failure)?;
    if let Some(problem) = installation.problem {
        return Err(Failure::new("unsupported_setting", problem));
    }
    let store = Store::new(
        Provider::Claude,
        Provider::Claude.store(&request.environment, cwd),
    );
    let resume = request.resume.is_some();
    let bind = tokio::task::spawn_blocking(move || {
        store.bind(resume, !resume)?;
        Ok::<_, Failure>(store)
    });
    let store = process::before_stop(bind, stop, startup)
        .await?
        .map_err(|_| Failure::new("core_error", "The Claude session store lookup failed."))??;
    Ok(Claude {
        executable: installation.argv,
        store,
    })
}

struct Settings {
    cwd: String,
    selection: ModelSelection,
    environment: Vec<(OsString, OsString)>,
    mode: String,
    resume: Option<String>,
    generation: u64,
}

enum Next {
    Close,
    Reopen {
        mode: String,
        deadline: Instant,
        id: String,
    },
}

impl Adapter for Claude {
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
        let settings = Settings {
            cwd: request.cwd.clone(),
            selection: request.selection.clone(),
            environment: request.environment.clone(),
            mode: request.mode.clone(),
            resume: request.resume.clone(),
            generation: 1,
        };
        let worker = tokio::spawn(async move {
            if let Err(error) = self
                .run(settings, startup, &mut controls, &events, &stop)
                .await
                && !stop.is_set()
                && events
                    .send(ProviderEvent::Failed(error.into_failure()))
                    .await
                    .is_ok()
                && events.input_lost().await.is_ok()
            {
                // Keep the failure observable while the driver accounts for pending commands.
                loop {
                    tokio::select! {
                        () = stop.wait() => break,
                        command = controls.recv() => {
                            if matches!(command, Some(Control::Close) | None) {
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

impl Claude {
    async fn run(
        &self,
        mut settings: Settings,
        mut startup: Instant,
        controls: &mut mpsc::Receiver<Control>,
        events: &ProviderEvents,
        stop: &Stop,
    ) -> Result<()> {
        loop {
            self.store.verify()?;
            let mut env = settings.environment.clone();
            if let Some(home) = self.store.bound_path() {
                env.retain(|(key, _)| key != "CLAUDE_CONFIG_DIR");
                env.push(("CLAUDE_CONFIG_DIR".into(), config_path(home)?.into()));
            }
            let launch = launch(
                &settings.mode,
                &settings.selection,
                settings.resume.as_deref(),
            );
            let mut argv = process::command(&self.executable, launch.argv());
            // C2 established stdio routing. The CLI intentionally hides this option from --help.
            argv.extend(["--permission-prompt-tool", "stdio"].map(OsString::from));
            let spec = Spec {
                argv,
                env,
                cwd: PathBuf::from(&settings.cwd),
                label: "session",
            };
            let initialized = AtomicBool::new(false);
            match process::with_session_child_diagnostics(
                spec,
                stop,
                startup,
                |stdin, stdout| {
                    self.exchange(
                        stdin,
                        stdout,
                        &settings,
                        controls,
                        events,
                        startup,
                        &initialized,
                    )
                },
                |error, diagnostic| {
                    if initialized.load(Ordering::Relaxed)
                        || !matches!(error.code(), None | Some("provider_error"))
                    {
                        return error;
                    }
                    settings
                        .resume
                        .as_deref()
                        .and_then(|id| missing_session_failure(Provider::Claude, diagnostic, id))
                        .or_else(|| recognized_error(diagnostic))
                        .map_or(error, Error::from)
                },
            )
            .await?
            {
                Next::Close => return Ok(()),
                Next::Reopen { mode, deadline, id } => {
                    settings.mode = mode;
                    settings.resume = Some(id);
                    settings.generation += 1;
                    startup = deadline;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn exchange(
        &self,
        stdin: ChildInput,
        stdout: ChildOutput,
        settings: &Settings,
        controls: &mut mpsc::Receiver<Control>,
        events: &ProviderEvents,
        startup: Instant,
        initialized: &AtomicBool,
    ) -> Result<Next> {
        let (out, mut queue) = mpsc::channel(CONTROL_QUEUE);
        let mut connection = Connection {
            settings,
            events,
            store: &self.store,
            input: Some(out),
            reader: Reader::new(stdout),
            native_id: settings.resume.clone(),
            model: Value::Null,
            turn: None,
            approvals: HashMap::new(),
            attested: false,
            failed: false,
            closing: false,
        };
        let drive = async move {
            let open = tokio::select! {
                biased;
                command = controls.recv() => {
                    if !matches!(command, Some(Control::Close) | None) {
                        return Ok(Err(codec::invalid().into()));
                    }
                    return Ok(connection.close().await.map(|()| Next::Close));
                }
                result = timeout_at(startup.min(Instant::now() + CONTROL_TIMEOUT), connection.initialize()) => result,
            };
            match open {
                Ok(Ok(())) => initialized.store(true, Ordering::Relaxed),
                Ok(Err(error)) => return Ok(Err(error)),
                Err(_) => return Ok(Err(Failure::timeout().into())),
            }
            Ok(connection.drive(controls).await)
        };
        let write = async move {
            let mut stdin = stdin;
            while let Some(line) = queue.recv().await {
                let mut bytes = serde_json::to_vec(&line).map_err(std::io::Error::other)?;
                bytes.push(b'\n');
                stdin.write_all(&bytes).await?;
                stdin.flush().await?;
            }
            Ok::<(), Error>(())
        };
        let (next, ()) = tokio::try_join!(drive, write)?;
        next
    }
}

struct Turn {
    id: u64,
    interrupt: Option<String>,
    interrupt_ack: bool,
    outcome: Option<&'static str>,
}

struct Connection<'a> {
    settings: &'a Settings,
    events: &'a ProviderEvents,
    store: &'a Store,
    input: Option<mpsc::Sender<Value>>,
    reader: Reader,
    native_id: Option<String>,
    model: Value,
    turn: Option<Turn>,
    approvals: HashMap<String, Approval>,
    attested: bool,
    failed: bool,
    closing: bool,
}

fn connection_closed() -> Failure {
    Failure::new("provider_error", "The Claude session connection closed.")
}

fn enqueue(input: &Option<mpsc::Sender<Value>>, frame: Value) -> Result<()> {
    input
        .as_ref()
        .ok_or_else(connection_closed)?
        .try_send(frame)
        .map_err(|_| connection_closed())?;
    Ok(())
}

impl Connection<'_> {
    fn send(&self, frame: Value) -> Result<()> {
        enqueue(&self.input, frame)
    }

    async fn initialize(&mut self) -> Result<()> {
        self.send(codec::control("initialize", "initialize"))?;
        while let Some(frame) = self.reader.next().await? {
            match frame["type"].as_str() {
                Some("control_response") => {
                    let response = &frame["response"];
                    if response["request_id"] != "initialize" {
                        return Err(codec::invalid().into());
                    }
                    if response["subtype"] == "error" {
                        let failure = response["error"]
                            .as_str()
                            .and_then(recognized_error)
                            .unwrap_or_else(|| {
                                Failure::new("provider_error", "Claude rejected initialization.")
                            });
                        return Err(failure.into());
                    }
                    let body = response["response"]
                        .as_object()
                        .filter(|_| response["subtype"] == "success")
                        .ok_or_else(codec::invalid)?;
                    if let Some(mode) = body.get("current_permission_mode") {
                        check_mode(&self.settings.mode, mode)?;
                    }
                    // Older CLIs omit the mode. Their first system/init is the gate for approvals.
                    return Ok(());
                }
                Some("control_request") => {
                    self.send(codec::deny(codec::id(&frame["request_id"])?, None, false))?;
                }
                _ => {}
            }
        }
        Err(connection_closed().into())
    }

    fn report(&self, state: &str) -> Value {
        json!({
            "native_session_id":self.native_id, "state":state, "approval_mode":self.settings.mode,
            "model":self.model, "cwd":self.settings.cwd, "title":null, "title_source":"unknown",
        })
    }

    async fn drive(mut self, controls: &mut mpsc::Receiver<Control>) -> Result<Next> {
        self.events
            .send(ProviderEvent::Ready(
                self.report("awaiting_attestation"),
                self.native_id.as_ref().map(|_| 0),
            ))
            .await?;
        loop {
            tokio::select! {
                frame = self.reader.next() => {
                    let Some(frame) = frame? else {
                        return if self.input.is_none() { Ok(Next::Close) } else { Err(connection_closed().into()) };
                    };
                    if self.input.is_some() && let Err(error) = self.receive(frame).await {
                        self.refuse_unpublished()?;
                        self.failed = true;
                        self.events.send(ProviderEvent::Failed(error.into_failure())).await?;
                    }
                }
                command = controls.recv(), if self.input.is_some() => match command {
                    Some(Control::Send { turn: id, text }) if !self.failed && !self.closing && self.turn.is_none() => {
                        self.send(codec::user(text, self.native_id.as_deref()))?;
                        self.turn = Some(Turn { id, interrupt: None, interrupt_ack: false, outcome: None });
                    }
                    Some(Control::SetMode { mode, deadline }) if !self.failed && !self.closing && self.turn.is_none() => {
                        let id = self.native_id.ok_or_else(codec::invalid)?;
                        return Ok(Next::Reopen { mode, deadline, id });
                    }
                    Some(Control::Interrupt(id)) => self.interrupt(id).await?,
                    Some(Control::Approval(dispatch)) => {
                        let id = dispatch.reply.key.request.clone();
                        let input = &self.input;
                        let approvals = &mut self.approvals;
                        self.events.dispatch(dispatch, |reply| {
                            let approval = approvals.get(&id).ok_or_else(codec::invalid)?;
                            enqueue(input, approval.reply(reply)).map_err(Error::into_failure)?;
                            approvals.remove(&id);
                            Ok(())
                        }).await?;
                    }
                    Some(Control::Close) | None => self.closing = true,
                    _ => return Err(codec::invalid().into()),
                },
            }
            if self.closing && self.input.is_some() {
                self.close().await?;
            }
        }
    }

    async fn close(&mut self) -> Result<()> {
        self.refuse_unpublished()?;
        self.events
            .close_input(|| {
                self.input.take();
            })
            .await?;
        Ok(())
    }

    async fn interrupt(&mut self, id: u64) -> Result<()> {
        self.refuse_unpublished()?;
        if let Some(turn) = self.turn.as_mut().filter(|turn| turn.id == id) {
            let request = format!("interrupt-{id}");
            turn.interrupt = Some(request.clone());
            self.send(codec::control(&request, "interrupt"))?;
        } else {
            self.events.send(ProviderEvent::Interrupted(id)).await?;
        }
        Ok(())
    }

    // An approval seen before the workspace check is held privately. A failed
    // attestation or a drain returns only refusals for those native requests.
    fn refuse_unpublished(&mut self) -> Result<()> {
        let mut refusals = Vec::new();
        self.approvals.retain(|id, approval| {
            if approval.request.is_some() {
                refusals.push(codec::deny(id, None, false));
                false
            } else {
                true
            }
        });
        for refusal in refusals {
            self.send(refusal)?;
        }
        Ok(())
    }

    async fn receive(&mut self, frame: Value) -> Result<()> {
        match frame["type"].as_str() {
            Some("control_request") => self.approval(&frame).await?,
            Some("control_cancel_request") => {
                let id = codec::id(&frame["request_id"])?;
                if self.approvals.remove(id).is_some() {
                    self.events.withdraw(self.settings.generation, id).await?;
                }
            }
            Some("system") if frame["subtype"] == "init" && self.turn.is_some() && !self.failed => {
                self.attest(&frame).await?;
            }
            Some("control_response") => {
                if let Some(turn) = &mut self.turn
                    && turn.interrupt.as_deref() == frame["response"]["request_id"].as_str()
                    && turn.interrupt.is_some()
                {
                    if frame["response"]["subtype"] != "success" {
                        return Err(Failure::new(
                            "provider_error",
                            "Claude rejected the interrupt.",
                        )
                        .into());
                    }
                    turn.interrupt_ack = true;
                }
            }
            Some("result") if self.turn.is_some() => {
                self.refuse_unpublished()?;
                if self
                    .native_id
                    .as_deref()
                    .is_some_and(|id| frame["session_id"] != id)
                {
                    return Err(codec::invalid().into());
                }
                let outcome = match (frame["subtype"].as_str(), frame["is_error"].as_bool()) {
                    (Some("success"), Some(false)) if self.attested => "completed",
                    (Some(_), Some(true)) => "failed",
                    _ if self.failed => "failed",
                    _ => return Err(codec::invalid().into()),
                };
                self.turn.as_mut().unwrap().outcome = Some(outcome);
            }
            _ => {}
        }
        if let Some(turn) = self.turn.as_ref().filter(|turn| {
            turn.outcome.is_some() && (turn.interrupt.is_none() || turn.interrupt_ack)
        }) {
            let event = if turn.interrupt_ack {
                ProviderEvent::Interrupted(turn.id)
            } else {
                ProviderEvent::Finished(turn.id, turn.outcome.unwrap())
            };
            self.turn = None;
            self.events.send(event).await?;
        }
        Ok(())
    }

    async fn attest(&mut self, frame: &Value) -> Result<()> {
        check_mode(&self.settings.mode, &frame["permissionMode"])?;
        if frame["cwd"].as_str().is_none_or(|cwd| {
            crate::platform::simplify(cwd.into()) != Path::new(&self.settings.cwd)
        }) {
            return Err(Failure::new(
                "unsupported_setting",
                "Claude reported a different working directory.",
            )
            .into());
        }
        let id = frame["session_id"]
            .as_str()
            .filter(|id| {
                is_session_id(id) && self.native_id.as_deref().is_none_or(|old| old == *id)
            })
            .ok_or_else(codec::invalid)?;
        if !self.attested {
            self.store.bind(false, false)?;
            self.store.verify()?;
            self.native_id = Some(id.to_owned());
            self.model = json!(
                frame["model"]
                    .as_str()
                    .filter(|model| super::is_token(model))
            );
            self.events
                .send(ProviderEvent::Attested(self.report("attested")))
                .await?;
            self.attested = true;
            for approval in self.approvals.values_mut() {
                if let Some(request) = approval.request.take() {
                    self.events.send(ProviderEvent::Approval(request)).await?;
                }
            }
        }
        Ok(())
    }

    async fn approval(&mut self, frame: &Value) -> Result<()> {
        let id = codec::id(&frame["request_id"])?;
        if self.approvals.contains_key(id) || self.approvals.len() >= CONTROL_QUEUE {
            return Err(codec::invalid().into());
        }
        let Some(turn) = self.turn.as_ref().filter(|turn| {
            !self.failed && !self.closing && turn.outcome.is_none() && turn.interrupt.is_none()
        }) else {
            return self.send(codec::deny(id, None, false));
        };
        let data = &frame["request"];
        let approval = match Approval::new(self.settings.generation, turn.id, id, data) {
            Ok(Some(approval)) => approval,
            unsupported => {
                self.send(codec::deny(id, None, false))?;
                unsupported?;
                let method = data["subtype"]
                    .as_str()
                    .filter(|name| crate::protocol::is_wire_id(name))
                    .unwrap_or("control_request");
                self.events
                    .send(ProviderEvent::Event(
                        turn.id,
                        "notice".into(),
                        json!({
                            "reason":"unsupported_request", "method":method,
                        }),
                    ))
                    .await?;
                return Ok(());
            }
        };
        let approval = self.approvals.entry(id.to_owned()).or_insert(approval);
        if self.attested
            && let Some(request) = approval.request.take()
        {
            self.events.send(ProviderEvent::Approval(request)).await?;
        }
        Ok(())
    }
}
