//! Turns of the driver: the app's and, beside it, those the CLI started itself.

use super::*;
use tokio::sync::OwnedSemaphorePermit;

impl<'a> Session<'a> {
    pub(super) fn turns(&self) -> impl Iterator<Item = &Turn> {
        self.turn.iter().chain(&self.cli)
    }

    pub(super) fn any_turn(&self) -> bool {
        self.turns().next().is_some()
    }

    pub(super) fn turn_deadline(&self) -> Option<Instant> {
        self.turns().filter_map(|turn| turn.deadline).min()
    }

    pub(super) fn turn_mut(&mut self, id: u64) -> Option<&mut Turn> {
        self.turn
            .iter_mut()
            .chain(&mut self.cli)
            .find(|turn| turn.id == id)
    }

    /// An open turn of either kind that has no result yet.
    pub(super) fn is_active_turn(&self, id: u64) -> bool {
        self.turns().any(|turn| turn.id == id && turn.end.is_none())
    }

    /// A turn the CLI started by itself. Every one is kept until its end is
    /// out; the adapter decides with the place whether the app sees it.
    pub(super) fn open_cli_turn(&mut self, id: u64, place: Option<OwnedSemaphorePermit>) {
        let place = place.filter(|_| !self.closing);
        self.idle = None;
        self.trees.pause(Instant::now());
        if place.is_some() {
            self.emit(
                "turn_started",
                Some(id),
                json!({"command_id": Value::Null}),
                SessionCapacity::TurnStart,
            );
        }
        self.cli.push_back(Turn::new(id, place, self.turn_end_by()));
    }

    pub(super) fn turn_end_by(&self) -> Option<Instant> {
        self.request
            .turn
            .map(|seconds| deadline_after(seconds, Instant::now()))
    }

    /// The result of a turn arrived.
    pub(super) fn turn_result(
        &mut self,
        id: u64,
        outcome: &'static str,
        follows: Option<u64>,
        ran: Option<(String, u64)>,
    ) {
        if !self.is_active_turn(id) {
            return;
        }
        self.deny("turn_ended", |pending| {
            !pending.request.key.detached() && pending.request.key.turn == id
        });
        let (outcome, error) = if self.backlog {
            ("failed", Some(event_backlog()))
        } else {
            let failed = (outcome == "failed")
                .then(|| Failure::new("provider_error", "The turn failed."));
            (outcome, failed)
        };
        if let Some(turn) = self.turn_mut(id) {
            turn.follows = follows;
            turn.ran = ran;
            turn.end = Some((outcome, error));
        }
    }

    /// The user turn has no answer that can be told from one of the CLI's own.
    pub(super) fn answer_unassigned(&mut self, id: u64) {
        if !self.is_active_turn(id) {
            return;
        }
        let mut failure = Failure::new(
            "provider_error",
            "The answer could not be told from a turn the CLI started by itself.",
        );
        if self.request.provider_turns {
            failure = failure.with_reason("answer_unassigned");
        }
        self.turn_result(id, "failed", None, None);
        if let Some(turn) = self.turn_mut(id) {
            turn.end = Some(("failed", Some(failure)));
        }
    }

    /// End every turn of the CLI's own whose requests are settled.
    pub(super) fn finish_cli_turns(&mut self) {
        let done: Vec<u64> = self
            .cli
            .iter()
            .filter(|turn| turn.end.is_some() && !self.has_own_approval(turn.id))
            .map(|turn| turn.id)
            .collect();
        for id in done {
            let Some(index) = self.cli.iter().position(|turn| turn.id == id) else {
                continue;
            };
            let mut turn = self.cli.remove(index).expect("found above");
            if let Some(end) = turn.end.take() {
                let (outcome, error) = turn
                    .provider_failure
                    .take()
                    .map_or(end, |failure| ("failed", Some(failure)));
                self.end_cli_turn(turn, outcome, error.as_ref());
            }
        }
    }

    /// Whether the turn still waits for a request of its own.
    pub(super) fn has_own_approval(&self, id: u64) -> bool {
        self.approvals
            .iter()
            .any(|pending| !pending.request.key.detached() && pending.request.key.turn == id)
    }

    /// The session ends: close every turn of the CLI's own.
    pub(super) fn end_cli_turns(&mut self, outcome: &str, error: &Failure) {
        while let Some(turn) = self.cli.pop_front() {
            self.end_cli_turn(turn, outcome, Some(error));
        }
    }

    fn end_cli_turn(&mut self, mut turn: Turn, outcome: &str, error: Option<&Failure>) {
        self.end_compaction(&mut turn, outcome == "interrupted");
        let shown = turn.terminal.is_some();
        if let Some(terminal) = turn.terminal {
            let data = json!({
                "outcome": outcome,
                "error": if outcome == "failed" { error.map(Failure::to_json) } else { None },
                "follows_turn_id": turn.follows.map(|id| format!("t{id}")),
            });
            self.emit(
                "turn_finished",
                Some(turn.id),
                data,
                SessionCapacity::TurnEnd(terminal),
            );
        }
        self.trees.turn_ended(turn.id, shown);
        self.trees.followed(turn.id, turn.follows, turn.ran);
        self.finished_trees(false);
        if !self.any_turn() {
            self.backlog = false;
            self.resolve_interrupt(error);
        }
        self.reset_idle();
    }
}

#[cfg(test)]
#[path = "cli_turns/tests.rs"]
mod tests;
