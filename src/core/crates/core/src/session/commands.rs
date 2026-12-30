//! What the driver does with the commands of the app.

use super::*;
use crate::providers::{compaction, turn_active};

pub(super) fn write_command_result(
    writer: &Writer,
    id: &RunIdentity,
    command: &str,
    slot: Arc<OwnedSemaphorePermit>,
    error: Option<&Failure>,
) {
    writer.session_event(json!({
        "type":"session_event", "session_ref":id.run_id, "provider":id.provider.name(),
        "kind":"command_result", "turn_id":null,
        "data":{"command_id":command, "outcome":if error.is_some() {"rejected"} else {"accepted"},
            "error":error.map(Failure::to_json)}
    }), SessionCapacity::Command(slot));
}

impl<'a> Session<'a> {
    pub(super) fn result(&mut self, command: Command, error: Option<&Failure>) {
        self.result_with_title(command, error, None);
    }

    pub(super) fn result_with_title(
        &mut self,
        command: Command,
        error: Option<&Failure>,
        title: Option<Value>,
    ) {
        let credit = Arc::new(command.result);
        if let Some(title) = title {
            let title_slot = self
                .pending_title_slot
                .take()
                .map(Arc::new)
                .unwrap_or_else(|| Arc::clone(&credit));
            self.emit(
                "title",
                None,
                title,
                SessionCapacity::ConfirmedTitle(title_slot),
            );
        }
        if self.mode.one_turn().is_some() && command.id.is_empty() {
            return;
        }
        write_command_result(self.writer, self.id, &command.id, credit, error);
        #[cfg(debug_assertions)]
        self.observations.send_if_modified(|state| {
            state.record(&command.id, scripted::CommandMilestone::ResultQueued)
        });
    }

    pub(super) fn command(
        &mut self,
        id: String,
        frame: Map<String, Value>,
        result: OwnedSemaphorePermit,
    ) -> Result<()> {
        if self.mode.one_turn().is_some() && frame.get("type").and_then(Value::as_str) != Some("approval_reply")
        {
            return Err(invalid());
        }
        let command = Command { id, result };
        let priority = frame.get("x_priority").and_then(Value::as_bool) == Some(true);
        if let Err(failure) = admit_id(&mut self.commands, &command.id, COMMAND_LIMIT) {
            if failure.code == "command_limit" {
                self.writer.admit_command(&command.id, priority);
                self.result(command, Some(&failure));
            }
            return Err(failure);
        }
        self.writer.admit_command(&command.id, priority);
        #[cfg(debug_assertions)]
        self.observations.send_if_modified(|state| {
            state.record(&command.id, scripted::CommandMilestone::Admitted)
        });
        let Some(kind) = frame.get("type").and_then(Value::as_str) else {
            self.reset_idle();
            self.result(command, Some(&invalid()));
            return Ok(());
        };
        let mode = (kind == "set_mode").then(|| mode_request(&frame));
        let rejection = match kind {
            _ if self.closing => session_closing(),
            kind if self.request.ephemeral
                && crate::rules::run_rules::PERSISTENT_SESSION_COMMANDS.contains(&kind) =>
            {
                unsupported()
            }
            "set_mode" if mode.as_ref().is_some_and(Result::is_err) => invalid(),
            "send" | "set_mode" if self.turn.is_some() || self.pending_send.is_some() => turn_active(),
            "send" | compaction::COMMAND => return self.queue_turn(command, kind, &frame),
            "close" => {
                self.writer
                    .discard_session_events_after(Instant::now() + CLOSE_GRACE);
                self.result(command, None);
                self.closing = true;
                return Ok(());
            }
            "interrupt" => return self.stop_tree(command),
            "set_mode" => return self.queue_mode(command, mode.expect("set_mode")),
            "set_title" => return self.queue_title(command, &frame),
            "approval_reply" => return self.approval_reply(command, &frame),
            _ => unsupported(),
        };
        self.refuse(command, rejection)
    }

    /// Answer a command that is not taken; the session idles again.
    fn refuse(&mut self, command: Command, rejection: Failure) -> Result<()> {
        self.reset_idle();
        self.result(command, Some(&rejection));
        Ok(())
    }

    fn stop_tree(&mut self, command: Command) -> Result<()> {
        {
            let mut state = self.gate.lock().unwrap();
            if self.request.app_tools.is_some() && let Some(turn) = &self.turn {
                state.stop_grants(turn.id);
            }
            // Executions reported after this command are stopped too.
            state.revoke_agents();
            self.agents_running = state.ledger.running(Instant::now());
        }
        self.interrupt(Some(command))
    }

    /// Check a mode change and hold it until the adapter can take it.
    fn queue_mode(&mut self, command: Command, mode: Result<(&str, bool)>) -> Result<()> {
        let checked = mode.and_then(|(mode, acknowledged)| {
            if self.request.approval_policy.is_some()
                && !crate::rules::run_rules::POLICY_MODES.contains(&mode)
            {
                return Err(Failure::unsupported(crate::rules::run_rules::POLICY_ELEVATED));
            }
            crate::rules::check::chat::validate_mode(self.id.provider, mode, acknowledged)?;
            require_mode_mapping(mode, self.permission_modes)?;
            Ok(mode)
        });
        let rejection = match checked {
            Err(error) => error,
            Ok(mode)
                if self
                    .mode_changes_after
                    .is_some_and(|minimum| self.turn_count >= minimum)
                    && self.startup.is_none()
                    && self.pending_mode.is_none()
                    && self.pending_title.is_none() =>
            {
                self.pending_mode = Some((Some(command), mode.to_owned()));
                self.idle = None;
                return Ok(());
            }
            Ok(_) => unsupported(),
        };
        self.refuse(command, rejection)
    }

