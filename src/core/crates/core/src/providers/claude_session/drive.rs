//! The session loop: what the caller asks for and what the CLI says.

use crate::base::time::at;
use super::*;

enum ExchangeInput {
    Frame(std::result::Result<Option<Value>, transport::ReadError>),
    Checked(Result<()>),
    Written(bool),
}

pub(super) async fn checked(check: Option<&mut StoreCheck>) -> Result<()> {
    match check {
        Some(check) => check.await,
        None => std::future::pending().await,
    }
}

/// What one line, or the end, of stdout leaves the session loop to do.
enum Stdout {
    Open,
    /// It ended while a check still holds back what it said.
    Deferred,
    Ended,
}

/// The next of stdout, the prompt's write and its checks. No reader once stdout ended.
fn poll_io(
    cx: &mut std::task::Context<'_>,
    prompt_gate: &transport::PromptGate,
    reader: Option<&mut transport::Reader<BufReader<ChildOutput>, Value>>,
    prompt: &mut Option<Prompt>,
    verifying: bool,
) -> Poll<ExchangeInput> {
    if let Some(reader) = reader
        && let Poll::Ready(frame) = prompt_gate.poll_stdout(reader, cx)
    {
        return Poll::Ready(ExchangeInput::Frame(frame));
    }
    let Some(prompt) = prompt else {
        return Poll::Pending;
    };
    if let Some(write) = &mut prompt.write
        && let Poll::Ready(started) = write.receipt.started(cx)
    {
        return Poll::Ready(ExchangeInput::Written(started));
    }
    if let Some(check) = &mut prompt.store_check {
        let result = ready!(check.as_mut().poll(cx));
        prompt.store_check = None;
        return Poll::Ready(ExchangeInput::Checked(result));
    }
    if !verifying && let Some(check) = &mut prompt.policy_check {
        let result = ready!(check.as_mut().poll(cx));
        prompt.policy_check = None;
        return Poll::Ready(ExchangeInput::Checked(result));
    }
    Poll::Pending
}

impl<'a> Connection<'a> {
    pub(super) async fn drive(mut self, controls: &mut mpsc::Receiver<Control>) -> Result<Next> {
        if !self.failed && self.verification.is_none() {
            self.report_ready().await?;
        }
        let mut changed = self.events.approval_changes();
        let mut closing = false;
        let mut stdout_ended = false;
        loop {
            if let Err(error) = self.sweep().await {
                self.fail(error).await?;
            }
            if stdout_ended && self.verification.is_none() {
                return self.stdout_closed().await;
            }
            if closing && self.events.close_input(|| {}).await? {
                return self.finish_close().await;
            }
            let place_by = self.due_by();
            let attest_by = self.attest_by;
            let prompt_by = self.prompt.as_ref().map(|prompt| prompt.deadline);
            let rename_by = self.rename.as_ref().map(|rename| rename.deadline);
            self.dispatch_ready_prompt().await?;
            let verifying = self.verification.is_some();
            let free = !self.failed && !closing && self.turn.is_none() && self.rename.is_none() && self.prompt.is_none();
            let io = std::future::poll_fn(|cx| {
                let reader = (!stdout_ended).then_some(&mut self.reader);
                poll_io(cx, &self.prompt_gate, reader, &mut self.prompt, verifying)
            });
            tokio::select! {
                biased;
                error = self.writer.failure() => return Err(error.into()),
                command = controls.recv() => match command {
                    Some(Control::SetMode { mode, deadline }) if !self.failed && !closing && self.turn.is_none() => {
                        return self.reopen(mode, deadline).await;
                    }
                    command => closing = self.command(command, free, closing).await?,
                },
                Ok(()) = changed.changed() => self.events.retain_live(self.settings.generation, &mut self.pending),
                result = checked(self.verification.as_mut()) => self.verified(result).await?,
                // The sweep at the top of the loop does the rest.
                () = at(place_by) => {}
                () = at(attest_by) => {
                    self.fail(Failure::unsupported("Claude did not attest the workspace.").into()).await?;
                }
                () = at(prompt_by) => {
                    self.fail(Failure::timeout().into()).await?;
                }
                () = at(rename_by) => {
                    self.fail(super::title::unconfirmed_title().into()).await?;
                }
                input = async { self.app.as_mut().unwrap().input().await }, if self.app.is_some() => {
                    if let Err(error) = self.app_input(input).await {
                        self.fail(error).await?;
                    }
                }
                input = io => match input {
                    ExchangeInput::Checked(Ok(())) => {}
                    ExchangeInput::Checked(Err(error)) => self.fail(error).await?,
                    ExchangeInput::Written(written) => self.input_written(written).await?,
                    ExchangeInput::Frame(frame) => match self.frame_read(frame, closing).await? {
                        Stdout::Open => {}
                        Stdout::Deferred => stdout_ended = true,
                        Stdout::Ended => return self.stdout_closed().await,
                    },
                },
            }
        }
    }

    /// Close stdin and, on a configured run, read what the CLI still says.
    async fn finish_close(&mut self) -> Result<Next> {
        self.writer.finish().await?;
        if self.settings.configured.is_some() {
            configured::drain(
                &mut self.reader,
                &mut self.configured_turn,
                self.native_id.as_deref(),
                self.model.as_deref(),
                configured::UsageAuthority::new(self.attested, self.native_id.as_deref(), self.events),
                &self.result_ids,
                self.events
                    .graceful_close_deadline()
                    .unwrap_or_else(|| Instant::now() + CONTROL_TIMEOUT),
            )
            .await?;
        }
        Ok(Next::Close)
    }

