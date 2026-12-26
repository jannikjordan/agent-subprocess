//! The exchange of a one-shot turn and the checks of what Claude reports.

use super::*;

pub(super) struct Turn<'a> {
    pub(super) request: &'a RunFrame,
    pub(super) writer: &'a Writer,
    pub(super) decoder: &'a mut Decoder,
    pub(super) account: &'a mut Evidence,
    pub(super) stop: &'a Stop,
    pub(super) deadline: Instant,
    pub(super) startup: Instant,
    pub(super) store: Store,
    pub(super) guard: Guard<'a>,
    pub(super) replies: server::Replies,
}

#[derive(Default)]
pub(super) struct Control {
    next_id: u64,
    pub(super) outstanding: Option<(String, &'static str, Instant)>,
}

impl Control {
    pub(super) fn request(&mut self, subtype: &'static str, deadline: Instant) -> Value {
        self.next_id += 1;
        let id = format!("app-tools-{}", self.next_id);
        let frame = codec::control(&id, subtype);
        self.outstanding = Some((id, subtype, deadline));
        frame
    }

    pub(super) fn overdue(&self) -> bool {
        matches!(&self.outstanding, Some((_, _, by)) if Instant::now() >= *by)
    }

    pub(super) fn reply<'a>(&mut self, frame: &'a Value) -> Result<(&'static str, &'a Value)> {
        let Some((id, subtype, _)) = self.outstanding.take() else {
            return Err(Failure::protocol("Claude sent an unsolicited control reply.").into());
        };
        let response = &frame["response"];
        if response["request_id"] != id {
            return Err(Failure::protocol("Claude sent an uncorrelated control reply.").into());
        }
        if response["subtype"] != "success" {
            let code = response["error_code"]
                .as_str()
                .or_else(|| response["error"]["code"].as_str());
            if let Some(reason) = match code {
                Some("managed_mcp_conflict") => Some("managed_mcp_conflict"),
                Some("mcp_sideload_disabled") => Some("mcp_sideload_disabled"),
                Some("mcp_server_filtered") => Some("mcp_server_filtered"),
                _ => None,
            } {
                return Err(policy_failure(
                    reason,
                    "Claude reported a policy conflict with the app MCP launch.",
                )
                .into());
            }
            return Err(unsupported(
                "Claude rejected the app_tools startup or inventory control request.",
            )
            .into());
        }
        let body = &response["response"];
        if !body.is_object() {
            return Err(
                Failure::protocol("Claude sent a malformed app_tools control reply.").into(),
            );
        }
        Ok((subtype, body))
    }
}

