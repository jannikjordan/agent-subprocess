//! The session loop: what the caller asks for and what the CLI says.

use crate::base::time::at;
use super::*;
use tokio::sync::watch;

/// The state of the session loop. Its fields are borrowed apart while it waits.
struct Serving {
    turn: Option<Turn>,
    /// A configured turn keeps its authority after it ends, through stdout EOF.
    ended: Option<Turn>,
    closing: bool,
    approval_changes: watch::Receiver<()>,
    #[cfg(debug_assertions)]
    writer_gate: Option<PathBuf>,
}

impl<'a> Connection<'a> {
    pub(super) async fn drive(
        mut self,
        controls: &mut mpsc::Receiver<Control>,
        store: &Store,
        close_by: &std::sync::OnceLock<Instant>,
        diagnostic: Option<&process::CloseDiagnostic>,
    ) -> Result<Next> {
        // Startup calls can have read the replay of a resumed thread.
        let next = match self.report_context().await {
            Ok(()) => self.serve(controls, store, close_by, diagnostic).await,
            Err(error) => Err(error),
        };
        // The one way an error leaves the session loop.
        if next.is_err() {
            self.abandon().await;
        }
        next
    }

    async fn serve(
        &mut self,
        controls: &mut mpsc::Receiver<Control>,
        store: &Store,
        close_by: &std::sync::OnceLock<Instant>,
        diagnostic: Option<&process::CloseDiagnostic>,
    ) -> Result<Next> {
        let mut state = Serving {
            turn: None,
            ended: None,
            closing: false,
            approval_changes: self.events.approval_changes(),
            #[cfg(debug_assertions)]
            writer_gate: crate::base::hooks::exit_gate_directory("codex-approval-write"),
        };
        loop {
            if state.closing {
                if self.events.close_input(|| {}).await? {
                    return self.finish_close(state.ended.as_mut(), close_by, diagnostic).await;
                }
                #[cfg(debug_assertions)]
                if let Some(directory) = &state.writer_gate {
                    let _ = crate::base::hooks::touch(&directory.join("cutoff-pending"));
                }
            }
            let control_by = self.control_by(state.turn.as_ref());
            let place_by = self.events.ledger(|ledger| ledger.deadline());
            tokio::select! {
                // The sweep below does what is due. A wait for a start may be over.
                () = at(place_by) => {
                    self.events.send(ProviderEvent::AgentsChanged).await?;
                }
                revoked = Turn::revocation(&mut state.turn) => {
                    self.start_revoked(revoked, &mut state.turn).await?;
                }
                // A cancel or a stop can decide what waits.
                Ok(()) = state.approval_changes.changed() => {}
                () = at(control_by) => {
                    return Err(control_timeout().into());
                }
                control = controls.recv() => match control {
                    Some(Control::SetMode { mode, deadline }) if state.turn.is_none() && !self.drifted() => {
                        return self.reopen(mode, deadline).await;
                    }
                    control => self.command(control, &mut state, controls, store).await?,
                },
                incoming = self.receive("session") => {
                    self.handle(incoming?, state.turn.as_mut().or(state.ended.as_mut())).await?;
                },
            }
            self.advance_turn(&mut state).await?;
            // After the parent, so that a stop interrupts it first.
            self.sweep(state.turn.as_ref().or(state.ended.as_ref())).await?;
        }
    }

    /// Close stdin and, on a configured run, read what the CLI still says.
    async fn finish_close(
        &mut self,
        ended: Option<&mut Turn>,
        close_by: &std::sync::OnceLock<Instant>,
        diagnostic: Option<&process::CloseDiagnostic>,
    ) -> Result<Next> {
        // The child can observe EOF as soon as the writer shuts down.
        let until = self
            .configured
            .then(|| *close_by.get_or_init(|| one_turn_close(self.events, diagnostic)));
        self.writer.finish().await.map_err(write_failure)?;
        if let Some(trace) = diagnostic {
            trace.record("stdin_eof", None);
        }
        if let Some(until) = until {
            // The worker already consumed this close, so a late failure is
            // reported here and the connection still closes normally.
            let late = drain(
                &mut self.reader,
                Late {
                    thread: &self.thread,
                    settings: &self.settings,
                    plan: self.account_plan.as_deref(),
                },
                ended,
                self.events,
                until,
            );
            match late.await {
                Ok(true) => {
                    if let Some(trace) = diagnostic {
                        trace.record("stdout_eof", None);
                    }
                    return Ok(Next::Drained);
                }
                Ok(false) => {}
                Err(error) => {
                    self.events.send(ProviderEvent::Failed(error.into_failure())).await?;
                }
            }
        }
        Ok(Next::Close)
    }

