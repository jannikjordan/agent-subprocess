//! Run S14 scripts in-process so the seam exercises the real session driver.

use super::{
    Adapter, CONTROL_QUEUE, Control, OpenSession, ProviderEvent, ProviderEvents, Result, Transport,
    approval,
};
use crate::base::failure::Failure;
use crate::base::hooks;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep};

pub(super) struct Script {
    start: Vec<Value>,
    turns: std::vec::IntoIter<Value>,
    directory: PathBuf,
    report: Value,
    turns_started: u64,
    stop_reading: bool,
    environment: Vec<(OsString, OsString)>,
    contain_fake_process: bool,
    mark_cleanup: bool,
    replies: Vec<Value>,
    interrupted: bool,
    /// Set by the driver of a configured run.
    #[cfg(test)]
    pub(super) one_turn: Option<super::one_turn::ChildInputs>,
    #[cfg(test)]
    one_turn_child: Option<super::one_turn::Child>,
    #[cfg(test)]
    native: super::one_turn::Native,
}

#[derive(Default)]
pub(super) struct Observations {
    commands: HashMap<String, CommandObservation>,
    pub finished: u64,
}

#[derive(Default)]
struct CommandObservation {
    admitted: bool,
    dispatch_queued: bool,
    result_queued: bool,
}

pub(super) enum CommandMilestone {
    Admitted,
    DispatchQueued,
    ResultQueued,
}

impl Observations {
    pub fn record(&mut self, id: &str, milestone: CommandMilestone) -> bool {
        let Some(command) = self.commands.get_mut(id) else {
            return false;
        };
        match milestone {
            CommandMilestone::Admitted => command.admitted = true,
            CommandMilestone::DispatchQueued => command.dispatch_queued = true,
            CommandMilestone::ResultQueued => command.result_queued = true,
        }
        true
    }

    fn observed(&self, data: &Value, turn: u64) -> bool {
        if let Some(id) = data["command_result"].as_str() {
            return self
                .commands
                .get(id)
                .is_some_and(|command| command.result_queued);
        }
        if let Some(id) = data["command_admitted"].as_str() {
            return self
                .commands
                .get(id)
                .is_some_and(|command| command.admitted);
        }
        if let Some(id) = data["approval_dispatch"].as_str() {
            return self
                .commands
                .get(id)
                .is_some_and(|command| command.dispatch_queued);
        }
        data["turn_finished"] == true && turn != 0 && self.finished >= turn
    }
}

pub(super) fn record_admitted(directory: &Path, commands: &HashSet<String>) -> Result<()> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join("admitted-commands.json"))
        .map_err(|_| bad_script())?;
    serde_json::to_writer(file, commands).map_err(|_| bad_script())
}

fn bad_script() -> Failure {
    Failure::new("core_error", "The interactive adapter script is invalid.")
}