impl Turn<'_> {
    pub(super) async fn exchange(
        &mut self,
        stdin: impl transport::Input,
        stdout: impl AsyncRead + Unpin,
    ) -> Result<()> {
        let mut input = Some(transport::Writer::new(
            stdin,
            CONTROL_QUEUE,
            "Claude",
            "claude-approval-write",
        ));
        let mut output = transport::Reader::<_, Value>::new(BufReader::new(stdout));
        let gate = Arc::new(transport::PromptGate::new(None));
        gate.attest(transport::Attestation::Pending, None);
        input.as_ref().unwrap().send(self.guard.begin())?;
        self.writer.event(RunEvent::Plain(EventKind::Started, None));
        let mut receipt: Option<transport::PromptReceipt> = None;
        let prompt_id = crate::providers::session_events::PromptIds::default().next();
        let mut answer_bytes = 0;
        let mut ignored = 0;
        let startup = self.startup;
        loop {
            // An attested prompt still has to start before the startup deadline.
            if receipt.is_some() && Instant::now() >= startup {
                return Err(unsupported(
                    "Claude did not attest app_tools before the startup deadline.",
                )
                .into());
            }
            if let Some(request) = self.guard.tick(self.replies.is_closed())? {
                input.as_ref().unwrap().send(request)?;
            }
            if self.guard.quiet()
                && let Some(mut input) = input.take()
            {
                input.finish().await?;
            }
            let wake = [self.guard.wake(), receipt.is_some().then_some(startup)]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(self.deadline)
                .min(self.deadline);
            tokio::select! {
                biased;
                () = self.stop.wait() => return Err(Failure::cancelled().into()),
                () = sleep_until(self.deadline) => return Err(Failure::timeout().into()),
                () = sleep_until(wake) => {}
                accepted = poll_fn(|cx| receipt.as_mut().unwrap().started(cx)), if receipt.is_some() => {
                    if !accepted {
                        return Err(Failure::protocol("Claude app_tools prompt release was withdrawn.").into());
                    }
                    receipt.take();
                    self.guard.prompted(prompt_id.clone())?;
                }
                failure = async { input.as_mut().unwrap().failure().await }, if input.is_some() => return Err(failure.into()),
                reply = self.replies.recv(), if !self.guard.ended() => {
                    let reply = reply.ok_or_else(|| server_error(true))?;
                    if let Some(answer) = self.guard.reply(reply) {
                        input.as_ref().unwrap().send(answer)?;
                    }
                }
                frame = poll_fn(|cx| gate.poll_stdout(&mut output, cx)) => {
                    let Some(frame) = frame.map_err(read_failure)? else {
                        gate.attest(transport::Attestation::Failed, None);
                        return self.stdout_closed();
                    };
                    let mut answers = Vec::new();
                    let lost = self.replies.is_closed();
                    let step = self.guard.receive(&frame, &mut answers, lost);
                    observe_account(self.account, &frame, step.as_ref().ok());
                    let step = step?;
                    if frame["type"] == "result" && matches!(step, Step::Record) {
                        // This process gets no second turn.
                        answers.extend(self.guard.end_writes());
                    }
                    // Stdin is closed once the finished turn needs no more replies.
                    if let Some(input) = &input {
                        for answer in answers {
                            input.send(answer)?;
                        }
                    }
                    match step {
                        Step::Settled => {}
                        Step::Notice => {
                            count_informational(frame["type"].as_str().unwrap_or_default(), &mut ignored)?;
                        }
                        Step::Ready(inventory) => {
                            self.report_inventory(inventory);
                            verify_store(&self.store, startup).await?;
                            let stop = self.stop.clone();
                            gate.set_deadline(startup);
                            gate.attest(transport::Attestation::Verified, None);
                            receipt = Some(input.as_ref().unwrap().guarded_prompt_with(
                                codec::user(self.request.prompt.clone(), None, &prompt_id),
                                Arc::clone(&gate),
                                move |write| {
                                    stop.with_reason(|stop| {
                                        (stop.is_none() && Instant::now() < startup).then(write)
                                    })
                                },
                            )?);
                        }
                        Step::Opened(inventory) => {
                            self.report_inventory(inventory);
                            self.decoder.attest_app_init(frame["session_id"].as_str().unwrap(), frame["model"].as_str().unwrap());
                            self.writer.event(RunEvent::Plain(EventKind::Activity, Some("turn_started".to_owned())));
                        }
                        Step::Late => {
                            return Err(Failure::protocol("Claude sent a turn record after its terminal result.").into());
                        }
                        Step::Record => self.publish(&frame, &mut answer_bytes)?,
                    }
                }
            }
        }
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

pub(super) fn count_informational(kind: &str, ignored: &mut u32) -> Result<()> {
    // A long healthy run sends any number of heartbeats.
    *ignored += u32::from(kind != "keep_alive");
    if *ignored > max_ignored() {
        return Err(Failure::protocol("Claude sent too many informational app_tools records.").into());
    }
    Ok(())
}

/// The status check admitted a subscription, and a checked `system/init` shows
/// that this process uses it.
pub(super) fn observe_account(account: &mut Evidence, frame: &Value, step: Option<&Step>) {
    if contradicts_account(frame) {
        account.revoke();
    } else if matches!(step, Some(Step::Opened(_))) {
        account.confirm(None);
    }
}

/// Whether Claude reports an API key or rejects the sign-in, in any phase.
pub(super) fn contradicts_account(frame: &Value) -> bool {
    let failure = match frame["type"].as_str() {
        Some("system") => return frame["subtype"] == "init" && frame["apiKeySource"] != "none",
        Some("assistant") => configured::assistant_error(&frame["error"]),
        Some("result") if frame["is_error"] == true => result_failure(frame),
        _ => None,
    };
    failure.is_some_and(|failure| crate::account::auth::invalidates_source(failure.code))
}

/// Whether a record takes part in the turn or controls it. Claude adds other
/// records at any time and in any phase. They only inform a user interface.
pub(super) fn carries_turn(kind: &str, frame: &Value) -> bool {
    match kind {
        "assistant" | "user" | "stream_event" | "result" | "tool_progress" | "tool_use_summary" => {
            true
        }
        // A background task is tool activity.
        "system" => frame["subtype"]
            .as_str()
            .is_some_and(|subtype| subtype == "init" || subtype.starts_with("task_")),
        _ => kind.starts_with("control_"),
    }
}

pub(super) fn check_mode(frame: &Value) -> Result<()> {
    if frame
        .get("permissionMode")
        .is_some_and(|mode| mode != "dontAsk")
    {
        return Err(mismatch("Claude reported a different app_tools permission mode.").into());
    }
    Ok(())
}

/// The CLI names a control-channel server's origin `sdk` or `dynamic`, or omits it.
fn relayed_origin(origin: Option<&str>) -> bool {
    matches!(origin, None | Some("sdk" | "dynamic"))
}

pub(super) fn check_provenance(server: &Value, name: &str) -> Result<()> {
    let differs =
        |value: Option<&Value>, expected: &str| value.is_some_and(|value| value != expected);
    let launch = server.get("config");
    if differs(server.get("transport"), "sdk")
        || server
            .get("scope")
            .is_some_and(|scope| scope.is_null() || !relayed_origin(scope.as_str()))
        || launch.is_some_and(|launch| {
            !launch.is_object()
                || differs(launch.get("type"), "sdk")
                || differs(launch.get("name"), name)
        })
    {
        return Err(mismatch("Claude reported different app MCP launch metadata.").into());
    }
    Ok(())
}

pub(super) fn status_matches(inventory: &ToolInventory, config: &Config, active: bool) -> Result<bool> {
    let mut seen = HashSet::new();
    let mut connected = true;
    for server in &inventory.mcp_servers {
        let expected = config.servers.iter().find(|(name, _)| *name == server.name);
        let Some((_, expected)) = expected
            .filter(|_| seen.insert(&server.name) && relayed_origin(server.source.as_deref()))
        else {
            return Err(
                mismatch("Claude reported an unexpected app MCP server provenance.").into(),
            );
        };
        match server.status.as_str() {
            "pending" if !active => {
                connected = false;
                continue;
            }
            "failed" | "disconnected" | "needs-auth" | "pending" => {
                return Err(server_error(active).into());
            }
            "connected" => {}
            _ => {
                return Err(
                    Failure::protocol("Claude reported an unknown MCP server status.").into(),
                );
            }
        }
        let tools = server.tools.as_deref().ok_or_else(|| {
            Failure::protocol("Claude did not report the connected app MCP tools.")
        })?;
        if !same_names(tools, &expected.allowed_tools) {
            return Err(mismatch(
                "Claude reported app MCP tools outside the exact requested inventory.",
            )
            .into());
        }
    }
    if seen.len() != config.servers.len() {
        if active {
            return Err(mismatch("Claude did not report the requested app MCP servers.").into());
        }
        return Ok(false);
    }
    Ok(connected)
}
