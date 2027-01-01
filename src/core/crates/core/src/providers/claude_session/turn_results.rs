//! Whose a result is, and what happens to a user turn whose answer cannot be
//! told from one of the CLI's own.

use super::attribution::{Failing, Lane};
use super::checked::Checked;
use super::provider_turns::of_background_work;
use super::*;

fn aborted(frame: &Value) -> bool {
    matches!(
        frame["terminal_reason"].as_str(),
        Some("aborted_tools" | "aborted_streaming")
    )
}

/// The outcome a result reports.
fn outcome(frame: &Value) -> &'static str {
    match (frame["subtype"].as_str(), frame["is_error"].as_bool()) {
        (Some("success"), Some(false)) => "completed",
        _ if aborted(frame) => "interrupted",
        _ => "failed",
    }
}

impl Connection<'_> {
    /// True when the result is not the open user turn's to end.
    pub(super) async fn settle_result(&mut self, frame: &Checked, closing: bool) -> Result<bool> {
        if self.rename.is_some() && !of_background_work(frame) {
            // The segment the rename's `init` opened is over.
            self.turns.fresh = false;
            return Ok(false);
        }
        if self.turns.failing.is_some() {
            return self.failing_result(frame, closing).await;
        }
        let apart = !matches!(self.turns.lane, Lane::Direct);
        let unclear = self.turns.unclear() || apart;
        // What an `init` opened ends here, whoever's it was.
        self.turns.fresh = false;
        if self.names_open_turn(frame) {
            // Held frames are read before the result closes what they show.
            self.claim(true, closing).await?;
            self.turns.result();
            let silent = self.open_turn()
                .filter(|turn| !turn.answered && !turn.refused && turn.requested.is_none());
            if let Some(turn) = silent.map(|turn| turn.id)
                && outcome(frame) == "completed"
            {
                // Nothing of the answer reached this turn.
                self.result_answer(turn, frame).await?;
            }
            return Ok(false);
        }
        if of_background_work(frame) {
            // As above: held frames first, so that what they show still counts.
            Box::pin(self.unplaced(closing)).await?;
            self.turns.result();
            Box::pin(self.finish_cli(frame, closing)).await?;
            return Ok(true);
        }
        let open = self.open_turn();
        if open.is_some_and(|turn| codec::prompt_match(frame, &turn.prompt_id) == Some(false)) {
            self.turns.result();
            self.consume(frame);
            return Ok(true);
        }
        // An unnamed result while it is unclear is nobody's proven answer.
        if open.is_some() && !self.turns.named && unclear {
            if open.is_some_and(|turn| turn.interrupt.is_some()) && aborted(frame) {
                // The app's own stop covers every turn.
                self.claim(true, closing).await?;
                self.turns.result();
                return Ok(false);
            }
            if apart {
                Box::pin(self.unplaced(closing)).await?;
                self.turns.result();
                Box::pin(self.end_cli(outcome(frame), None, Some(frame))).await?;
            } else {
                // Nobody's: it counts once, what ended stays unexplained and
                // what was granted for its part grants nothing.
                self.consume(frame);
                self.withdraw_bound();
            }
            if !closing {
                self.turns.await_init();
            }
            return Ok(true);
        }
        self.turns.result();
        if matches!(self.turns.lane, Lane::Cli(_)) {
            Box::pin(self.end_cli(outcome(frame), None, Some(frame))).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// A result of a run that a reset left. Nothing shows whose it is: it ends
    /// a turn of the CLI's own as interrupted and is nothing to a user turn,
    /// which its own result, its deadline or the end of the CLI still ends.
    pub(super) async fn left_result(&mut self, frame: &Checked) -> Result<()> {
        if !matches!(self.turns.lane, Lane::Cli(_)) {
            // Held frames and background evidence stay the current turn's.
            self.consume(frame);
            return Ok(());
        }
        self.turns.fresh = false;
        self.turns.result();
        self.end_cli("interrupted", None, Some(frame)).await
    }

    /// A result that background work caused ends a turn of the CLI's own.
    async fn finish_cli(&mut self, frame: &Checked, closing: bool) -> Result<()> {
        match &self.turns.lane {
            Lane::Held(_) => self.unplaced(closing).await?,
            Lane::Direct => self.open_cli(closing).await?,
            Lane::Cli(_) => {}
        }
        let cause = self.turns.cause(&frame["origin"]["runId"]);
        self.end_cli(outcome(frame), cause, Some(frame)).await
    }

    /// No result ends the interrupted turn except as the proof that it ended.
    async fn failing_result(&mut self, frame: &Checked, closing: bool) -> Result<bool> {
        if self.names_open_turn(frame) {
            self.consume(frame);
            if let Some(failing) = &mut self.turns.failing {
                failing.ended = true;
            }
            self.release_unassigned().await?;
        } else if of_background_work(frame) {
            self.finish_cli(frame, closing).await?;
        }
        Ok(true)
    }

    /// Run out the waits for a sign.
    pub(super) async fn expire_attribution(&mut self) -> Result<()> {
        let now = Instant::now();
        if self.turns.held_due(now) {
            self.unplaced(false).await?;
        }
        if self.turns.init_by.is_some_and(|by| by <= now) {
            self.turns.init_by = None;
            let open = self.open_turn().map(|turn| turn.id);
            if open.is_some() && self.turns.stopped_waiting {
                // The app's stop ends the turn, once Claude has answered it.
                self.turn.as_mut().expect("open turn").outcome = Some("interrupted");
                self.finish_turn().await?;
            } else if let Some(turn) = open {
                // A late answer must not reach the next message.
                let request = format!("unassigned-{turn}");
                let withdrawn = self.write_stop(&request)?;
                self.send_all(withdrawn)?;
                self.turns.failing = Some(Failing {
                    request,
                    by: control_deadline(hook_label!("claude-unassigned")),
                    turn,
                    answered: false,
                    ended: false,
                });
            }
        }
        if self.turns.failing.as_ref().is_some_and(|failing| failing.by <= now) {
            return Err(Failure::new("provider_error", "Claude did not end the interrupted turn.").into());
        }
        Ok(())
    }

    /// The answer to the interrupt of an unassigned turn.
    pub(super) async fn unassigned_settled(&mut self, frame: &Value) -> Result<bool> {
        let Some(failing) = &mut self.turns.failing else {
            return Ok(false);
        };
        if frame["response"]["request_id"].as_str() != Some(&failing.request) {
            return Ok(false);
        }
        if frame["response"]["subtype"] != "success" {
            return Err(Failure::new("provider_error", "Claude rejected the interrupt.").into());
        }
        failing.answered = true;
        if let Some(turn) = &mut self.turn
            && turn.interrupt.as_deref() == Some(&failing.request)
        {
            turn.interrupt_ack = true;
        }
        self.release_unassigned().await?;
        Ok(true)
    }

    /// Fail the user turn once the CLI has both answered and ended it.
    pub(super) async fn release_unassigned(&mut self) -> Result<()> {
        // The next prompt waits until Claude has answered a stop of this turn.
        if self.turn.as_ref().is_some_and(|turn| !turn.stop_answered()) {
            return Ok(());
        }
        let Some(failing) = self.turns.failing.take_if(|failing| failing.answered && failing.ended)
        else {
            return Ok(());
        };
        if let Some(turn) = self.turn.take_if(|turn| turn.id == failing.turn) {
            self.events.ledger(|ledger| ledger.turn_closed(turn.id));
            self.events.send(ProviderEvent::Unassigned(turn.id)).await?;
        }
        Ok(())
    }
}
