//! One process's stream: startup and the state it reports.

use super::*;

pub(super) fn read_failure(error: transport::ReadError) -> Error {
    match error {
        transport::ReadError::Io(error) => error.into(),
        _ => codec::invalid().into(),
    }
}

/// Classify the diagnostics of an error result.
pub(super) fn result_failure(frame: &Value) -> Option<Failure> {
    frame["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(frame["result"].as_str())
        .find_map(recognized_error)
}

pub(super) fn connection_closed() -> Failure {
    Failure::new("provider_error", "The Claude session connection closed.")
}

impl<'a> Connection<'a> {
    pub(super) fn new(
        settings: &'a Settings,
        events: &'a Arc<ProviderEvents>,
        store: &'a Store,
        pinned: bool,
        stdin: impl transport::Input,
        stdout: ChildOutput,
    ) -> Self {
        Self {
            app: None,
            deferred: Vec::new(),
            configured_turn: configured::Turn::default(),
            settings,
            events,
            store,
            pinned,
            writer: transport::Writer::new(stdin, WRITE_QUEUE, "Claude", "claude-approval-write").watching_stops(events),
            prompt_gate: Arc::new(transport::PromptGate::new(settings.resume.as_deref())),
            reader: transport::Reader::new(BufReader::new(stdout)),
            workspace: crate::session::approval::filesystem::Workspace::retain(Path::new(
                &settings.cwd,
            ))
            .ok(),
            native_id: settings.resume.clone(),
            model: None,
            title: settings.title.clone(),
            rename: None,
            rename_builtin: false,
            compact_proof: Default::default(),
            records: Default::default(),
            compact_reported: None,
            pending_commands: None,
            prompt_ids: PromptIds::default(),
            result_ids: HashSet::new(),
            rename_notice_ids: HashSet::new(),
            effort: if settings.configured.is_some() {
                None
            } else {
                settings.selection.effort.clone()
            },
            turn: None,
            turns: Default::default(),
            stop_repeats: 0,
            cleared: Default::default(),
            output: events::Events::default(),
            context: Default::default(),
            asked: BTreeMap::new(),
            pending: HashMap::new(),
            attest_by: None,
            verification: None,
            prompt: None,
            attested: false,
            ready: false,
            failed: false,
        }
    }

    pub(super) async fn exchange(
        mut self,
        controls: &mut mpsc::Receiver<Control>,
        startup: Instant,
        initialized: &AtomicBool,
    ) -> Result<Next> {
        // Nothing is granted to a new process before it is verified.
        self.events.ledger(|ledger| ledger.verifying());
        let deadline = startup.min(control_deadline(hook_label!("claude-initialize")));
        let initialization = tokio::select! {
            biased;
            command = controls.recv() => {
                if !matches!(command, Some(Control::Close) | None) {
                    return Err(codec::invalid().into());
                }
                self.writer.finish().await?;
                return Ok(Next::Close);
            }
            result = timeout_at(deadline, async {
                if self.app.is_some() {
                    self.initialize_app().await
                } else {
                    self.initialize(startup).await
                }
            }) => match result {
                Ok(result) => result,
                Err(_) if Instant::now() >= startup => return Err(Failure::timeout().into()),
                Err(_) => return Err(Failure::new("provider_error", "Claude did not answer initialize.")
                    .into()),
            }
        };
        match initialization {
            Ok(()) => {
                process::check_deadline(startup)?;
                initialized.store(true, Ordering::Relaxed);
            }
            // Startup control refusals already queued on a writable child must flush.
            Err(error) if error.code() == Some("unsupported_setting") => self.fail(error).await?,
            Err(error) => return Err(error),
        }
        self.drive(controls).await
    }

    pub(super) fn send(&self, frame: Value) -> Result<()> {
        self.writer
            .send(frame)
            .map_err(|error| connection_closed().from_write(error.kind()).into())
    }

    pub(super) async fn read(&mut self) -> Result<Value> {
        tokio::select! {
            biased;
            error = self.writer.failure() => Err(error.into()),
            frame = self.reader.next() => frame.map_err(read_failure)?.ok_or_else(|| connection_closed().ended(true).into()),
        }
    }

    async fn initialize(&mut self, startup: Instant) -> Result<()> {
        self.send(codec::control("initialize", "initialize"))?;
        loop {
            // Startup records pass the same check as every later one.
            let frame = self.read().await?;
            let Some(frame) = self.admit(frame, false).await? else {
                continue;
            };
            match frame["type"].as_str() {
                Some("control_response") => {
                    let response = &frame["response"];
                    if response["request_id"] != "initialize" {
                        return Err(codec::invalid().into());
                    }
                    if response["subtype"] == "error" {
                        let failure = response["error"]
                            .as_str()
                            .and_then(recognized_error)
                            .unwrap_or_else(|| {
                                Failure::new("provider_error", "Claude rejected initialization.")
                            });
                        return Err(failure.into());
                    }
                    let body = response["response"]
                        .as_object()
                        .filter(|_| response["subtype"] == "success")
                        .ok_or_else(codec::invalid)?;
                    let mode = body.get("current_permission_mode");
                    if self.settings.requires_initialize_mode() || mode.is_some() {
                        check_mode(&self.settings.mode, mode.unwrap_or(&Value::Null))?;
                    }
                    let commands = body.get("commands").unwrap_or(&Value::Null);
                    self.rename_builtin = codec::supports_builtin(commands, "rename");
                    self.compact_proof.initialized(commands);
                    return Ok(());
                }
                Some("control_request") => {
                    self.approval(frame, false, false).await?;
                }
                Some("system") if frame["subtype"] == "commands_changed" => {
                    self.observe_commands(&frame)
                }
                Some("system") if frame["subtype"] == "init" => {
                    self.observe_init(&frame, startup)?;
                    self.publish_inventory(&frame).await?;
                }
                Some("system") if frame["subtype"] == "status" => {
                    self.observe_status(&frame)?;
                }
                _ => {}
            }
        }
    }

    pub(super) fn report(&self, state: &str) -> Value {
        json!({
            "native_session_id":self.native_id, "state":state, "approval_mode":self.settings.mode,
            "model":self.model, "cwd":self.settings.cwd, "title":self.title,
            "title_source":if self.title.is_some() { "set" } else { "unknown" },
        })
    }

    pub(super) fn can_reopen(&self) -> Option<u64> {
        // Claude's stdio init may omit effort. With no explicit or reported
        // value, reopen delegates the choice to Claude as the first launch did.
        (self.attested && self.model.is_some()).then_some(0)
    }

    pub(super) async fn report_ready(&mut self) -> Result<()> {
        let state = if self.attested {
            "attested"
        } else {
            "awaiting_attestation"
        };
        self.report_commands().await?;
        self.events
            .send(ProviderEvent::Ready(self.report(state), self.can_reopen()))
            .await?;
        self.ready = true;
        Ok(())
    }
}