pub(super) fn load(path: &Path) -> Result<Script> {
    let mut bytes = Vec::new();
    if !fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err(bad_script());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // A replacement FIFO between the metadata check and open must not block.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options
        .open(path)
        .and_then(|file| {
            if !file.metadata()?.is_file() {
                return Err(std::io::ErrorKind::InvalidInput.into());
            }
            file.take(crate::wire::protocol::MAX_SDK_FRAME as u64 + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|_| bad_script())?;
    if bytes.len() > crate::wire::protocol::MAX_SDK_FRAME {
        return Err(bad_script());
    }
    let mut handoff: Value = serde_json::from_slice(&bytes).map_err(|_| bad_script())?;
    let directory = handoff["case_dir"].as_str().ok_or_else(bad_script)?;
    let directory = fs::canonicalize(directory).map_err(|_| bad_script())?;
    let script = handoff["adapter"].as_object_mut().ok_or_else(bad_script)?;
    let contain_fake_process = script
        .get("contain_fake_process")
        .is_some_and(Value::is_object);
    let mut actions = |name| -> Result<Vec<Value>> {
        script
            .remove(name)
            .map(|value| serde_json::from_value(value).map_err(|_| bad_script()))
            .unwrap_or_else(|| Ok(Vec::new()))
    };
    Ok(Script {
        start: actions("start")?,
        turns: actions("turns")?.into_iter(),
        directory,
        report: Value::Null,
        turns_started: 0,
        stop_reading: false,
        environment: crate::system::platform::environment().into_iter().collect(),
        contain_fake_process,
        mark_cleanup: script.get("mark_cleanup").and_then(Value::as_bool) == Some(true),
        replies: Vec::new(),
        interrupted: false,
        #[cfg(test)]
        one_turn: None,
        #[cfg(test)]
        one_turn_child: None,
        #[cfg(test)]
        native: super::one_turn::Native::new(),
    })
}

impl Adapter for Script {
    fn store(&self, provider: crate::providers::Provider, cwd: &Path) -> super::Store {
        super::Store::new(provider, provider.store(&self.environment, cwd))
    }

    fn start(
        mut self: Box<Self>,
        request: &OpenSession,
        events: ProviderEvents,
        _startup: Instant,
    ) -> Transport {
        #[cfg(test)]
        {
            self.one_turn_child = self.one_turn.take().and_then(|run| super::one_turn::child_spec(run, request));
        }
        self.report = json!({
            "native_session_id": request.resume, "state": "attested", "approval_mode": request.mode,
            "model": request.selection.model, "cwd": request.cwd, "title": request.title,
            "title_source": if request.title.is_some() { "set" } else { "unknown" },
        });
        let commands = self
            .start
            .iter()
            .chain(
                self.turns
                    .as_slice()
                    .iter()
                    .filter_map(Value::as_array)
                    .flatten(),
            )
            .flat_map(|action| [&action["await_core"], &action["assert_core_pending"]])
            .flat_map(|barrier| {
                [
                    &barrier["command_result"],
                    &barrier["command_admitted"],
                    &barrier["approval_dispatch"],
                ]
            })
            .filter_map(Value::as_str)
            .map(|id| (id.to_owned(), CommandObservation::default()))
            .collect();
        let (observations, mut observed) = watch::channel(Observations {
            commands,
            finished: 0,
        });
        let (control, mut controls) = mpsc::channel(CONTROL_QUEUE);
        let admission_dir = self.directory.clone();
        let process_cleanup = self.contain_fake_process.then(|| {
            let (signal, stop) = crate::system::process::stop_channel();
            let argv = request.executable.clone().unwrap_or_default();
            let cwd = PathBuf::from(&request.cwd);
            let task = tokio::spawn(async move {
                let mut argv: Vec<_> = argv.into_iter().map(std::ffi::OsString::from).collect();
                argv.push("exec".into());
                let spec = crate::system::process::Spec {
                    argv,
                    cwd,
                    env: crate::providers::child_environment(),
                    label: "session",
                };
                crate::system::process::hold_contained_fake(
                    spec,
                    &stop,
                    Instant::now() + Duration::from_secs(120),
                )
                .await;
            });
            async move {
                signal.request(crate::system::process::StopReason::Cancel);
                let _ = task.await;
            }
        });
        #[cfg(test)]
        let native = self.one_turn_child.as_ref().map(|child| (self.native.clone(), child.completed.clone()));
        let needs_cleanup = self.mark_cleanup || process_cleanup.is_some();
        #[cfg(test)]
        let needs_cleanup = needs_cleanup || native.is_some();
        let cleanup = needs_cleanup.then(|| {
            let marker = self.mark_cleanup.then(|| self.path("cleanup-started"));
            async move {
                // Release the wire reader after drain, before waiting for the
                // process tree. A post-cleanup marker could hide early settlement.
                let marked = marker.map_or(Ok(()), |path| {
                    hooks::touch(&path?).map_err(|_| bad_script())
                });
                if let Some(cleanup) = process_cleanup {
                    cleanup.await;
                }
                #[cfg(test)]
                if let Some((native, completed)) = native {
                    return marked.and(native.finish(&completed).await);
                }
                marked
            }
        });
        let trace_cleanup = self.mark_cleanup;
        let reader = tokio::spawn(async move {
            if let Err(failure) = self.run(&events, &mut controls, &mut observed).await {
                let _ = events.send(ProviderEvent::Failed(failure)).await;
            }
        });
        Transport {
            control,
            title_control: super::TitleControl::Unsupported,
            permission_modes: &[],
            tasks: vec![reader],
            cleanup: cleanup.map(|cleanup| Box::pin(cleanup) as _),
            trace_cleanup,
            observations,
            admission_dir: Some(admission_dir),
        }
    }
}

impl Script {
    async fn run(
        &mut self,
        events: &ProviderEvents,
        controls: &mut mpsc::Receiver<Control>,
        observed: &mut watch::Receiver<Observations>,
    ) -> Result<()> {
        let start = std::mem::take(&mut self.start);
        if !self.actions(start, 0, events, controls, observed).await? {
            return Ok(());
        }
        while let Some(control) = controls.recv().await {
            // A scripted turn reads a compaction as a message without text.
            let control = match control {
                Control::Compact { turn } => Control::Send { turn, text: String::new() },
                other => other,
            };
            match control {
                Control::Compact { .. } => unreachable!("read as a message above"),
                Control::Send { turn, text } => {
                    #[cfg(test)]
                    if let Some(child) = self.one_turn_child.take() {
                        self.native.start(child, text.clone(), events);
                    }
                    drop(text);
                    self.turns_started += 1;
                    self.record()?;
                    let actions = match self.turns.next() {
                        Some(actions) => {
                            serde_json::from_value(actions).map_err(|_| bad_script())?
                        }
                        None => vec![json!({"finish": "completed"})],
                    };
                    if !self
                        .actions(actions, turn, events, controls, observed)
                        .await?
                    {
                        break;
                    }
                }
                Control::Interrupt(turn) => {
                    self.interrupted = true;
                    self.record()?;
                    publish(events, ProviderEvent::Interrupted(turn)).await?
                }
                Control::SetMode { .. } | Control::SetTitle(_) => return Err(bad_script()),
                Control::Approval(dispatch) => {
                    events
                        .dispatch(dispatch, |reply| self.record_reply(reply))
                        .await?;
                }
                Control::Close => {
                    self.complete_input_close(events, controls).await?;
                    break;
                }
            }
        }
        Ok(())
    }

    async fn actions(
        &mut self,
        actions: Vec<Value>,
        turn: u64,
        events: &ProviderEvents,
        controls: &mut mpsc::Receiver<Control>,
        observed: &mut watch::Receiver<Observations>,
    ) -> Result<bool> {
        for action in actions {
            let action = action
                .as_object()
                .filter(|action| {
                    action.len() == 1
                        || action.len() == 2
                            && action.contains_key("approval")
                            && action.contains_key("as")
                })
                .ok_or_else(bad_script)?;
            let (kind, data) = action
                .iter()
                .find(|(kind, _)| *kind != "as")
                .ok_or_else(bad_script)?;
            let event = match kind.as_str() {
                "startup_control" => ProviderEvent::StartupControl {
                    id: data["id"].as_u64().ok_or_else(bad_script)?,
                    pending: data["pending"].as_bool().ok_or_else(bad_script)?,
                },
                "report" => {
                    let mut report = self.report.clone();
                    for key in ["native_session_id", "approval_mode"] {
                        if let Some(value) = data.get(key) {
                            report[key] = value.clone();
                        }
                    }
                    if data["cwd"] == "elsewhere" {
                        report["cwd"] = json!(self.directory.join("elsewhere"));
                    }
                    ProviderEvent::Ready(report, None)
                }
                "event" => {
                    let kind = data["kind"]
                        .as_str()
                        .filter(|kind| {
                            matches!(
                                *kind,
                                "answer_delta"
                                    | "answer_snapshot"
                                    | "tool_call"
                                    | "plan"
                                    | "usage"
                                    | "title"
                                    | "notice"
                            )
                        })
                        .ok_or_else(bad_script)?;
                    ProviderEvent::Event(turn, kind.to_owned(), data["data"].clone())
                }
                "approval" => {
                    let name = action
                        .get("as")
                        .and_then(Value::as_str)
                        .ok_or_else(bad_script)?;
                    let key = approval::Key {
                        instance: 0,
                        generation: 1,
                        turn,
                        request: name.to_owned(),
                        item: data["call_id"].as_str().map(str::to_owned),
                        owner: None,
                        ticket: None,
                    };
                    ProviderEvent::Approval(approval::Request {
                        evidence: None,
                        key,
                        preview: data.clone(),
                        credit: None,
                    })
                }
                "withdraw" => {
                    let key = events
                        .live_request(data.as_str().ok_or_else(bad_script)?)
                        .ok_or_else(bad_script)?;
                    ProviderEvent::Withdraw(key)
                }
                "await_reply" => {
                    let name = data.as_str().ok_or_else(bad_script)?;
                    while events.live_request(name).is_some() {
                        self.dispatch_next_approval(events, controls).await?;
                    }
                    continue;
                }
                "updates" | "snapshots" => {
                    let count = data["count"].as_u64().ok_or_else(bad_script)?;
                    let bytes = data["text_bytes"].as_u64().unwrap_or(16 * 1024);
                    if count > 100_000 || bytes > 262_144 {
                        return Err(bad_script());
                    }
                    let text = "x".repeat(bytes as usize);
                    let (kind, data) = match (kind.as_str(), data["kind"].as_str()) {
                        ("snapshots", _) => ("answer_snapshot", json!({"text": text})),
                        ("updates", Some("tool_call")) => (
                            "tool_call",
                            json!({
                                "call_id":"k1","tool":"read","category":"read","status":"updated","output":text
                            }),
                        ),
                        _ => ("answer_delta", json!({"text": text})),
                    };
                    for _ in 0..count {
                        publish(
                            events,
                            ProviderEvent::Event(turn, kind.to_owned(), data.clone()),
                        )
                        .await?;
                    }
                    continue;
                }
                "finish" => ProviderEvent::Finished(
                    turn,
                    match data.as_str() {
                        Some("completed") => "completed",
                        Some("interrupted") => "interrupted",
                        Some("failed") => "failed",
                        _ => return Err(bad_script()),
                    },
                ),
                "ack_interrupt" => ProviderEvent::Interrupted(turn),
                "await_interrupt" | "await_interrupt_request" => {
                    if self.stop_reading {
                        return std::future::pending().await;
                    }
                    loop {
                        match controls.recv().await {
                            Some(Control::Approval(dispatch)) => {
                                events
                                    .dispatch(dispatch, |reply| self.record_reply(reply))
                                    .await?
                            }
                            Some(Control::Interrupt(id)) if id == turn => break,
                            _ => return Err(bad_script()),
                        }
                    }
                    self.interrupted = true;
                    self.record()?;
                    if kind == "await_interrupt_request" {
                        continue;
                    }
                    ProviderEvent::Interrupted(turn)
                }
                "await_close" | "await_close_request" => {
                    if !matches!(controls.recv().await, Some(Control::Close)) {
                        return Err(bad_script());
                    }
                    if kind == "await_close" {
                        self.complete_input_close(events, controls).await?;
                    }
                    continue;
                }
                "confirm_close" => {
                    self.complete_input_close(events, controls).await?;
                    continue;
                }
                "dispatch_approval" => {
                    self.dispatch_next_approval(events, controls).await?;
                    continue;
                }
                "exit" => return Ok(false),
                "stop_reading" => {
                    self.stop_reading = true;
                    continue;
                }
                "close_control" => {
                    controls.close();
                    continue;
                }
                "await_core" => {
                    observed
                        .wait_for(|state| state.observed(data, turn))
                        .await
                        .map_err(|_| bad_script())?;
                    continue;
                }
                "assert_core_pending" => {
                    if observed.borrow().observed(data, turn) {
                        return Err(bad_script());
                    }
                    continue;
                }
                "sleep_ms" => {
                    sleep(Duration::from_millis(data.as_u64().ok_or_else(bad_script)?)).await;
                    continue;
                }
                #[cfg(test)]
                "await_file" => {
                    super::one_turn::wait_file(&self.path(data.as_str().ok_or_else(bad_script)?)?)
                        .await?;
                    continue;
                }
                "touch" => {
                    let path = self.path(data.as_str().ok_or_else(bad_script)?)?;
                    hooks::touch(&path).map_err(|_| bad_script())?;
                    continue;
                }
                "wait_for_file" => {
                    self.wait_for_file(data).await?;
                    continue;
                }
                _ => return Err(bad_script()),
            };
            publish(events, event).await?;
        }
        if self.stop_reading {
            return std::future::pending().await;
        }
        Ok(true)
    }

    async fn dispatch_next_approval(
        &mut self,
        events: &ProviderEvents,
        controls: &mut mpsc::Receiver<Control>,
    ) -> Result<()> {
        let Some(Control::Approval(dispatch)) = controls.recv().await else {
            return Err(bad_script());
        };
        events
            .dispatch(dispatch, |reply| self.record_reply(reply))
            .await
    }

    async fn complete_input_close(
        &mut self,
        events: &ProviderEvents,
        controls: &mut mpsc::Receiver<Control>,
    ) -> Result<()> {
        while !events.close_input(|| controls.close()).await? {
            self.dispatch_next_approval(events, controls).await?;
        }
        Ok(())
    }

    fn record_reply(&mut self, reply: &approval::Reply) -> Result<()> {
        let name = &reply.key.request;
        self.replies
            .push(json!({"approval": name, "decision": reply.decision, "fields": reply.fields}));
        self.record()
    }

    fn record(&self) -> Result<()> {
        #[cfg(test)]
        if self.interrupted {
            self.native.interrupt();
        }
        fs::write(self.path("adapter-observed.json")?, json!({
            "turns": self.turns_started, "replies": self.replies, "interrupted": self.interrupted,
        }).to_string()).map_err(|_| bad_script())
    }

    fn path(&self, name: &str) -> Result<PathBuf> {
        let relative = Path::new(name);
        if name.is_empty()
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(bad_script());
        }
        let path = self.directory.join(relative);
        let anchor = if path.symlink_metadata().is_ok() {
            &path
        } else {
            path.parent().ok_or_else(bad_script)?
        };
        if !fs::canonicalize(anchor).is_ok_and(|anchor| anchor.starts_with(&self.directory)) {
            return Err(bad_script());
        }
        Ok(path)
    }

    async fn wait_for_file(&self, data: &Value) -> Result<()> {
        let path = self.path(data["path"].as_str().ok_or_else(bad_script)?)?;
        let limit = Duration::from_millis(data["timeout_ms"].as_u64().unwrap_or(10_000));
        let start = Instant::now();
        while !path.exists() {
            if start.elapsed() >= limit {
                return Err(bad_script());
            }
            sleep(Duration::from_millis(5)).await;
        }
        Ok(())
    }
}

async fn publish(events: &ProviderEvents, event: ProviderEvent) -> Result<()> {
    events.send(event).await.map_err(|_| bad_script())
}
