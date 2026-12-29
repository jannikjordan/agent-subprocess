//! Claude's records of a compaction: a status that starts it, one with the
//! verdict, and after a success the boundary that names the trigger.

use super::checked::{Checked, Kind};
use super::*;
use crate::providers::compaction::{self, Compaction, End, Trigger};
use crate::providers::turn_active;
use crate::run::run_usage::claude_top_level;
use std::collections::VecDeque;

/// Whether a frame is one of them.
pub(super) fn is_record(frame: &Value) -> bool {
    frame["type"] == "system"
        && match frame["subtype"].as_str() {
            Some("compact_boundary") => true,
            Some("status") => frame["status"] == "compacting" || !frame["compact_result"].is_null(),
            _ => false,
        }
}

/// How many record IDs are remembered.
const SEEN_RECORDS: usize = 256;
/// How many records wait for a session that is not named yet.
const EARLY_RECORDS: usize = 8;

/// What the turn of `compact()` has heard of its verdict.
#[derive(Default)]
pub(super) struct Requested {
    succeeded: bool,
    /// Sticky: no later record revokes a failure.
    failed: bool,
    /// Records of a fresh chat, which names its session only later.
    early: Vec<Value>,
}

impl Requested {
    fn record(&mut self, frame: &Value) {
        match frame["compact_result"].as_str() {
            Some("success") => self.succeeded = true,
            Some("failed") => self.failed = true,
            _ => {}
        }
    }

    /// How its turn ends. A success needs the CLI's verdict for this session,
    /// and the result of the command must not have failed.
    pub(super) fn outcome(&self, result: &'static str, interrupted: bool) -> &'static str {
        if interrupted || result == "interrupted" {
            "interrupted"
        } else if result == "completed" && self.succeeded && !self.failed {
            "completed"
        } else {
            "failed"
        }
    }
}

/// What the records of one session leave behind across its turns.
#[derive(Default)]
pub(super) struct Records {
    /// IDs already read, the latest ones.
    seen: VecDeque<String>,
    /// The turn whose compaction still waits for its verdict.
    open: Option<u64>,
    /// Compactions that ended without their verdict.
    owed: u32,
}

impl Records {
    /// `/compact` was written: its turn now waits for a verdict.
    pub(super) fn sent(&mut self, turn: u64) {
        self.open = Some(turn);
    }

    /// The turn ended. A verdict it still waited for is owed.
    pub(super) fn turn_ended(&mut self, turn: u64) {
        if self.open == Some(turn) {
            self.open = None;
            self.owed += 1;
        }
    }

    /// Whether a record may speak: a new one, and not the verdict an ended
    /// compaction still owes. A verdict naming the turn's prompt is its own.
    fn admit(&mut self, frame: &Value, turn: Option<u64>, own_prompt: bool) -> bool {
        if let Some(id) = frame["uuid"].as_str() {
            if self.seen.iter().any(|seen| seen == id) {
                return false;
            }
            if self.seen.len() == SEEN_RECORDS {
                self.seen.pop_front();
            }
            self.seen.push_back(id.to_owned());
        }
        if frame["compact_result"].is_null() {
            if frame["status"] == "compacting" {
                self.open = self.open.or(turn);
            }
        } else if self.owed > 0 && !own_prompt {
            self.owed -= 1;
            return false;
        } else {
            self.open = None;
        }
        true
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
        // The end of the requested one is decided with its turn.
        Some("success") if starts != Some(Trigger::Requested) => {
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
        if self.native_id.is_none() {
            // A fresh chat names its session only after `/compact` has begun;
            // nothing is taken from a record before that.
            let requested = self.turn.as_mut().and_then(|turn| turn.requested.as_mut());
            if let Some(requested) = requested
                && is_record(frame)
                && frame["session_id"].is_string()
                && requested.early.len() < EARLY_RECORDS
            {
                requested.early.push(Value::clone(frame));
            }
            return Ok(());
        }
        self.release_compaction().await?;
        if !frame.own() || !is_record(frame) {
            return Ok(());
        }
        self.app_record(frame, frame.kind() == Kind::Compaction).await
    }

    /// Read what waited for the session's name, once it has one.
    pub(super) async fn release_compaction(&mut self) -> Result<()> {
        let Some(native) = self.native_id.clone() else {
            return Ok(());
        };
        let requested = self.turn.as_mut().and_then(|turn| turn.requested.as_mut());
        for frame in requested.map(|requested| std::mem::take(&mut requested.early)).unwrap_or_default() {
            if frame["session_id"] == native.as_str() {
                self.app_record(&frame, true).await?;
            }
        }
        Ok(())
    }

    /// A record of the named session. An owed verdict is taken even where the
    /// turn shows nothing of it.
    async fn app_record(&mut self, frame: &Value, shown: bool) -> Result<()> {
        let Some(turn) = self.turn.as_mut().filter(|turn| turn.outcome.is_none()) else {
            self.records.admit(frame, None, false);
            return Ok(());
        };
        let own_prompt = codec::prompt_match(frame, &turn.prompt_id) == Some(true);
        if self.failed || !of_prompt(frame, &turn.prompt_id) || !self.records.admit(frame, Some(turn.id), own_prompt) {
            return Ok(());
        }
        if let Some(requested) = &mut turn.requested {
            requested.record(frame);
        }
        if !shown || !self.settings.context_events {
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
        if !frame.own() || !is_record(frame) || !frame.as_object().is_some_and(claude_top_level) {
            return Ok(());
        }
        let attribution::Lane::Cli(cli) = &mut self.turns.lane else {
            return Ok(());
        };
        if !self.records.admit(frame, Some(cli.turn), false)
            || !self.settings.context_events
            || frame.kind() != Kind::Compaction
        {
            return Ok(());
        }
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
