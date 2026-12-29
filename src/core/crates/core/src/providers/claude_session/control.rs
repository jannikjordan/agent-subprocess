//! Failure and interrupt: nothing is granted after either.

use super::*;

impl<'a> Connection<'a> {
    pub(super) async fn fail(&mut self, error: Error) -> Result<()> {
        let error = if self.settings.configured.is_some() {
            let first = self
                .configured_turn
                .failure
                .get_or_insert_with(|| error.into_failure());
            Error::from(first.clone())
        } else {
            error
        };
        self.prompt_gate
            .attest(transport::Attestation::Failed, None);
        // Before any await: no queued allow may be written from here on.
        self.events.stop_grants(u64::MAX);
        self.observe_prompt_start().await?;
        #[cfg(debug_assertions)]
        if let Some(directory) = crate::base::hooks::exit_gate_directory("claude-prompt-write") {
            let _ = crate::base::hooks::touch(&directory.join("prompt-revoked"));
        }
        if self.settings.configured.is_some() && !self.failed {
            self.deferred.clear();
            if let Some(turn) = &self.turn {
                self.interrupt(turn.id).await?;
            }
        }
        self.close_app().await?;
        self.failed = true;
        self.verification = None;
        self.prompt = None;
        self.rename = None;
        let refusals = self.refuse_all().await;
        // Also what a sweep that stopped half way left behind. A closed pipe
        // leaves nothing to answer.
        let _ = self.refuse_asked();
        self.events
            .send(ProviderEvent::Failed(error.into_failure()))
            .await?;
        refusals
    }

    pub(super) async fn interrupt(&mut self, id: u64) -> Result<()> {
        if self
            .prompt
            .as_ref()
            .is_some_and(|prompt| matches!(prompt.input, Input::Turn(turn, _) if turn == id))
        {
            let started = self
                .prompt
                .as_mut()
                .and_then(|prompt| prompt.write.as_mut())
                .is_some_and(|write| write.receipt.cancel());
            self.input_written(started).await?;
        }
        // The driver closed or stopped what this turn covers.
        self.attest_by = None;
        self.sweep().await?;
        // Nothing held may be asked after the stop.
        self.drop_held(None)?;
        // The app's stop covers a turn of the CLI's own too.
        if let attribution::Lane::Cli(cli) = &mut self.turns.lane {
            cli.interrupted = true;
        }
        if let Some(turn) = self.turn.as_mut().filter(|turn| turn.id == id) {
            if turn.interrupt.is_some() {
                return Ok(());
            }
            let request = format!("interrupt-{id}");
            turn.interrupt = Some(request.clone());
            // Nothing else would end a turn that waits for its own `init`.
            if self.turns.init_by.take().is_some() {
                turn.outcome = Some("interrupted");
            }
            // The interrupt covers the sub-agents too.
            let withdrawn = self.app_interrupted(&request);
            self.send(codec::control(&request, "interrupt"))?;
            let awaited = self
                .events
                .ledger(|ledger| ledger.interrupt_sent(None, Instant::now()));
            self.send_all(withdrawn)?;
            if awaited {
                self.events.send(ProviderEvent::AgentsChanged).await?;
            }
        } else if self.turns.cli_turn().is_some() {
            // The turn of the CLI's own ends with its result.
            self.send(codec::control(&format!("interrupt-{id}"), "interrupt"))?;
        } else {
            self.events.send(ProviderEvent::Interrupted(id)).await?;
        }
        Ok(())
    }
}
