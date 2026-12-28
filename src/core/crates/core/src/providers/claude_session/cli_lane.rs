//! A turn the CLI started by itself, and the held frames that may become one.
//! It exists also for an SDK that does not show it.

use super::attribution::{Cli, Lane};
use super::provider_turns::is_reply;
use super::*;

impl Connection<'_> {
    pub(super) async fn open_cli(&mut self, closing: bool) -> Result<()> {
        let turn = self.events.ledger(|ledger| ledger.cli_turn_opened());
        let place = (self.settings.provider_turns && !closing)
            .then(|| self.events.cli_place())
            .flatten();
        self.turns.lane = Lane::Cli(Cli {
            turn,
            shown: place.is_some(),
            ..Cli::default()
        });
        self.events.send(ProviderEvent::CliStarted(turn, place)).await?;
        Ok(())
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
            self.show_cli(&frame, closing).await?;
        }
        Ok(())
    }

    /// Hand a frame to the turn of the CLI's own.
    pub(super) async fn show_cli(&mut self, frame: &Value, closing: bool) -> Result<()> {
        let Lane::Cli(cli) = &mut self.turns.lane else {
            return Ok(());
        };
        let (turn, shown) = (cli.turn, cli.shown);
        if frame["type"] == "control_request" {
            return if shown {
                Box::pin(self.approval(frame.clone(), closing)).await
            } else {
                self.refuse(frame)
            };
        }
        let assistant = frame["type"] == "assistant";
        cli.answered |= assistant && frame["parent_tool_use_id"].is_null();
        if assistant {
            self.observe_spawns(frame);
        }
        if !shown || closing {
            return Ok(());
        }
        self.output.receive(self.events, turn, "", frame, true).await
    }

    /// The user turn's message is named, by a frame or by the result: what
    /// came before is not its answer. Frames without a reply that the result
    /// itself covers belong to it. True when something was put apart.
    pub(super) async fn claim(&mut self, by_result: bool, closing: bool) -> Result<bool> {
        self.turns.named = true;
        self.turns.init_by = None;
        let mut put_apart = false;
        match std::mem::take(&mut self.turns.lane) {
            Lane::Direct => {}
            Lane::Held(held) => {
                let apart = held.frames.iter().any(|frame| {
                    is_reply(frame) || !by_result && frame["type"] == "assistant"
                });
                put_apart = apart;
                if apart {
                    self.turns.lane = Lane::Held(held);
                    self.unplaced(closing).await?;
                    self.end_cli("completed", None, None).await?;
                } else {
                    for frame in held.frames {
                        Box::pin(self.receive(frame, closing)).await?;
                    }
                }
            }
            cli @ Lane::Cli(_) => {
                put_apart = true;
                self.turns.lane = cli;
                self.end_cli("completed", None, None).await?;
            }
        }
        Ok(put_apart)
    }

    pub(super) async fn end_cli(
        &mut self,
        outcome: &'static str,
        cause: Option<u64>,
        result: Option<&Value>,
    ) -> Result<()> {
        if !matches!(self.turns.lane, Lane::Cli(_)) {
            return Ok(());
        }
        let Lane::Cli(cli) = std::mem::take(&mut self.turns.lane) else {
            return Ok(());
        };
        // What waits for a record of this turn is decided while it is open.
        self.events
            .ledger(|ledger| ledger.turn_ending(cli.turn, Instant::now()));
        Box::pin(self.sweep()).await?;
        self.events.stop_grants(cli.turn);
        if let Some(result) = result {
            if let Ok(id) = codec::id(&result["uuid"]) {
                self.result_ids.insert(id.to_owned());
            }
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
            .send(ProviderEvent::CliFinished(cli.turn, outcome, cause))
            .await?;
        self.turns.inherit(cli, cause);
        Ok(())
    }

    /// The text of a result, for a turn that showed no reply of its own.
    pub(super) async fn result_answer(&mut self, turn: u64, result: &Value) -> Result<()> {
        let Some(text) = result["result"].as_str().filter(|text| !text.is_empty()) else {
            return Ok(());
        };
        let mut text_prefix = session_events::TextPrefix::default();
        text_prefix.append(text);
        let data = json!({"text":text_prefix.text, "truncated":text_prefix.truncated});
        session_events::emit(self.events, turn, "answer_snapshot", data).await
    }
}
