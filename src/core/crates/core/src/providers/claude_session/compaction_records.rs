//! Claude's records of a compaction: a status that starts it, one with the
//! verdict, and after a success the boundary that names the trigger.

use super::checked::{Checked, Kind};
use super::*;
use crate::providers::compaction::{self, Compaction, End, Trigger};
use crate::providers::turn_active;
use crate::run::run_usage::claude_top_level;

/// Whether a frame is one of them.
pub(super) fn is_record(frame: &Value) -> bool {
    frame["type"] == "system"
        && match frame["subtype"].as_str() {
            Some("compact_boundary") => true,
            Some("status") => frame["status"] == "compacting" || !frame["compact_result"].is_null(),
            _ => false,
        }
}

/// What the turn of `compact()` has heard of its verdict.
#[derive(Default)]
pub(super) struct Requested {
    succeeded: bool,
    /// Sticky: no later record revokes a failure.
    failed: bool,
    /// The session the verdicts name. A fresh chat learns its own only later.
    session: Option<String>,
}

impl Requested {
    fn record(&mut self, frame: &Value) {
        let success = match frame["compact_result"].as_str() {
            Some("success") => true,
            Some("failed") => false,
            _ => return,
        };
        let session = frame["session_id"].as_str();
        self.failed |= !success || self.session.as_deref().is_some_and(|seen| Some(seen) != session);
        self.succeeded |= success;
        self.session = session.map(str::to_owned);
    }

    /// How its turn ends. A success needs the CLI's verdict for this session,
    /// and the result of the command must not have failed.
    pub(super) fn outcome(&self, result: &'static str, interrupted: bool, native: Option<&str>) -> &'static str {
        if interrupted || result == "interrupted" {
            "interrupted"
        } else if result == "completed"
            && self.succeeded
            && !self.failed
            && self.session.as_deref() == native
        {
            "completed"
        } else {
            "failed"
        }
    }
}

/// Whether a record can speak for the turn: the main agent's, and naming no
/// other prompt.
fn of_prompt(frame: &Value, prompt: &str) -> bool {
    frame.as_object().is_some_and(claude_top_level) && codec::prompt_match(frame, prompt) != Some(false)
}

/// What one record makes of the turn's compaction. `starts` is the trigger of
/// one that begins here; `interrupted` says that the app asked to stop.
fn read(open: &mut Compaction, frame: &Value, starts: Option<Trigger>, interrupted: bool) -> Vec<Value> {
    if !open.first(frame["uuid"].as_str()) {
        return Vec::new();
    }
    if frame["subtype"] == "compact_boundary" {
        let trigger = match frame["compact_metadata"]["trigger"].as_str() {
            Some("manual") => Some(Trigger::Requested),
            Some("auto") => Some(Trigger::Automatic),
            _ => None,
        };
        return open.boundary(trigger).into_iter().collect();
    }
    match frame["compact_result"].as_str() {
        None if frame["status"] == "compacting" => open.start(starts),
        Some("success") => {
            open.succeed();
            Vec::new()
        }
        Some("failed") => {
            // Claude names no trigger of a failure; the app knows its own.
            if starts != Some(Trigger::Requested) {
                open.forget_trigger();
            }
            let (end, message) = if interrupted {
                (End::Interrupted, None)
            } else {
                (End::Failed, frame["compact_error"].as_str())
            };
            open.end(end, message).into_iter().collect()
        }
        // A newer verdict: the turn's end still closes it.
        _ => Vec::new(),
    }
}

impl Connection<'_> {
    /// A record in the open turn of the app.
    pub(super) async fn turn_compaction(&mut self, frame: &Checked) -> Result<()> {
        // A fresh chat names its session only after `/compact` has begun.
        let early = self.native_id.is_none();
        let Some(turn) = self.turn.as_mut().filter(|turn| turn.outcome.is_none()) else {
            return Ok(());
        };
        let record = frame.kind() == Kind::Compaction
            || early && turn.requested.is_some() && is_record(frame) && frame["session_id"].is_string();
        if self.failed || !record || !of_prompt(frame, &turn.prompt_id) {
            return Ok(());
        }
        if let Some(requested) = &mut turn.requested {
            requested.record(frame);
        }
        if !self.settings.context_events {
            return Ok(());
        }
        // Claude names the trigger of the app's own `/compact` only at the end.
        let starts = match &turn.requested {
            Some(_) => Some(Trigger::Requested),
            None => (!turn.slash).then_some(Trigger::Automatic),
        };
        let data = read(&mut turn.compaction, frame, starts, turn.interrupt.is_some());
        let id = turn.id;
        self.report_compaction(id, data).await
    }

    /// Send `compact()`'s command, unless a turn of the CLI's own runs.
    pub(super) async fn request_compaction(&mut self, turn: u64) -> Result<()> {
        if self.turns.cli_turn().is_some() {
            let failure = turn_active();
            return self.fail_compaction_request(turn, failure).await;
        }
        self.queue_input(
            Input::Compact(turn),
            hook_label!("claude-first-prompt-store"),
            hook_label!("claude-attestation"),
        );
        Ok(())
    }

    /// Whether the open turn is one of `compact()`.
    pub(super) fn compacting_on_request(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.requested.is_some())
    }

    /// A record in a turn the CLI started by itself.
    pub(super) async fn cli_compaction(&mut self, frame: &Checked) -> Result<()> {
        if !self.settings.context_events || frame.kind() != Kind::Compaction {
            return Ok(());
        }
        let attribution::Lane::Cli(cli) = &mut self.turns.lane else {
            return Ok(());
        };
        let data = read(&mut cli.compaction, frame, Some(Trigger::Automatic), cli.interrupted);
        let id = cli.turn;
        self.report_compaction(id, data).await
    }

    pub(super) async fn report_compaction(
        &mut self,
        turn: u64,
        events: impl IntoIterator<Item = Value>,
    ) -> Result<()> {
        for data in events {
            session_events::emit(self.events, turn, compaction::KIND, data).await?;
        }
        Ok(())
    }
}
