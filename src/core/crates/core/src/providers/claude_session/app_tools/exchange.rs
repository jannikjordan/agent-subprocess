//! The exchange of a one-shot turn: its pipes and the loop over them.

use super::*;
use super::turn::count_informational;
use crate::providers::session_events::PromptIds;

/// The pipes of an exchange and what it has counted so far.
struct Stream<R> {
    // Fields drop in this order, which is the order the pipes are let go.
    receipt: Option<transport::PromptReceipt>,
    gate: Arc<transport::PromptGate>,
    output: transport::Reader<BufReader<R>, Value>,
    input: Option<transport::Writer>,
    prompt_id: String,
    answer_bytes: usize,
    ignored: u32,
}

impl<R> Stream<R> {
    fn send(&self, frame: Value) -> Result<()> {
        Ok(self.input.as_ref().unwrap().send(frame)?)
    }
}

impl Turn<'_> {
    pub(super) async fn exchange(
        &mut self,
        stdin: impl transport::Input,
        stdout: impl AsyncRead + Unpin,
    ) -> Result<()> {
        let mut stream = self.begin(stdin, stdout)?;
        let startup = self.startup;
        loop {
            self.advance(&mut stream).await?;
            let wake = self.wake(&stream);
            tokio::select! {
                biased;
                () = self.stop.wait() => return Err(Failure::cancelled().into()),
                () = sleep_until(self.deadline) => return Err(Failure::timeout().into()),
                () = sleep_until(wake) => {}
                accepted = poll_fn(|cx| stream.receipt.as_mut().unwrap().started(cx)), if stream.receipt.is_some() => {
                    if !accepted {
                        return Err(Failure::protocol("Claude app_tools prompt release was withdrawn.").into());
                    }
                    stream.receipt.take();
                    self.guard.prompted(stream.prompt_id.clone())?;
                }
                failure = async { stream.input.as_mut().unwrap().failure().await }, if stream.input.is_some() => return Err(failure.into()),
                reply = self.replies.recv(), if !self.guard.ended() => {
                    let reply = reply.ok_or_else(|| server_error(true))?;
                    if let Some(answer) = self.guard.reply(reply) {
                        stream.send(answer)?;
                    }
                }
                frame = poll_fn(|cx| stream.gate.poll_stdout(&mut stream.output, cx)) => {
                    let Some(frame) = frame.map_err(read_failure)? else {
                        stream.gate.attest(transport::Attestation::Failed, None);
                        return self.stdout_closed();
                    };
                    let step = self.receive(&frame, &stream)?;
                    self.apply(step, &frame, &mut stream, startup).await?;
                }
            }
        }
    }

    /// Open stdin with the first control request and report the start.
    fn begin<R: AsyncRead + Unpin>(
        &mut self,
        stdin: impl transport::Input,
        stdout: R,
    ) -> Result<Stream<R>> {
        let input = Some(transport::Writer::new(
            stdin,
            CONTROL_QUEUE,
            "Claude",
            "claude-approval-write",
        ));
        let output = transport::Reader::new(BufReader::new(stdout));
        let gate = Arc::new(transport::PromptGate::new(None));
        gate.attest(transport::Attestation::Pending, None);
        let written = input.as_ref().unwrap().enqueue_for_flush(self.guard.begin())?;
        self.guard.sent(written);
        self.writer.event(RunEvent::Plain(EventKind::Started, None));
        Ok(Stream {
            receipt: None,
            gate,
            output,
            input,
            prompt_id: PromptIds::default().next(),
            answer_bytes: 0,
            ignored: 0,
        })
    }

    /// What is due before the next wait.
    async fn advance<R>(&mut self, stream: &mut Stream<R>) -> Result<()> {
        // An attested prompt still has to start before the startup deadline.
        if stream.receipt.is_some() && Instant::now() >= self.startup {
            return Err(startup_unattested()
            .into());
        }
        if let Some(request) = self.guard.tick(self.replies.is_closed())? {
            let written = stream.input.as_ref().unwrap().enqueue_for_flush(request)?;
            self.guard.sent(written);
        }
        if self.guard.quiet()
            && let Some(mut input) = stream.input.take()
        {
            input.finish().await?;
        }
        Ok(())
    }

    /// When the loop has to look again without any input.
    fn wake<R>(&self, stream: &Stream<R>) -> Instant {
        [self.guard.wake(), stream.receipt.is_some().then_some(self.startup)]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(self.deadline)
            .min(self.deadline)
    }

    /// Check a frame and write the answers it asks for.
    fn receive<R>(&mut self, frame: &Value, stream: &Stream<R>) -> Result<Step> {
        if let Some(proof) = &self.guard.proof {
            proof.lifecycle(frame, &stream.prompt_id)?;
        }
        let mut answers = Vec::new();
        let lost = self.replies.is_closed();
        let step = self.guard.receive(frame, &mut answers, lost);
        observe_account(self.account, frame, step.as_ref().ok());
        let step = step?;
        if frame["type"] == "result" && matches!(step, Step::Record) {
            // This process gets no second turn.
            answers.extend(self.guard.end_writes());
        }
        // Stdin is closed once the finished turn needs no more replies.
        if let Some(input) = &stream.input {
            for answer in answers {
                input.send(answer)?;
            }
        }
        Ok(step)
    }

    /// Do what a checked frame means for the turn.
    async fn apply<R>(
        &mut self,
        step: Step,
        frame: &Value,
        stream: &mut Stream<R>,
        startup: Instant,
    ) -> Result<()> {
        match step {
            Step::Settled => {}
            Step::Notice => {
                count_informational(frame["type"].as_str().unwrap_or_default(), &mut stream.ignored)?;
            }
            Step::Ready(inventory) => {
                self.report_inventory(inventory);
                verify_store(&self.store, startup).await?;
                self.release_prompt(stream, startup)?;
            }
            Step::Opened(inventory) => {
                self.report_inventory(inventory);
                self.decoder.attest_app_init(frame["session_id"].as_str().unwrap(), frame["model"].as_str().unwrap());
                self.writer.event(RunEvent::Plain(EventKind::Activity, Some("turn_started".to_owned())));
            }
            Step::Late => {
                return Err(Failure::protocol("Claude sent a turn record after its terminal result.").into());
            }
            Step::Record => self.publish(frame, &mut stream.answer_bytes)?,
        }
        Ok(())
    }

    /// Queue the prompt. Its write is admitted only before a stop and the startup deadline.
    fn release_prompt<R>(&mut self, stream: &mut Stream<R>, startup: Instant) -> Result<()> {
        let stop = self.stop.clone();
        stream.gate.set_deadline(startup);
        stream.gate.attest(transport::Attestation::Verified, None);
        stream.receipt = Some(stream.input.as_ref().unwrap().guarded_prompt_with(
            codec::user(self.request.prompt.clone(), None, &stream.prompt_id),
            Arc::clone(&stream.gate),
            move |write| {
                stop.with_reason(|stop| {
                    (stop.is_none() && Instant::now() < startup).then(write)
                })
            },
        )?);
        Ok(())
    }

    fn report_inventory(&mut self, inventory: ToolInventory) {
        if self.request.inventory_events {
            self.writer
                .event(RunEvent::ToolInventory(inventory.clone()));
        }
        self.decoder.tool_inventory = Some(inventory);
    }

    fn publish(&mut self, frame: &Value, answer_bytes: &mut usize) -> Result<()> {
        let before = self.decoder.usage_summary;
        let raw = serde_json::to_vec(frame).map_err(|_| codec::invalid())?;
        if let Some((kind, value)) = self.decoder.decode(&raw)? {
            if matches!(kind, EventKind::AnswerSnapshot | EventKind::AnswerDelta) {
                crate::run::operation::check_answer_bytes(
                    value.len(),
                    crate::run::operation::MAX_ANSWER_BYTES - *answer_bytes,
                )?;
                *answer_bytes += value.len();
            }
            self.writer.event(RunEvent::Plain(kind, Some(value)));
        }
        if let Some(summary) = self
            .decoder
            .usage_summary
            .filter(|summary| Some(*summary) != before)
        {
            self.writer.event(RunEvent::Usage(summary));
        }
        Ok(())
    }

    fn stdout_closed(&self) -> Result<()> {
        if !self.guard.prompt_sent() {
            self.guard.proven_or_refused()?;
            return Err(server_error(false).into());
        }
        if self.guard.calls.pending() {
            return Err(Failure::protocol("Claude ended with pending app_tools calls.").into());
        }
        let Some(text) = &self.decoder.text else {
            return Err(self
                .decoder
                .error
                .clone()
                .filter(|_| !self.decoder.refused() || self.decoder.terminal)
                .unwrap_or_else(|| {
                    Failure::protocol("Claude ended without an app_tools terminal result.")
                })
                .into());
        };
        if text.trim().is_empty() && !self.guard.calls.any() {
            return Err(Failure::protocol(
                "Claude ended without a usable result and settled tool calls.",
            )
            .into());
        }
        Ok(())
    }
}
