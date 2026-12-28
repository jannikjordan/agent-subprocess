//! Turns of the driver: the app's and, beside it, one the CLI started itself.

use super::*;

impl<'a> Session<'a> {
    pub(super) fn any_turn(&self) -> bool {
        self.turn.is_some() || self.cli.is_some()
    }

    pub(super) fn turn_deadline(&self) -> Option<Instant> {
        [&self.turn, &self.cli]
            .into_iter()
            .flatten()
            .filter_map(|turn| turn.deadline)
            .min()
    }

    fn turn_mut(&mut self, id: u64) -> Option<&mut Turn> {
        [&mut self.turn, &mut self.cli]
            .into_iter()
            .flatten()
            .find(|turn| turn.id == id)
    }

    /// An open turn of either kind that has no result yet.
    pub(super) fn is_active_turn(&self, id: u64) -> bool {
        [&self.turn, &self.cli]
            .into_iter()
            .flatten()
            .any(|turn| turn.id == id && turn.end.is_none())
    }

    /// Show a turn the CLI started by itself. Without a free place for its
    /// end it stays unknown to the app, and its requests are refused.
    pub(super) fn open_cli_turn(&mut self, id: u64) {
        let Some(terminal) = self.writer.cli_slot().filter(|_| !self.closing) else {
            return;
        };
        self.idle = None;
        self.emit(
            "turn_started",
            Some(id),
            json!({"command_id": Value::Null}),
            SessionCapacity::TurnStart,
        );
        self.cli = Some(Turn::new(id, terminal, self.turn_end_by()));
    }

    pub(super) fn turn_end_by(&self) -> Option<Instant> {
        self.request
            .turn
            .map(|seconds| deadline_after(seconds, Instant::now()))
    }

    /// The result of a turn arrived.
    pub(super) fn turn_result(&mut self, id: u64, outcome: &'static str, follows: Option<u64>) {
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
            turn.end = Some((outcome, error));
        }
    }

    /// The user turn has no answer that can be told from one of the CLI's own.
    pub(super) fn answer_unassigned(&mut self, id: u64) {
        let mut failure = Failure::new(
            "provider_error",
            "The answer could not be told from a turn the CLI started by itself.",
        );
        if self.request.provider_turns {
            failure = failure.with_reason("answer_unassigned");
        }
        self.turn_result(id, "failed", None);
        if let Some(turn) = self.turn_mut(id) {
            turn.end = Some(("failed", Some(failure)));
        }
    }

    /// End the turn of the CLI's own once its requests are settled.
    pub(super) fn finish_cli_turn(&mut self) {
        let Some(id) = self.cli.as_ref().map(|turn| turn.id) else {
            return;
        };
        if self.has_own_approval(id) {
            return;
        }
        if let Some((outcome, error)) = self.cli.as_mut().and_then(|turn| turn.end.take()) {
            self.end_cli_turn(outcome, error.as_ref());
        }
    }

    /// Whether the turn still waits for a request of its own.
    pub(super) fn has_own_approval(&self, id: u64) -> bool {
        self.approvals
            .iter()
            .any(|pending| !pending.request.key.detached() && pending.request.key.turn == id)
    }

    pub(super) fn end_cli_turn(&mut self, outcome: &str, error: Option<&Failure>) {
        let Some(turn) = self.cli.take() else {
            return;
        };
        let data = json!({
            "outcome": outcome,
            "error": if outcome == "failed" { error.map(Failure::to_json) } else { None },
            "follows_turn_id": turn.follows.map(|id| format!("t{id}")),
        });
        self.emit(
            "turn_finished",
            Some(turn.id),
            data,
            SessionCapacity::TurnEnd(turn.terminal),
        );
        if self.turn.is_none() {
            self.backlog = false;
            self.resolve_interrupt(error);
        }
        self.reset_idle();
    }
}
