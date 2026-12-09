//! Run S14 scripts in-process so the seam exercises the real session driver.

use super::{Adapter, Control, OpenSession, ProviderEvent, Result, Transport};
use crate::failure::Failure;
use serde_json::{Value, json};
use std::collections::HashMap;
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
}

#[derive(Default)]
pub(super) struct Observations {
    results: HashMap<String, bool>,
    pub finished: u64,
}

impl Observations {
    pub fn record_result(&mut self, id: &str) -> bool {
        if let Some(queued) = self.results.get_mut(id) {
            *queued = true;
            return true;
        }
        false
    }

    fn observed(&self, data: &Value, turn: u64) -> bool {
        if let Some(id) = data["command_result"].as_str() {
            return self.results.get(id) == Some(&true);
        }
        data["turn_finished"] == true && turn != 0 && self.finished >= turn
    }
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
            file.take(crate::protocol::MAX_SDK_FRAME as u64 + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|_| bad_script())?;
    if bytes.len() > crate::protocol::MAX_SDK_FRAME {
        return Err(bad_script());
    }
    let mut handoff: Value = serde_json::from_slice(&bytes).map_err(|_| bad_script())?;
    let directory = handoff["case_dir"].as_str().ok_or_else(bad_script)?;
    let directory = fs::canonicalize(directory).map_err(|_| bad_script())?;
    let script = handoff["adapter"].as_object_mut().ok_or_else(bad_script)?;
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
    })
}

impl Adapter for Script {
    fn start(
        mut self: Box<Self>,
        request: &OpenSession,
        events: mpsc::Sender<ProviderEvent>,
    ) -> Transport {
        self.report = json!({
            "native_session_id": null, "state": "attested", "approval_mode": request.mode,
            "model": request.selection.model, "cwd": request.cwd, "title": request.title,
            "title_source": if request.title.is_some() { "set" } else { "unknown" },
        });
        let results = self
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
            .filter_map(|barrier| barrier["command_result"].as_str())
            .map(|id| (id.to_owned(), false))
            .collect();
        let (observations, mut observed) = watch::channel(Observations {
            results,
            finished: 0,
        });
        let (control, outgoing) = mpsc::channel(16);
        let (sender, mut controls) = mpsc::channel(16);
        let writer = tokio::spawn(forward(outgoing, sender));
        let reader = tokio::spawn(async move {
            if let Err(failure) = self.run(&events, &mut controls, &mut observed).await {
                let _ = events.send(ProviderEvent::Failed(failure)).await;
            }
        });
        Transport {
            control,
            tasks: [writer, reader],
            observations,
        }
    }
}

impl Script {
    async fn run(
        &mut self,
        events: &mpsc::Sender<ProviderEvent>,
        controls: &mut mpsc::Receiver<Control>,
        observed: &mut watch::Receiver<Observations>,
    ) -> Result<()> {
        let start = std::mem::take(&mut self.start);
        if !self.actions(start, 0, events, controls, observed).await? {
            return Ok(());
        }
        while let Some(control) = controls.recv().await {
            match control {
                Control::Send { turn, text } => {
                    drop(text);
                    self.turns_started += 1;
                    fs::write(
                        self.path("adapter-observed.json")?,
                        json!({"turns": self.turns_started}).to_string(),
                    )
                    .map_err(|_| bad_script())?;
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
                    publish(events, ProviderEvent::Interrupted(turn)).await?
                }
                Control::Close => break,
            }
        }
        Ok(())
    }

    async fn actions(
        &mut self,
        actions: Vec<Value>,
        turn: u64,
        events: &mpsc::Sender<ProviderEvent>,
        controls: &mut mpsc::Receiver<Control>,
        observed: &mut watch::Receiver<Observations>,
    ) -> Result<bool> {
        for action in actions {
            let action = action
                .as_object()
                .filter(|action| action.len() == 1)
                .ok_or_else(bad_script)?;
            let (kind, data) = action.iter().next().ok_or_else(bad_script)?;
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
                    ProviderEvent::Ready(report)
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
                    if !matches!(controls.recv().await, Some(Control::Interrupt(id)) if id == turn)
                    {
                        return Err(bad_script());
                    }
                    if kind == "await_interrupt_request" {
                        continue;
                    }
                    ProviderEvent::Interrupted(turn)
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
                "touch" => {
                    let path = self.path(data.as_str().ok_or_else(bad_script)?)?;
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(path)
                        .map_err(|_| bad_script())?;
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

async fn forward(mut outgoing: mpsc::Receiver<Control>, provider: mpsc::Sender<Control>) {
    loop {
        tokio::select! {
            () = provider.closed() => break,
            control = outgoing.recv() => {
                let Some(control) = control else { break; };
                if provider.send(control).await.is_err() { break; }
            }
        }
    }
}

async fn publish(events: &mpsc::Sender<ProviderEvent>, event: ProviderEvent) -> Result<()> {
    events.send(event).await.map_err(|_| bad_script())
}
