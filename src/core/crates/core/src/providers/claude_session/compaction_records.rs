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

/// Why no verdict can be attributed any more in this session.
const UNATTRIBUTABLE: &str =
    "A compaction in this chat ended without its result. Close it and resume the session.";

/// How far the turn of `compact()` got through the CLI's success: started,
/// one success verdict, then the boundary of a manual compaction. Anything out
/// of this order is a failure that no later record revokes.
#[derive(Clone, Copy, Default, PartialEq)]
enum Step {
    #[default]
    Sent,
    Compacting,
    Succeeded,
    Bounded,
    Failed,
}

/// What the turn of `compact()` has heard of its verdict.
#[derive(Default)]
pub(super) struct Requested {
    step: Step,
    /// Records of a fresh chat, which names its session only later.
    early: Vec<Value>,
}

impl Requested {
    pub(super) fn record(&mut self, frame: &Value) {
        let boundary = frame["subtype"] == "compact_boundary";
        self.step = match (self.step, frame["compact_result"].as_str()) {
            (Step::Succeeded, _) if boundary && frame["compact_metadata"]["trigger"] == "manual" => Step::Bounded,
            (Step::Sent | Step::Compacting, None) if !boundary => Step::Compacting,
            (Step::Compacting, Some("success")) => Step::Succeeded,
            _ => Step::Failed,
        };
    }

    /// Keep a record for the session's name. What does not fit is lost, and
    /// with it the proof of a success.
    fn hold(&mut self, frame: &Value) {
        if self.early.len() < EARLY_RECORDS {
            self.early.push(frame.clone());
        } else {
            self.step = Step::Failed;
        }
    }

    /// How its turn ends. A success needs every record of it for this session,
    /// and the result of the command must not have failed.
    pub(super) fn outcome(&self, result: &'static str, interrupted: bool) -> &'static str {
        if interrupted || result == "interrupted" {
            "interrupted"
        } else if result == "completed" && self.step == Step::Bounded {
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
    /// The turn of a compaction that began and has no verdict yet.
    open: Option<u64>,
    /// Such a turn ended: a later verdict names no compaction.
    lost: bool,
}

impl Records {
    /// Whether the record is new.
    pub(super) fn admit(&mut self, frame: &Value) -> bool {
        let Some(id) = frame["uuid"].as_str() else {
            return true;
        };
        if self.seen.iter().any(|seen| seen == id) {
            return false;
        }
        if self.seen.len() == SEEN_RECORDS {
            self.seen.pop_front();
        }
        self.seen.push_back(id.to_owned());
        true
    }

    /// Note a compaction that begins in a turn, or its verdict.
    fn track(&mut self, frame: &Value, turn: u64) {
        if !frame["compact_result"].is_null() {
            self.open = None;
        } else if frame["status"] == "compacting" {
            self.open = Some(turn);
        }
    }

    pub(super) fn turn_ended(&mut self, turn: u64) {
        if self.open == Some(turn) {
            self.open = None;
            self.lost = true;
        }
    }

    /// Why `compact()` can no longer tell its own verdict.
    pub(super) fn refusal(&self) -> Option<Failure> {
        self.lost.then(|| Failure::new("unsupported_operation", UNATTRIBUTABLE))
    }
}

/// Whether a record can speak for the turn: the main agent's, and naming no
/// other prompt.
pub(super) fn of_prompt(frame: &Value, prompt: &str) -> bool {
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
            {
                requested.hold(frame);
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

    /// A record of the named session. Only the requested compaction asks whose
    /// prompt it names; what the app is shown stays as the CLI says it.
    async fn app_record(&mut self, frame: &Value, shown: bool) -> Result<()> {
        if !self.records.admit(frame) {
            return Ok(());
        }
        let Some(turn) = self.turn.as_mut().filter(|turn| turn.outcome.is_none()) else {
            return Ok(());
        };
        let own = of_prompt(frame, &turn.prompt_id);
        if self.failed || (turn.requested.is_some() && !own) {
            return Ok(());
        }
        if own {
            self.records.track(frame, turn.id);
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

    /// Why `compact()`'s command must not be sent now.
    pub(super) fn compaction_refusal(&self) -> Option<Failure> {
        self.turns.cli_turn().map(|_| turn_active()).or_else(|| self.records.refusal())
    }

    /// Send `compact()`'s command, unless nothing could prove its success.
    pub(super) async fn request_compaction(&mut self, turn: u64) -> Result<()> {
        if let Some(refusal) = self.compaction_refusal() {
            return self.fail_compaction_request(turn, refusal).await;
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
        if !frame.own() || !is_record(frame) {
            return Ok(());
        }
        let attribution::Lane::Cli(cli) = &mut self.turns.lane else {
            return Ok(());
        };
        if !self.records.admit(frame) {
            return Ok(());
        }
        if frame.as_object().is_some_and(claude_top_level) {
            self.records.track(frame, cli.turn);
        }
        if !self.settings.context_events || frame.kind() != Kind::Compaction {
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
