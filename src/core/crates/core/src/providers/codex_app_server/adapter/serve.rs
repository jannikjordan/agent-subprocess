//! The session loop: what the caller asks for and what the CLI says.

use super::*;

impl<'a> Connection<'a> {
    pub(super) async fn drive(
        mut self,
        controls: &mut mpsc::Receiver<Control>,
        store: &Store,
        close_by: &std::sync::OnceLock<Instant>,
        diagnostic: Option<&process::CloseDiagnostic>,
    ) -> Result<Next> {
        let next = self.serve(controls, store, close_by, diagnostic).await;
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
        let mut turn: Option<Turn> = None;
        // A configured turn keeps its authority after it ends, through stdout EOF.
        let mut ended: Option<Turn> = None;
        let mut closing = false;
        let mut approval_changes = self.events.approval_changes();
        #[cfg(debug_assertions)]
        let writer_gate = crate::base::hooks::exit_gate_directory("codex-approval-write");
        loop {
            if closing {
                if self.events.close_input(|| {}).await? {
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
                            ended.as_mut(),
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
                    return Ok(Next::Close);
                }
                #[cfg(debug_assertions)]
                if let Some(directory) = &writer_gate {
                    let _ = crate::base::hooks::touch(&directory.join("cutoff-pending"));
                }
            }
            let control_by = turn
                .as_ref()
                .and_then(|turn| turn.start_by)
                .into_iter()
                .chain(self.rename.as_ref().map(|rename| rename.deadline))
                .min();
            let place_by = self.events.ledger(|ledger| ledger.deadline());
            tokio::select! {
                // The sweep below does what is due. A wait for a start may be over.
                () = tokio::time::sleep_until(place_by.unwrap_or_else(Instant::now)), if place_by.is_some() => {
                    self.events.send(ProviderEvent::AgentsChanged).await?;
                }
                revoked = Turn::revocation(&mut turn) => {
                    if revoked {
                        let id = turn.take().expect("pending start").id;
                        self.events.send(ProviderEvent::FinishedAfterInterrupt(id, "interrupted")).await?;
                    } else {
                        turn.as_mut().expect("pending start").revoked = None;
                    }
                }
                // A cancel or a stop can decide what waits.
                Ok(()) = approval_changes.changed() => {}
                () = tokio::time::sleep_until(control_by.unwrap_or_else(Instant::now)), if control_by.is_some() => {
                    return Err(control_timeout().into());
                }
                control = controls.recv() => match control {
                    Some(Control::Send { .. } | Control::SetMode { .. } | Control::SetTitle(_))
                        if self.drifted() => {}
                    Some(Control::SetMode { mode, deadline }) if turn.is_none() => {
                        // The new process reports no end of an earlier run.
                        self.events.ledger(|ledger| ledger.process_ended());
                        self.sweep(None).await?;
                        self.writer.finish().await.map_err(write_failure)?;
                        let thread = std::mem::take(&mut self.thread);
                        return Ok(Next::Reopen { mode, deadline, thread });
                    }
                    Some(Control::Send { turn: id, text }) if turn.is_none() => {
                        let home = self.home.clone();
                        let deadline = Instant::now() + CONTROL_TIMEOUT;
                        let checked = Self::verify_store(&home, store, hook_label!("store-send"), deadline);
                        tokio::pin!(checked);
                        let mut title = None;
                        let send = loop {
                            process::check_deadline(deadline)?;
                            let place_by = self.events.ledger(|ledger| ledger.deadline());
                            tokio::select! {
                                biased;
                                Ok(()) = approval_changes.changed() => {}
                                // A request that waits for its record is decided now.
                                () = tokio::time::sleep_until(place_by.unwrap_or_else(Instant::now)), if place_by.is_some() => {
                                    self.events.send(ProviderEvent::AgentsChanged).await?;
                                }
                                control = controls.recv() => match control {
                                    Some(Control::Close) | None => {
                                        self.refuse_asked();
                                        closing = true;
                                        break false;
                                    }
                                    Some(Control::Interrupt(turn)) if turn == id => {
                                        self.events.send(ProviderEvent::Interrupted(id)).await?;
                                        break false;
                                    }
                                    Some(Control::SetTitle(name)) => title = Some(name),
                                    // A sub-agent can still ask and be stopped.
                                    Some(Control::Approval(dispatch)) => self.reply(dispatch)?,
                                    Some(Control::Interrupt(_)) => {}
                                    _ => return Err(unexpected_control().into()),
                                },
                                incoming = self.receive("before turn/start") => {
                                    self.handle(incoming?, None).await?;
                                    if self.drifted() { break false; }
                                },
                                result = &mut checked => {
                                    result?;
                                    break true;
                                }
                            }
                            self.sweep(None).await?;
                        };
                        if send {
                            let params = json!({
                                "threadId": self.thread,
                                "input": [{"type":"text", "text":text}],
                            });
                            let usage = self.events.collect_usage.then(|| {
                                let baseline = self.resume_usage.take()
                                    .map_or(self.empty_baseline, |resume| resume.totals.final_totals());
                                ThreadUsage::new(baseline)
                            });
                            let (start, revoked) = self.writer.turn_start(params, Arc::clone(self.events), id).map_err(write_failure)?;
                            self.interactive_usage.start();
                            turn = Some(Turn {
                                id, start: Some(start), start_by: Some(control_deadline(hook_label!("codex-turn-start"))),
                                revoked: Some(revoked),
                                usage,
                                ..Turn::default()
                            });
                        }
                        if let Some(title) = title.filter(|_| !closing && !self.drifted()) { self.rename(title)?; }
                    }
                    Some(Control::Interrupt(id)) if turn.as_ref().is_some_and(|turn| turn.id == id) => {
                        turn.as_mut().unwrap().interrupt = true;
                        #[cfg(debug_assertions)]
                        if let Some(dir) = crate::base::hooks::exit_gate_directory("codex-turn-prefix") {
                            let _ = crate::base::hooks::touch(&dir.join("interrupt-held"));
                        }
                    }
                    Some(Control::Interrupt(id)) if self.drifted() && turn.is_none() => {
                        // Drift can stop a send before there is a native turn to interrupt.
                        self.events.send(ProviderEvent::Interrupted(id)).await?;
                    }
                    // A stop with no running turn covers only the sub-agents.
                    Some(Control::Interrupt(_)) => {}
                    Some(Control::SetTitle(title)) => self.rename(title)?,
                    Some(Control::Approval(dispatch)) => self.reply(dispatch)?,
                    Some(Control::Close) | None => {
                        self.refuse_asked();
                        closing = true;
                    }
                    _ => return Err(unexpected_control().into()),
                },
                incoming = self.receive("session") => {
                    self.handle(incoming?, turn.as_mut().or(ended.as_mut())).await?;
                },
            }
            if let Some(active) = turn.as_mut() {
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
                    if let Some(directory) = &writer_gate {
                        let _ = crate::base::hooks::touch(&directory.join("interrupt-enqueued"));
                    }
                }
                if let Some(event) = active.finished() {
                    let failure = active
                        .failure
                        .take()
                        .filter(|_| active.outcome == Some("failed"));
                    let done = turn.take();
                    if self.configured {
                        ended = done;
                    }
                    self.events.send(event).await?;
                    if let Some(failure) = failure {
                        self.events.send(ProviderEvent::Failed(failure)).await?;
                    }
                }
            }
            // After the parent, so that a stop interrupts it first.
            self.sweep(turn.as_ref().or(ended.as_ref())).await?;
        }
    }

    fn reply(&mut self, dispatch: approval::Dispatch) -> Result<()> {
        let pending = self.pending.get(&dispatch.reply.key.request).cloned();
        self.writer
            .approval(Arc::clone(self.events), dispatch, pending)
            .map_err(write_failure)
    }

    fn rename(&mut self, title: String) -> Result<()> {
        let id = self.request("thread/name/set", self.name_params(&title))?;
        self.rename = Some(Rename {
            id,
            title,
            deadline: Instant::now() + CONTROL_TIMEOUT,
        });
        Ok(())
    }

    pub(super) fn update_title(&mut self, title: Value, set: bool) -> Value {
        self.title = title;
        self.title_set = set;
        json!({"title":self.title,"title_source":self.title_source()})
    }
}
