//! Turn numbers and which turns may still grant.

use super::*;

impl Ledger {
    /// The number of the next turn.
    pub fn next_turn(&mut self) -> u64 {
        self.turns += 1;
        self.turns
    }

    /// A user turn was sent to the CLI.
    pub fn turn_opened(&mut self, turn: u64) {
        self.turns = self.turns.max(turn);
        self.latest = turn;
        self.open.insert(turn);
    }

    /// The CLI works in a turn of its own. It grants only what the app
    /// answers: a policy keeps judging by the user turn.
    pub fn cli_turn_opened(&mut self) -> u64 {
        let turn = self.next_turn();
        self.open.insert(turn);
        self.main_turn = Some(turn);
        turn
    }

    /// The turn is about to end: what waits for a record of this turn is
    /// decided by the next sweep, while the turn is still open.
    pub fn turn_ending(&mut self, turn: u64, now: Instant) {
        for request in &mut self.requests {
            if request.seen == turn && request.run.is_none() {
                request.until = now;
            }
        }
    }

    /// The user turn grants nothing any more.
    pub fn turn_closed(&mut self, turn: u64) {
        self.open.remove(&turn);
        self.main_turn.take_if(|main| *main == turn);
    }
}
