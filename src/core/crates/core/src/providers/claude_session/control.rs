//! Failure and interrupt: nothing is granted after either.

use super::checked::{Checked, Kind};
use super::*;

impl Turn {
    /// Claude owes no answer to a stop of this turn.
    pub(super) fn stop_answered(&self) -> bool {
        self.interrupt.is_none() || self.interrupt_ack
    }
}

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
        // The first error wins: a clean-up step that fails stops no later one.
        let observed = self.observe_prompt_start().await;
        #[cfg(debug_assertions)]
        if let Some(directory) = crate::base::hooks::exit_gate_directory("claude-prompt-write") {
            let _ = crate::base::hooks::touch(&directory.join("prompt-revoked"));
        }
        let mut interrupted = Ok(());
        if self.settings.configured.is_some() && !self.failed {
            self.deferred.clear();
            if let Some(turn) = &self.turn {
                interrupted = self.interrupt(turn.id).await;
            }
        }
        let closed = self.close_app().await;
        self.failed = true;
        self.verification = None;
        self.prompt = None;
        self.rename = None;
        let refusals = self.refuse_all().await;
        // Also what a sweep that stopped half way left behind. A closed pipe
        // leaves nothing to answer.
        let _ = self.refuse_asked();
        let failure = error.into_failure();
        self.events
            .send(ProviderEvent::Failed(failure.clone()))
            .await?;
        observed
            .and(interrupted)
            .and(closed)
            .and(refusals)
            .map_err(|_| failure.into())
    }

    pub(super) async fn interrupt(&mut self, id: u64) -> Result<()> {
        if self
            .prompt
            .as_ref()
            .is_some_and(|prompt| prompt.input.turn() == Some(id))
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
            self.turns.stopped_waiting = self.turns.init_by.is_some();
            self.stop_turn(&format!("interrupt-{id}")).await?;
        } else if self.turns.cli_turn().is_some() {
            // The turn of the CLI's own ends with its result.
            self.send(codec::control(&format!("interrupt-{id}"), "interrupt"))?;
        } else {
            self.events.send(ProviderEvent::Interrupted(id)).await?;
        }
        Ok(())
    }

    /// Claude acknowledges but ignores a stop that comes before the `init` of
    /// the turn it is meant for, and nothing tells whose an `init` is. So every
    /// one that arrives while the stopped turn is open gets a further stop.
    pub(super) fn repeat_lost_interrupt(&mut self) -> Result<()> {
        // The turn may have had its result already: of a turn given up as
        // unassigned, or one that waits for the verification.
        // A held one counts only if its admission will let it end the turn.
        let held = |frame: &Value| {
            let native = self.native_id.as_deref();
            frame["type"] == "result"
                && self.settles_turn(frame)
                && Checked::of(frame.clone(), native, &self.result_ids, self.app.is_some())
                    .is_some_and(|result| result.kind() == Kind::Result)
        };
        if self.turns.failing.as_ref().is_some_and(|failing| failing.ended)
            || self.deferred.iter().any(held)
        {
            return Ok(());
        }
        let Some(id) = self.open_turn().filter(|turn| turn.interrupt.is_some()).map(|turn| turn.id)
        else {
            return Ok(());
        };
        // Counted per session: a stop's ID is never used again.
        self.stop_repeats += 1;
        let request = format!("interrupt-{id}-again-{}", self.stop_repeats);
        let withdrawn = self.write_stop(&request)?;
        self.send_all(withdrawn)
    }

    /// Stop the open turn for the library itself. The driver takes the grants
    /// back before a stop of the app; for this one nothing else does.
    pub(super) async fn give_up_stop(&mut self, id: u64, request: &str) -> Result<()> {
        self.events.stop_grants(id);
        if let Some(cli) = self.turns.cli_turn() {
            self.events.stop_grants(cli);
        }
        self.events.revoke_agents();
        self.drop_held(None)?;
        self.stop_turn(request).await
    }

    /// Write the stop of the open turn. It covers the sub-agents too.
    async fn stop_turn(&mut self, request: &str) -> Result<()> {
        let withdrawn = self.write_stop(request)?;
        let awaited = self
            .events
            .ledger(|ledger| ledger.interrupt_sent(None, Instant::now()));
        self.send_all(withdrawn)?;
        if awaited {
            self.events.send(ProviderEvent::AgentsChanged).await?;
        }
        Ok(())
    }

    /// An answer counts only for the stop in force. One to a replaced stop says
    /// nothing.
    pub(super) async fn stop_reply(&mut self, frame: &Value) -> Result<()> {
        if let Some(turn) = &mut self.turn
            && turn.interrupt.is_some()
            && turn.interrupt.as_deref() == frame["response"]["request_id"].as_str()
        {
            if frame["response"]["subtype"] != "success" {
                return Err(Failure::new("provider_error", "Claude rejected the interrupt.").into());
            }
            turn.interrupt_ack = true;
        }
        self.release_unassigned().await
    }

    /// Put this request in force for the open turn and write it. Only its answer
    /// counts. Returns the app tool answers that it withdraws.
    fn write_stop(&mut self, request: &str) -> Result<Vec<Value>> {
        let turn = self.turn.as_mut().expect("open turn");
        turn.interrupt = Some(request.to_owned());
        turn.interrupt_ack = false;
        let withdrawn = self.app_interrupted(request);
        self.send(codec::control(request, "interrupt"))?;
        Ok(withdrawn)
    }
}

#[cfg(all(test, unix))]
#[path = "early_stop_tests.rs"]
mod tests;