    /// Send the waiting prompt once none of its checks is open.
    async fn dispatch_ready_prompt(&mut self) -> Result<()> {
        if self.verification.is_none()
            && self.prompt.as_ref().is_some_and(|prompt| {
                prompt.store_check.is_none() && prompt.policy_check.is_none()
            })
        {
            self.dispatch_prompt().await?;
        }
        Ok(())
    }

    /// End this process so that the next one starts in another mode.
    async fn reopen(&mut self, mode: String, deadline: Instant) -> Result<Next> {
        // Also a run reported since an accepted plan.
        self.events.ledger(|ledger| ledger.process_ended());
        self.sweep().await?;
        let id = self.native_id.take().ok_or_else(codec::invalid)?;
        let selection = ModelSelection { model: self.model.take(), effort: self.effort.take() };
        self.prompt = None;
        self.writer.finish().await?;
        let title = self.title.take();
        Ok(Next::Reopen { mode, deadline, id, selection, title })
    }

    /// Do what one command of the session asks. Returns whether it is closing.
    async fn command(&mut self, command: Option<Control>, free: bool, mut closing: bool) -> Result<bool> {
        match command {
            Some(Control::Send { turn, text }) if free => self.queue_input(Input::Turn(turn, text), hook_label!("claude-first-prompt-store"), hook_label!("claude-attestation")),
            Some(Control::Compact { turn }) if free => self.request_compaction(turn).await?,
            Some(Control::SetTitle(title)) if !self.failed && !closing => self.rename(title).await?,
            Some(Control::Interrupt(id)) => {
                if let Err(error) = self.interrupt(id).await {
                    self.fail(error).await?;
                }
            }
            Some(Control::Approval(dispatch)) => {
                let input = self.pending.get(&dispatch.reply.key.request).cloned();
                self.writer.approval(Arc::clone(self.events), dispatch, move |reply| {
                    input.as_ref().map(|input| codec::reply(input.as_deref(), reply))
                })?;
            }
            Some(Control::Close) | None => closing = self.begin_close().await?,
            _ => return Err(codec::invalid().into()),
        }
        Ok(closing)
    }

    /// Withdraw everything that waits. Returns whether stdin may close.
    async fn begin_close(&mut self) -> Result<bool> {
        self.prompt_gate.attest(transport::Attestation::Failed, None);
        self.observe_prompt_start().await?;
        self.verification = None;
        self.prompt = None;
        self.refuse_all().await?;
        let _ = self.refuse_asked(); // A closed pipe leaves nothing to answer.
        self.close_app().await?;
        Ok(self.context.close())
    }

    /// The store check of the attested workspace finished.
    async fn verified(&mut self, result: Result<()>) -> Result<()> {
        self.verification = None;
        if let Err(error) = result {
            self.fail(error).await?;
        } else if let Err(error) = self.complete_verification().await {
            // Not `?`: `fail` refuses what still waits.
            self.fail(error).await?;
        } else {
            if let Some(prompt) = &mut self.prompt {
                prompt.policy_check = check_prompt_policy(self.settings.configured.as_ref());
            }
            self.prompt_gate.attest(transport::Attestation::Verified, self.native_id.as_deref());
            self.finish_turn().await?;
        }
        Ok(())
    }

    /// Take one line of stdout, or its end.
    async fn frame_read(
        &mut self,
        frame: std::result::Result<Option<Value>, transport::ReadError>,
        closing: bool,
    ) -> Result<Stdout> {
        self.observe_prompt_start().await?;
        let Some(frame) = frame.map_err(read_failure)? else {
            if self.settings.configured.is_some() && !self.failed
                && self.verification.is_some()
            {
                // Terminal frames may still be deferred behind the bounded
                // writer check. Remember EOF without accepting an unverified answer.
                return Ok(Stdout::Deferred);
            }
            return Ok(Stdout::Ended);
        };
        let received = async {
            if self.app.is_none() || self.app_frame(&frame).await? {
                self.receive(frame, closing).await?;
            }
            Ok(())
        };
        if let Err(error) = received.await {
            self.fail(error).await?;
        }
        Ok(Stdout::Open)
    }

    /// The next time at which the ledger or a wait for a sign needs a sweep.
    fn due_by(&mut self) -> Option<Instant> {
        let placed = self.events.ledger(|ledger| ledger.deadline());
        placed.into_iter().chain(self.turns.deadline()).min()
    }

    async fn stdout_closed(mut self) -> Result<Next> {
        self.prompt = None;
        if self.settings.configured.is_some()
            && !self.failed
            && self.attested
            && self.turn.is_none()
            && self.verification.is_none()
            && self.configured_turn.failure.is_none()
            && self
                .configured_turn
                .terminal
                .as_ref()
                .is_some_and(|frame| frame["subtype"] == "success" && frame["is_error"] == false)
        {
            // EOF can beat the worker's Close after a completed turn.
            // Use the bounded exit verdict instead of a connection error.
            self.writer.finish().await?;
            return Ok(Next::Close);
        }
        if self.failed {
            // Stdout EOF leaves stdin writable for queued refusals.
            self.writer.finish().await?;
        }
        Err(connection_closed().ended(true).into())
    }
}
