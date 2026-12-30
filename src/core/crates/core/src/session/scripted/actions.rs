//! The actions of a script, one group of them per function.

use super::*;

/// What one action leaves to do.
enum Step {
    Publish(ProviderEvent),
    Done,
    Exit,
}

/// The turn an action belongs to and the session ends it acts on.
struct ActionContext<'s> {
    turn: u64,
    events: &'s ProviderEvents,
    controls: &'s mut mpsc::Receiver<Control>,
    observed: &'s mut watch::Receiver<Observations>,
}

impl Script {
    /// Run the actions of one turn, or of the start. False once the script exits.
    pub(super) async fn actions(
        &mut self,
        actions: Vec<Value>,
        turn: u64,
        events: &ProviderEvents,
        controls: &mut mpsc::Receiver<Control>,
        observed: &mut watch::Receiver<Observations>,
    ) -> Result<bool> {
        let mut context = ActionContext {
            turn,
            events,
            controls,
            observed,
        };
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
            let step = match kind.as_str() {
                "startup_control" | "report" | "event" | "finish" | "ack_interrupt" => {
                    Step::Publish(self.event_action(kind, data, turn)?)
                }
                "approval" => {
                    let name = action
                        .get("as")
                        .and_then(Value::as_str)
                        .ok_or_else(bad_script)?;
                    Step::Publish(approval_action(name, data, turn))
                }
                "withdraw" => {
                    let key = events
                        .live_request(data.as_str().ok_or_else(bad_script)?)
                        .ok_or_else(bad_script)?;
                    Step::Publish(ProviderEvent::Withdraw(key))
                }
                "await_reply" | "dispatch_approval" | "confirm_close" | "await_close"
                | "await_close_request" => self.answer_action(kind, data, &mut context).await?,
                "await_interrupt" | "await_interrupt_request" => {
                    self.interrupt_action(kind, &mut context).await?
                }
                "updates" | "snapshots" => publish_repeated(kind, data, turn, events).await?,
                "exit" => Step::Exit,
                _ => self.pace_action(kind, data, &mut context).await?,
            };
            match step {
                Step::Publish(event) => publish(events, event).await?,
                Step::Done => {}
                Step::Exit => return Ok(false),
            }
        }
        if self.stop_reading {
            return std::future::pending().await;
        }
        Ok(true)
    }

    /// The event an action reports as it stands.
    fn event_action(&self, kind: &str, data: &Value, turn: u64) -> Result<ProviderEvent> {
        Ok(match kind {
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
            _ => unreachable!("only event actions come here"),
        })
    }

    /// Take the replies and the close the driver sends.
    async fn answer_action(&mut self, kind: &str, data: &Value, context: &mut ActionContext<'_>) -> Result<Step> {
        match kind {
            "await_reply" => {
                let name = data.as_str().ok_or_else(bad_script)?;
                while context.events.live_request(name).is_some() {
                    self.dispatch_next_approval(context.events, context.controls).await?;
                }
            }
            "dispatch_approval" => {
                self.dispatch_next_approval(context.events, context.controls).await?;
            }
            "confirm_close" => {
                self.complete_input_close(context.events, context.controls).await?;
            }
            "await_close" | "await_close_request" => {
                if !matches!(context.controls.recv().await, Some(Control::Close)) {
                    return Err(bad_script());
                }
                if kind == "await_close" {
                    self.complete_input_close(context.events, context.controls).await?;
                }
            }
            _ => unreachable!("only answer actions come here"),
        }
        Ok(Step::Done)
    }

    /// Wait for the interrupt of the turn, answering what comes before it.
    async fn interrupt_action(&mut self, kind: &str, context: &mut ActionContext<'_>) -> Result<Step> {
        if self.stop_reading {
            return std::future::pending().await;
        }
        loop {
            match context.controls.recv().await {
                Some(Control::Approval(dispatch)) => {
                    context.events
                        .dispatch(dispatch, |reply| self.record_reply(reply))
                        .await?
                }
                Some(Control::Interrupt(id)) if id == context.turn => break,
                _ => return Err(bad_script()),
            }
        }
        self.interrupted = true;
        self.record()?;
        Ok(if kind == "await_interrupt_request" {
            Step::Done
        } else {
            Step::Publish(ProviderEvent::Interrupted(context.turn))
        })
    }

    /// Hold the script until the core, a file or the clock lets it go on, or
    /// change how it reads.
    async fn pace_action(&mut self, kind: &str, data: &Value, context: &mut ActionContext<'_>) -> Result<Step> {
        match kind {
            "stop_reading" => self.stop_reading = true,
            "close_control" => context.controls.close(),
            "await_core" => {
                let turn = context.turn;
                context.observed
                    .wait_for(|state| state.observed(data, turn))
                    .await
                    .map_err(|_| bad_script())?;
            }
            "assert_core_pending" => {
                if context.observed.borrow().observed(data, context.turn) {
                    return Err(bad_script());
                }
            }
            "sleep_ms" => {
                sleep(Duration::from_millis(data.as_u64().ok_or_else(bad_script)?)).await;
            }
            #[cfg(test)]
            "await_file" => {
                super::super::one_turn::wait_file(&self.path(data.as_str().ok_or_else(bad_script)?)?)
                    .await?;
            }
            "touch" => {
                let path = self.path(data.as_str().ok_or_else(bad_script)?)?;
                hooks::touch(&path).map_err(|_| bad_script())?;
            }
            "wait_for_file" => self.wait_for_file(data).await?,
            _ => return Err(bad_script()),
        }
        Ok(Step::Done)
    }
}

/// A request for approval under the name the script gives it.
fn approval_action(name: &str, data: &Value, turn: u64) -> ProviderEvent {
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

/// Publish many updates or snapshots of one size.
async fn publish_repeated(
    kind: &str,
    data: &Value,
    turn: u64,
    events: &ProviderEvents,
) -> Result<Step> {
    let count = data["count"].as_u64().ok_or_else(bad_script)?;
    let bytes = data["text_bytes"].as_u64().unwrap_or(16 * 1024);
    if count > 100_000 || bytes > 262_144 {
        return Err(bad_script());
    }
    let text = "x".repeat(bytes as usize);
    let (kind, data) = match (kind, data["kind"].as_str()) {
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
    Ok(Step::Done)
}
