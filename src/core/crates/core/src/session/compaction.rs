//! The driver's part of a compaction: it writes each start and end, keeps the
//! place of the end from the start on, and writes a missing end before the
//! turn's own.

use super::*;
use crate::providers::compaction::{End, KIND, missing_end};

impl<'a> Session<'a> {
    pub(super) fn compaction_event(&mut self, id: u64, data: Value) -> Result<()> {
        let started = data["status"] == "started";
        // A turn the app does not see shows nothing.
        let Some(turn) = self.turn_mut(id).filter(|turn| turn.terminal.is_some()) else {
            return Ok(());
        };
        if !started {
            if let Some((_, place)) = turn.compaction.take() {
                self.emit(KIND, Some(id), data, SessionCapacity::Compaction(place));
            }
            return Ok(());
        }
        if turn.compaction.is_some() {
            return Ok(());
        }
        let Some((start, end)) = self.writer.compaction_places() else {
            return self.fail_turn_for_backlog();
        };
        if let Some(turn) = self.turn_mut(id) {
            turn.compaction = Some((data["trigger"].clone(), end));
        }
        self.emit(KIND, Some(id), data, SessionCapacity::Compaction(start));
        Ok(())
    }

    /// Every start has one end, and it comes before the turn's.
    pub(super) fn end_compaction(&mut self, turn: &mut Turn, interrupted: bool) {
        if let Some((trigger, place)) = turn.compaction.take() {
            let data = missing_end(End::of_turn(interrupted), trigger);
            self.emit(KIND, Some(turn.id), data, SessionCapacity::Compaction(place));
        }
    }
}