    /// When the CLI has to have answered the start or the rename that waits.
    fn control_by(&self, turn: Option<&Turn>) -> Option<Instant> {
        turn.and_then(|turn| turn.start_by)
            .into_iter()
            .chain(self.rename.as_ref().map(|rename| rename.deadline))
            .min()
    }

    /// The wait for a start ended, by a revocation or without one.
    async fn start_revoked(&mut self, revoked: bool, turn: &mut Option<Turn>) -> Result<()> {
        if revoked {
            let id = turn.take().expect("pending start").id;
            self.events.send(ProviderEvent::FinishedAfterInterrupt(id, "interrupted")).await?;
        } else {
            turn.as_mut().expect("pending start").revoked = None;
        }
        Ok(())
    }

    /// End this process so that the next one starts in another mode.
    async fn reopen(&mut self, mode: String, deadline: Instant) -> Result<Next> {
        // The new process reports no end of an earlier run.
        self.events.ledger(|ledger| ledger.process_ended());
        self.sweep(None).await?;
        self.writer.finish().await.map_err(write_failure)?;
        let thread = std::mem::take(&mut self.thread);
        Ok(Next::Reopen { mode, deadline, thread })
    }

    /// Do what one command of the session asks.
    async fn command(
        &mut self,
        control: Option<Control>,
        state: &mut Serving,
        controls: &mut mpsc::Receiver<Control>,
        store: &Store,
    ) -> Result<()> {
        match control {
            Some(Control::Send { .. } | Control::Compact { .. } | Control::SetMode { .. } | Control::SetTitle(_))
                if self.drifted() => {}
            Some(Control::Send { turn: id, text }) if state.turn.is_none() => {
                self.begin_turn(id, Some(text), state, controls, store).await?;
            }
            Some(Control::Compact { turn: id }) if state.turn.is_none() => {
                self.begin_turn(id, None, state, controls, store).await?;
            }
            Some(Control::Interrupt(id)) if state.turn.as_ref().is_some_and(|turn| turn.id == id) => {
                state.turn.as_mut().unwrap().interrupt = true;
                #[cfg(debug_assertions)]
                if let Some(dir) = crate::base::hooks::exit_gate_directory("codex-turn-prefix") {
                    let _ = crate::base::hooks::touch(&dir.join("interrupt-held"));
                }
            }
            Some(Control::Interrupt(id)) if self.drifted() && state.turn.is_none() => {
                // Drift can stop a send before there is a native turn to interrupt.
                self.events.send(ProviderEvent::Interrupted(id)).await?;
            }
            // A stop with no running turn covers only the sub-agents.
            Some(Control::Interrupt(_)) => {}
            Some(Control::SetTitle(title)) => self.rename(title)?,
            Some(Control::Approval(dispatch)) => self.reply(dispatch)?,
            Some(Control::Close) | None => {
                self.refuse_asked();
                state.closing = true;
            }
            _ => return Err(unexpected_control().into()),
        }
        Ok(())
    }

    /// Start a turn: a message, or none for a compaction.
    async fn begin_turn(
        &mut self,
        id: u64,
        text: Option<String>,
        state: &mut Serving,
        controls: &mut mpsc::Receiver<Control>,
        store: &Store,
    ) -> Result<()> {
        let (started, closed) = self.start_turn(id, text, controls, store, &mut state.approval_changes).await?;
        state.turn = started;
        state.closing |= closed;
        Ok(())
    }

    /// Send the interrupt that is due and end a turn that finished.
    async fn advance_turn(&mut self, state: &mut Serving) -> Result<()> {
        let Some(active) = state.turn.as_mut() else {
            return Ok(());
        };
        active.interrupt |= self.drifted();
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
            #[cfg(debug_assertions)]
            if let Some(directory) = &state.writer_gate {
                let _ = crate::base::hooks::touch(&directory.join("interrupt-enqueued"));
            }
        }
        let Some(event) = active.finished() else {
            return Ok(());
        };
        let failure = active
            .failure
            .take()
            .filter(|_| active.outcome == Some("failed"));
        let refusal = active.requested.as_mut().and_then(|requested| requested.refusal.take());
        if let Some(refusal) = refusal {
            self.events.send(ProviderEvent::TurnFailure(active.id, refusal)).await?;
        }
        if let Some(native) = &active.native {
            self.known.remember(native);
        }
        let done = state.turn.take();
        if self.configured {
            state.ended = done;
        }
        self.events.send(event).await?;
        if let Some(failure) = failure {
            self.events.send(ProviderEvent::Failed(failure)).await?;
        }
        Ok(())
    }

    pub(super) fn reply(&mut self, dispatch: approval::Dispatch) -> Result<()> {
        let pending = self.pending.get(&dispatch.reply.key.request).cloned();
        self.writer
            .approval(Arc::clone(self.events), dispatch, pending)
            .map_err(write_failure)
    }
}
