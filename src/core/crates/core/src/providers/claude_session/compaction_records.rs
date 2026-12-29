//! Claude's records of a compaction: a status that starts it, one with the
//! verdict, and after a success the boundary that names the trigger.

use super::checked::{Checked, Kind};
use super::*;
use crate::providers::compaction::{self, Compaction, End, Trigger};

/// Whether a frame is one of them.
pub(super) fn is_record(frame: &Value) -> bool {
    frame["type"] == "system"
        && match frame["subtype"].as_str() {
            Some("compact_boundary") => true,
            Some("status") => frame["status"] == "compacting" || !frame["compact_result"].is_null(),
            _ => false,
        }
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
            // Claude names no trigger of a failure.
            open.forget_trigger();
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
        if !self.settings.context_events || self.failed || frame.kind() != Kind::Compaction {
            return Ok(());
        }
        let Some(turn) = self.turn.as_mut().filter(|turn| turn.outcome.is_none()) else {
            return Ok(());
        };
        // Claude names the trigger of the app's own `/compact` only at the end.
        let starts = (!turn.slash).then_some(Trigger::Automatic);
        let data = read(&mut turn.compaction, frame, starts, turn.interrupt.is_some());
        let id = turn.id;
        self.report_compaction(id, data).await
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
