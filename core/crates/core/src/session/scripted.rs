//! Run S14 scripts in-process so the seam exercises the real session driver.

use super::{Adapter, Control, OpenSession, ProviderEvent, Result};
use crate::failure::Failure;
use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

pub(super) struct Script {
    start: Vec<Value>,
    turns: std::vec::IntoIter<Value>,
    directory: PathBuf,
    report: Value,
    turns_started: u64,
    stop_reading: bool,
}

fn bad_script() -> Failure {
    Failure::new("core_error", "The interactive adapter script is invalid.")
}

pub(super) fn load(path: &Path) -> Result<Script> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| {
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
    ) -> (mpsc::Sender<Control>, JoinHandle<()>) {
        self.report = json!({
            "native_session_id": null, "state": "attested", "approval_mode": request.mode,
            "model": request.selection.model, "cwd": request.cwd, "title": request.title,
            "title_source": if request.title.is_some() { "set" } else { "unknown" },
        });
        let (sender, mut controls) = mpsc::channel(16);
        let task = tokio::spawn(async move {
            if let Err(failure) = self.run(&events, &mut controls).await {
                let _ = events.send(ProviderEvent::Failed(failure)).await;
            }
        });
        (sender, task)
    }
}

impl Script {
    async fn run(
        &mut self,
        events: &mpsc::Sender<ProviderEvent>,
        controls: &mut mpsc::Receiver<Control>,
    ) -> Result<()> {
        let start = std::mem::take(&mut self.start);
        if !self.actions(start, 0, events, controls).await? {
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
                    if !self.actions(actions, turn, events, controls).await? {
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
    ) -> Result<bool> {
        for action in actions {
            let action = action
                .as_object()
                .filter(|action| action.len() == 1)
                .ok_or_else(bad_script)?;
            let (kind, data) = action.iter().next().ok_or_else(bad_script)?;
            let event = match kind.as_str() {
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
        Ok(!self.stop_reading)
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

async fn publish(events: &mpsc::Sender<ProviderEvent>, event: ProviderEvent) -> Result<()> {
    events.send(event).await.map_err(|_| bad_script())
}
