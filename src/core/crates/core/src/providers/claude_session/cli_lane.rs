//! A turn the CLI started by itself, and the held frames that may become one.
//! It exists also for an SDK that does not show it.

use super::attribution::{Cli, Lane};
use super::checked::{Checked, Kind};
use super::provider_turns::is_reply;
use super::*;
use crate::providers::compaction;

impl Connection<'_> {
    pub(super) async fn open_cli(&mut self, closing: bool) -> Result<()> {
        let turn = self.events.ledger(|ledger| ledger.cli_turn_opened());
        let place = (self.settings.provider_turns && !closing)
            .then(|| self.events.cli_place())
            .flatten();
        self.withdraw_bound();
        self.turns.lane = Lane::Cli(Cli {
            turn,
            shown: place.is_some(),
            ..Cli::default()
        });
        self.events.send(ProviderEvent::CliStarted(turn, place)).await?;
        Ok(())
    }

    /// What was granted while a part was unclear is not the user turn's, and it
    /// moves to no other turn: no reply is written for it any more.
    pub(super) fn withdraw_bound(&mut self) {
        for ticket in std::mem::take(&mut self.turns.bound) {
            self.events.ledger(|ledger| ledger.bind(ticket, 0));
        }
    }

    /// The bound of the held frames: show them as an answer of its own.
    pub(super) async fn unplaced(&mut self, closing: bool) -> Result<()> {
        if !matches!(self.turns.lane, Lane::Held(_)) {
            return Ok(());
        }
        let Lane::Held(held) = std::mem::take(&mut self.turns.lane) else {
            return Ok(());
        };
        self.open_cli(closing).await?;
        for frame in held.frames {
            self.show_cli(frame, closing).await?;
        }
        Ok(())
    }

    /// Hand a frame to the turn of the CLI's own.
    pub(super) async fn show_cli(&mut self, frame: Checked, closing: bool) -> Result<()> {
        let Lane::Cli(cli) = &self.turns.lane else {
            return Ok(());
        };
        let (turn, shown) = (cli.turn, cli.shown);
        if frame["type"] == "control_request" {
            if !shown {
                return self.refuse(&frame);
            }
            return Box::pin(self.approval(frame, closing, false)).await;
        }
        self.observe_answers(&frame).await?;
        self.observe_spawns(&frame);
        if !shown || closing {
            return Ok(());
        }
        self.cli_compaction(&frame).await?;
        let answered = self.output.receive(self.events, turn, "", &frame, true).await?;
        if let Lane::Cli(cli) = &mut self.turns.lane {
            cli.answered |= answered;
        }
        Ok(())
    }

    /// The user turn's message is named, by a frame or by the result: what
    /// came before is not its answer. Frames without a reply that the result
    /// itself covers belong to it.
    pub(super) async fn claim(&mut self, by_result: bool, closing: bool) -> Result<()> {
        self.turns.named = true;
        self.turns.init_by = None;
        match std::mem::take(&mut self.turns.lane) {
            Lane::Direct => {}
            Lane::Held(held) => {
                // A sub-agent's question is no sign of a turn of the CLI's.
                let apart = held.frames.iter().any(|frame| {
                    frame.kind() != Kind::Question { child: true }
                        && (is_reply(frame) || !by_result && frame["type"] == "assistant")
                });
                if apart {
                    self.turns.lane = Lane::Held(held);
                    self.unplaced(closing).await?;
                    self.end_cli("completed", None, None).await?;
                } else {
                    for frame in held.frames {
                        Box::pin(self.act(frame, closing)).await?;
                    }
                }
            }
            cli @ Lane::Cli(_) => {
                self.turns.lane = cli;
                self.end_cli("completed", None, None).await?;
            }
        }
        // Nothing else of this part can become a turn of the CLI's own.
        self.turns.bound.clear();
        Ok(())
    }

    pub(super) async fn end_cli(
        &mut self,
        outcome: &'static str,
        cause: Option<u64>,
        result: Option<&Checked>,
    ) -> Result<()> {
        if !matches!(self.turns.lane, Lane::Cli(_)) {
            return Ok(());
        }
        let Lane::Cli(mut cli) = std::mem::take(&mut self.turns.lane) else {
            return Ok(());
        };
        // Nothing shows that a result of a left session is this turn's.
        let left = result.is_some_and(|result| self.cleared.left_run(result));
        let outcome = if left { "interrupted" } else { outcome };
        let interrupted = cli.interrupted || outcome == "interrupted";
        let settled = cli.compaction.settle(interrupted).or_else(|| {
            // Without a verdict the app's own stop says how it ended.
            cli.interrupted.then(|| cli.compaction.end(compaction::End::Interrupted, None))?
        });
        self.report_compaction(cli.turn, settled).await?;
        let run = result.and_then(|result| result["origin"]["runId"].as_str());
        let ran = run.and_then(|run| self.events.ledger(|ledger| ledger.execution_by_run(run)));
        // What waits for a record of this turn is decided while it is open.
        self.events
            .ledger(|ledger| ledger.turn_ending(cli.turn, Instant::now()));
        Box::pin(self.sweep()).await?;
        self.events.stop_grants(cli.turn);
        if let Some(result) = result {
            self.consume(result);
            if cli.shown {
                if !cli.answered && outcome == "completed" {
                    self.result_answer(cli.turn, result).await?;
                }
                if let Some(usage) = super::usage(result.get("usage")) {
                    super::session_events::emit(self.events, cli.turn, "usage", json!({"usage":usage}))
                        .await?;
                }
            }
        }
        self.events
            .send(ProviderEvent::CliFinished(cli.turn, outcome, cause, ran))
            .await?;
        self.turns.inherit(cli, cause);
        self.ask_context();
        Ok(())
    }

    /// The text of a result, for a turn that showed no reply of its own.
    pub(super) async fn result_answer(&mut self, turn: u64, result: &Checked) -> Result<()> {
        let Some(text) = result["result"].as_str().filter(|text| !text.is_empty()) else {
            return Ok(());
        };
        let mut text_prefix = session_events::TextPrefix::default();
        text_prefix.append(text);
        let data = json!({"text":text_prefix.text, "truncated":text_prefix.truncated});
        Ok(session_events::emit(self.events, turn, "answer_snapshot", data).await?)
    }
}