    /// Check a title and hold it until the adapter can take it.
    fn queue_title(&mut self, command: Command, frame: &Map<String, Value>) -> Result<()> {
        let rejection = match frame
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.trim().is_empty())
        {
            None => invalid(),
            Some(title)
                if self.title_control != TitleControl::Unsupported
                    && self.startup.is_none()
                    && self.pending_mode.is_none()
                    && self.pending_title.is_none() =>
            {
                if self.writer.event_credit_enabled() {
                    let Some(slot) = self.writer.title_slot() else {
                        self.result(command, Some(&event_backlog()));
                        return Ok(());
                    };
                    self.pending_title_slot = Some(slot);
                }
                self.pending_title = Some((command, Some(title.to_owned())));
                self.idle = None;
                return Ok(());
            }
            Some(_) => unsupported(),
        };
        self.refuse(command, rejection)
    }

    /// Hold a message or a compaction until the adapter can take it.
    fn queue_turn(&mut self, command: Command, kind: &str, frame: &Map<String, Value>) -> Result<()> {
        let text = frame.get("text").and_then(Value::as_str).filter(|text| {
            !text.is_empty() && text.len() <= MAX_PROMPT_BYTES && !text.contains('\0')
        });
        let pending = if kind == "send" {
            text.map(|text| Some(text.to_owned())).ok_or_else(invalid)
        // A compaction also waits for the turns the CLI started by itself.
        } else if self.any_turn() || self.pending_send.is_some() {
            Err(turn_active())
        } else {
            Ok(None)
        };
        match pending {
            Ok(text) => {
                self.pending_send = Some((command, text));
                self.idle = None;
            }
            Err(rejection) => return self.refuse(command, rejection),
        }
        Ok(())
    }

    /// Why the waiting compaction cannot start: known only once the CLI has
    /// named its commands, and a turn of its own can have opened since.
    fn compaction_refusal(&self) -> Option<Failure> {
        let unavailable = self.compact_refusal.map(|message| Failure::new("unsupported_operation", message));
        unavailable.or_else(|| (!self.cli.is_empty()).then(turn_active))
    }

    pub(super) fn begin_turn(&mut self, permit: mpsc::Permit<'_, Control>, state: &mut ProviderState) {
        let (command, text) = self.pending_send.take().expect("send is pending");
        if text.is_none() && let Some(refusal) = self.compaction_refusal() {
            self.result(command, Some(&refusal));
            self.reset_idle();
            return;
        }
        let Some(terminal) = self.writer.turn_slot() else {
            self.result(command, Some(&event_backlog()));
            self.reset_idle();
            return;
        };
        let id = state.ledger.next_turn();
        state.ledger.turn_opened(id);
        let deadline = self.turn_end_by();
        if self.request.app_tools.is_some() {
            state.app_turn_deadline = deadline.map(|by| (id, by));
        }
        // A compaction is no message: a mode change still needs one.
        if text.is_some() {
            self.turn_count = id;
        }
        permit.send(match text {
            Some(text) => Control::Send { turn: id, text },
            None => Control::Compact { turn: id },
        });
        let command_id = command.id.clone();
        self.result(command, None);
        self.emit(
            "turn_started",
            Some(id),
            json!({"command_id": command_id}),
            SessionCapacity::TurnStart,
        );
        self.trees.pause(Instant::now());
        self.turn = Some(Turn::new(id, Some(terminal), deadline));
    }

    pub(super) fn reset_idle(&mut self) {
        self.idle = (self.startup.is_none()
            && !self.any_turn()
            && !self.agents_running
            && self.pending_mode.is_none()
            && self.pending_title.is_none()
            && !self.closing)
            .then(|| {
                self.request
                    .idle
                    .map(|seconds| deadline_after(seconds, Instant::now()))
            })
            .flatten();
    }

    pub(super) fn reject_send(&mut self, error: &Failure) {
        if let Some((command, _)) = self.pending_send.take() {
            self.result(command, Some(error));
        }
    }

    /// Stop the whole tree: the running turn and every running sub-agent.
    pub(super) fn interrupt(&mut self, command: Option<Command>) -> Result<()> {
        for turn in &mut self.cli {
            turn.deadline = None;
        }
        self.trees.clear_deadlines();
        if let Some(turn) = self.turn.as_mut() {
            turn.deadline = None;
        } else {
            self.reject_send(&Failure::new(
                "cancelled",
                "The send was interrupted before dispatch.",
            ));
            if !self.agents_running && self.cli.is_empty() {
                if let Some(command) = command {
                    self.result(command, None);
                }
                self.reset_idle();
                return Ok(());
            }
            self.idle = None;
        }
        if self.interrupt.is_none() {
            self.deny(
                if self.closing {
                    "draining"
                } else {
                    "turn_ended"
                },
                |_| true,
            );
            self.interrupt = Some(Interrupt {
                commands: Vec::new(),
                deadline: Instant::now() + CONTROL_TIMEOUT,
                sent: false,
            });
        }
        self.interrupt.as_mut().unwrap().commands.extend(command);
        Ok(())
    }
}
