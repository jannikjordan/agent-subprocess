//! What the driver tells the app about the sub-agents of a chat: their ends,
//! the end of a tree and a broken limit.

use super::*;
use super::trees::{End, Room};
use crate::rules::sub_agents::LIMIT_CODE;

impl<'a> Session<'a> {
    /// A report of the ledger about an execution.
    pub(super) fn agent_event(&mut self, turn: u64, data: Value, follows: bool) -> Result<()> {
        if !self.trees.shown() {
            return Ok(());
        }
        if data["state"] != "running" {
            if let Some(end) = self.trees.ended(data, follows, Instant::now()) {
                self.agent_end(end);
            }
            return self.settle_trees();
        }
        self.emit("agent_update", Some(turn), data.clone(), SessionCapacity::TurnStart);
        let open = self.turns().find(|open| open.id == turn);
        let room = Room {
            open: open.is_some(),
            deadline: open.and_then(|open| open.deadline),
            execution: self.writer.agent_place(),
            tree: (!self.trees.has_tree(turn)).then(|| self.writer.tree_place()).flatten(),
        };
        match self.trees.started(turn, data, room) {
            Some(broken) => self.agent_limit(broken),
            None => Ok(()),
        }
    }

    fn agent_end(&mut self, end: End) {
        let capacity = end
            .place
            .map_or(SessionCapacity::TurnStart, SessionCapacity::TurnEnd);
        self.emit("agent_update", Some(end.turn), end.data, capacity);
    }

    /// Stop every turn and agent, and say why: the turns that run fail, and
    /// with none running a notice does. One stop says it once.
    fn agent_limit(&mut self, broken: String) -> Result<()> {
        if self.closing || self.interrupt.is_some() {
            return Ok(());
        }
        let failure = Failure::new(LIMIT_CODE, broken.clone());
        let mut failed = false;
        for turn in self.turn.iter_mut().chain(&mut self.cli).filter(|turn| turn.end.is_none()) {
            turn.provider_failure = Some(failure.clone());
            failed = true;
        }
        if !failed {
            // No failed turn says it, so the end of each tree does too.
            self.trees.mark_incomplete();
            let data = json!({"reason": LIMIT_CODE, "message": broken});
            self.emit("notice", None, data, SessionCapacity::TurnStart);
        }
        self.interrupt(None)
    }

    /// Run the waits of the trees and report those that are final.
    pub(super) fn settle_trees(&mut self) -> Result<()> {
        let idle = !self.any_turn() && !self.closing;
        if self.trees.advance(Instant::now(), idle) && !self.closing {
            self.interrupt(None)?;
        }
        self.finished_trees(false);
        Ok(())
    }

    pub(super) fn finished_trees(&mut self, closing: bool) {
        for tree in self.trees.take_final(closing) {
            let capacity = tree
                .place
                .map_or(SessionCapacity::TurnStart, SessionCapacity::TurnEnd);
            let data = json!({"complete": tree.complete});
            self.emit("agents_finished", Some(tree.turn), data, capacity);
        }
    }

    /// No turn of the CLI's own follows from a session it left.
    pub(super) fn leave_agents(&mut self) {
        self.trees.give_up();
        self.finished_trees(false);
    }

    /// The session ends: every execution and tree gets its end first.
    pub(super) fn end_agents(&mut self) {
        for end in self.trees.end_all() {
            self.agent_end(end);
        }
        self.finished_trees(true);
    }
}
