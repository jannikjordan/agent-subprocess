//! What the CLI reports about itself, checked before a prompt.

use super::*;

impl<'a> Connection<'a> {
    pub(super) fn observe_effort(&mut self, value: &Value) -> Result<()> {
        // A provider report cannot replace the effort already pinned for this launch.
        let pinned = self.settings.selection.effort.as_deref().or_else(|| {
            self.effort
                .as_deref()
                .filter(|_| self.settings.generation > 1)
        });
        if !value.is_null() && pinned.is_some_and(|pinned| value.as_str() != Some(pinned)) {
            return Err(selection_mismatch().into());
        }
        if let Some(effort) = value.as_str().filter(|effort| super::is_token(effort)) {
            self.effort = Some(effort.to_owned());
        }
        Ok(())
    }

    fn reported_session_id<'f>(&self, frame: &'f Value) -> Result<&'f str> {
        let id = frame["session_id"]
            .as_str()
            .filter(|id| is_session_id(id))
            .ok_or_else(codec::invalid)?;
        if self
            .native_id
            .as_deref()
            .is_some_and(|expected| id != expected)
        {
            return Err(Failure::unsupported("Claude reported a different session ID.")
            .into());
        }
        Ok(id)
    }

    pub(super) fn observe_status(&self, frame: &Value) -> Result<()> {
        // The status stream also carries compaction updates without a mode.
        // The guard of an app-only session checks its own mode.
        if self.app.is_none()
            && let Some(mode) = frame.get("permissionMode")
        {
            check_mode(&self.settings.mode, mode)?;
            self.reported_session_id(frame)?;
        }
        Ok(())
    }

    pub(super) async fn publish_inventory(&mut self, frame: &Value) -> Result<()> {
        self.listed.observe(frame);
        self.report_commands().await?;
        if self.settings.configured.is_some()
            && let Some(inventory) = crate::rules::tool_inventory::ToolInventory::from_init(frame)
        {
            self.events
                .send(ProviderEvent::RunToolInventory(inventory))
                .await?;
        }
        Ok(())
    }

    pub(super) fn observe_init(&mut self, frame: &Value, deadline: Instant) -> Result<()> {
        if self.app.is_none() {
            check_mode(&self.settings.mode, &frame["permissionMode"])?;
        }
        if let Some(policy) = &self.settings.configured {
            policy.model(&frame["model"], &self.settings.selection)?;
            if frame["apiKeySource"] != "none" {
                return Err(Failure::new("subscription_required", "Claude configured runs require subscription authentication without an API key.").into());
            }
            if let Some(previous) = self.model.as_deref()
                && !frame["model"]
                    .as_str()
                    .is_some_and(|actual| configured::model_matches(previous, actual))
            {
                return Err(configured::model_mismatch(
                    previous,
                    frame["model"].as_str().unwrap_or("<invalid>"),
                )
                .into());
            }
            configured::init_metadata(frame)?;
        }
        if frame["cwd"].as_str().is_none_or(|cwd| {
            crate::system::platform::simplify(cwd.into()) != Path::new(&self.settings.cwd)
        }) {
            return Err(Failure::unsupported("Claude reported a different working directory.")
            .into());
        }
        let id = self.reported_session_id(frame).map_err(|error| {
            if error.code() == Some("protocol_error") {
                codec::invalid_field("system/init.session_id").into()
            } else {
                error
            }
        })?;
        let model = frame["model"]
            .as_str()
            .filter(|model| super::is_model_token(crate::providers::Provider::Claude, model));
        if self.settings.generation > 1 && self.settings.selection.model.as_deref() != model {
            return Err(selection_mismatch().into());
        }
        self.observe_effort(&frame["effort"])?;
        if self.verification.is_none() {
            self.prompt_gate
                .attest(transport::Attestation::Pending, None);
            self.events.ledger(|ledger| ledger.verifying());
            let store = self.store.clone();
            let events = Arc::clone(self.events);
            let id = id.to_owned();
            let claim_id = id.clone();
            let pinned = self.pinned;
            // A reset keeps the old claim until the new identity is published.
            let cleared = self.cleared.awaits_init();
            if cleared {
                self.cleared.attesting();
            }
            self.verification = Some(Box::pin(async move {
                let bind = store.clone();
                process::bounded_fs(
                    hook_label!("claude-store-attest"),
                    deadline,
                    STORE_FAILURE,
                    move || bind.bind(false, false),
                )
                .await?;
                if cleared {
                    events.switch_writer_claim(&claim_id, deadline).await?;
                } else {
                    events.confirm_writer_claim(&claim_id, deadline).await?;
                }
                process::bounded_fs(
                    hook_label!("claude-store-confirmed"),
                    deadline,
                    STORE_FAILURE,
                    move || verify_child_store(&store, pinned),
                )
                .await?;
                process::check_deadline(deadline)?;
                Ok(())
            }));
            self.native_id = Some(id);
            if !self.attested {
                self.model = model.map(str::to_owned);
            }
            // The verification future now owns the timeout while approval input stays live.
            self.attest_by = None;
        }
        if let Some(turn) = &mut self.turn {
            turn.initialized = true;
        }
        Ok(())
    }

    pub(super) async fn complete_verification(&mut self) -> Result<()> {
        // An early report claims the native ID before any user frame. A strict
        // startup still needs a first-turn report before exposing approvals.
        let configured = self.settings.configured.is_some();

        if !configured
            && self.settings.requires_initialize_mode()
            && !self.attested
            && self.turn.is_none()
        {
            return if self.ready {
                Ok(())
            } else {
                self.report_ready().await
            };
        }
        let first = !self.attested;
        let cleared = self.cleared.settled();
        if let Some((id, builtins)) = self.pending_commands.take() {
            let ours = id.is_some() && id == self.native_id;
            self.builtins = self.builtins.and(if ours { builtins } else { Default::default() });
            self.report_commands().await?;
        }
        self.attested = true;
        // The new identity is published before anything of its session.
        if cleared {
            self.events.send_cleared(self.report("attested"), self.can_reopen()).await?;
        }
        // Frames of the new session are read only now, as any other frame.
        for frame in std::mem::take(&mut self.deferred) {
            Box::pin(self.receive(frame, false)).await?;
        }
        if !self.ready {
            self.report_ready().await?;
        } else if first && !cleared {
            self.events
                .send(ProviderEvent::Attested(
                    self.report("attested"),
                    self.can_reopen(),
                ))
                .await?;
        }
        self.attest_by = None;
        self.events.ledger(|ledger| ledger.verified());
        // Held cards appear before the turn can be reported as finished.
        self.sweep().await
    }
}

fn selection_mismatch() -> Failure {
    Failure::unsupported(
        "Claude reported a model or effort that differs from the session's selection.",
    )
}
