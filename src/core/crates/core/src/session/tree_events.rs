//! What the driver tells the app about the sub-agents of a chat: their ends,
//! the end of a tree and a broken limit.

use super::*;
use super::trees::{End, Room};
use crate::rules::sub_agents::{LIMIT_CODE, NO_PLACE, STARTED_ANYWAY};

impl<'a> Session<'a> {
    /// A report of the ledger about an execution.
    pub(super) fn agent_event(&mut self, turn: u64, data: Value, follows: bool) -> Result<()> {
        if !self.trees.shown() {
            return Ok(());
        }
        if data["state"] != "running" {
            self.retire_cards(&data);
            if let Some(end) = self.trees.ended(data, follows, Instant::now()) {
                self.agent_end(end);
            }
            return self.settle_trees();
        }
        // A turn whose tree is final gets no second one: the execution belongs
        // to the turn that runs.
        let now_running = self.turns().find(|open| open.end.is_none()).map(|open| open.id);
        if let Some(running) = now_running.filter(|_| self.trees.is_final(turn)) {
            self.trees.reassign(&data, running);
        }
        let turn = self.trees.reassigned_turn(&data).unwrap_or(turn);
        let open = self.turns().find(|open| open.id == turn);
        let room = Room {
            open: open.is_some(),
            deadline: open.and_then(|open| open.deadline),
            execution: self.writer.agent_place(),
            tree: (!self.trees.has_tree(turn)).then(|| self.writer.tree_place()).flatten(),
        };
        // The place comes first: without one, neither start nor end is shown.
        if !self.trees.has_room(turn, &room) {
            self.trees.hide(&data);
            return self.agent_limit(NO_PLACE.to_owned());
        }
        self.emit("agent_update", Some(turn), data.clone(), SessionCapacity::TurnStart);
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

    fn agent_limit(&mut self, broken: String) -> Result<()> {
        self.stop_agents(Failure::new(LIMIT_CODE, broken), false)
    }

    /// The CLI started an agent it was told not to.
    pub(super) fn unwanted_agent(&mut self) -> Result<()> {
        self.stop_agents(Failure::unsupported(STARTED_ANYWAY), false)
    }

    /// Stop every turn and agent, and say why: the turns that run fail. With
    /// none the app sees, a broken limit gets a notice. A limit broken by
    /// joining two trees is said during a running stop too. One stop says it once.
    fn stop_agents(&mut self, failure: Failure, joined: bool) -> Result<()> {
        // After the user's own interrupt a limit leaves the turn interrupted.
        let limit = failure.code == LIMIT_CODE;
        let by_user = self.interrupt.as_ref().is_some_and(|stop| !stop.commands.is_empty());
        let left_alone = self.closing || limit && by_user;
        let mut told = false;
        if !left_alone {
            let turns = self.turn.iter_mut().chain(&mut self.cli);
            for turn in turns.filter(|turn| turn.end.is_none()) {
                turn.provider_failure.get_or_insert_with(|| failure.clone());
                told |= turn.terminal.is_some();
            }
        }
        let stopping = left_alone || self.interrupt.is_some();
        if limit && !told && (joined || !stopping) {
            self.say_limit(&failure.message);
        }
        if stopping {
            return Ok(());
        }
        self.interrupt(None)
    }

    /// No failed turn says that a limit broke, so the end of each tree does too.
    fn say_limit(&mut self, message: &str) {
        self.trees.mark_incomplete();
        self.limit_notice(message);
    }

    /// The end of the session puts its own failure on every open turn, so a
    /// limit that one of them was told of would go unsaid.
    pub(super) fn say_replaced_limit(&mut self) {
        let told = self.turns().filter(|turn| turn.terminal.is_some());
        let limit = told
            .filter_map(|turn| turn.provider_failure.as_ref())
            .find(|failure| failure.code == LIMIT_CODE)
            .map(|failure| failure.message.clone());
        if let Some(message) = limit {
            self.limit_notice(&message);
        }
    }

    /// One stop says a broken limit once.
    fn limit_notice(&mut self, message: &str) {
        if std::mem::replace(&mut self.trees.limit_said, true) {
            return;
        }
        let data = json!({"reason": LIMIT_CODE, "message": message});
        self.emit("notice", None, data, SessionCapacity::TurnStart);
    }

    /// Run the waits of the trees and report those that are final.
    pub(super) fn settle_trees(&mut self) -> Result<()> {
        if let Some(broken) = self.trees.take_broken() {
            self.stop_agents(Failure::new(LIMIT_CODE, broken), true)?;
        }
        // A join that ended a stop still belonged to it, and a limit that found
        // nothing to stop has no stop of its own to end.
        self.trees.limit_said &= self.closing || self.interrupt.is_some();
        let idle = !self.any_turn() && !self.closing;
        if self.trees.advance(Instant::now(), idle, !self.cli.is_empty()) && !self.closing {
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
        if let Some(broken) = self.trees.take_broken() {
            self.say_limit(&broken);
        }
        self.finished_trees(true);
    }
}

#[cfg(test)]
mod tests;
