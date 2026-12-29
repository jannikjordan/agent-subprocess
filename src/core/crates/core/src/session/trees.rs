//! The trees of sub-agents a chat shows: which executions run for which turn,
//! their limits, and when a tree is final. Fed only by what the driver emits,
//! so nothing is final before its end events are out. No I/O, no clock:
//! `now` is a parameter.

use crate::rules::sub_agents::{self, Limits};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Instant;

/// How long a tree waits for an expected turn of the CLI, while no turn runs.
const FOLLOW_WAIT: Duration = Duration::from_secs(30);
/// The same, however busy the chat is, from the end of the last execution.
const HARD_WAIT: Duration = Duration::from_secs(300);
/// Turns whose `agents_finished` is out and remembered.
const REPORTED: usize = 1024;
/// Executions without a place whose records are kept from the app.
const HIDDEN: usize = 1024;

/// An execution is told apart by its agent and number.
pub(super) type Key = (String, u64);

struct Execution {
    /// The turn on its events.
    turn: u64,
    data: Value,
    place: Option<OwnedSemaphorePermit>,
    /// Given to another turn than its own.
    moved: bool,
}

#[derive(Default)]
struct Tree {
    /// The turn that started it has not ended.
    open: bool,
    shown: bool,
    starts: u64,
    running: BTreeMap<Key, Execution>,
    depths: BTreeMap<String, u64>,
    /// Executions whose end makes a turn of the CLI's own expected.
    expected: BTreeSet<Key>,
    incomplete: bool,
    waited: Duration,
    idle_since: Option<Instant>,
    last_end: Option<Instant>,
    /// A turn of the CLI's own runs.
    answering: bool,
    /// The turn deadline, which holds until the tree is final.
    deadline: Option<Instant>,
    place: Option<OwnedSemaphorePermit>,
    /// Its turn's tree was final before, so it is not reported again.
    told: bool,
}

impl Tree {
    fn waits(&self) -> bool {
        !self.open && self.running.is_empty() && !self.expected.is_empty()
    }

    fn give_up(&mut self) {
        self.incomplete |= !self.expected.is_empty();
        self.expected.clear();
    }

    /// When the expected turns stop counting.
    fn follow_by(&self, wait: Duration) -> Option<Instant> {
        if !self.waits() {
            return None;
        }
        let idle = self
            .idle_since
            .map(|since| since + wait.saturating_sub(self.waited));
        // A turn of the CLI's own that runs may be the expected one.
        let hard = self.last_end.map(|end| end + HARD_WAIT).filter(|_| !self.answering);
        idle.into_iter().chain(hard).min()
    }
}

/// What a turn and the writer give a new execution.
pub(super) struct Room {
    /// The turn has not ended.
    pub(super) open: bool,
    pub(super) deadline: Option<Instant>,
    pub(super) execution: Option<OwnedSemaphorePermit>,
    pub(super) tree: Option<OwnedSemaphorePermit>,
}

/// An end of an execution, ready to be emitted.
pub(super) struct End {
    pub(super) turn: u64,
    pub(super) data: Value,
    pub(super) place: Option<OwnedSemaphorePermit>,
}

/// A tree that is final.
pub(super) struct Final {
    pub(super) turn: u64,
    pub(super) complete: bool,
    pub(super) place: Option<OwnedSemaphorePermit>,
}

pub(super) struct Trees {
    limits: Option<Limits>,
    follow_wait: Duration,
    trees: BTreeMap<u64, Tree>,
    reported: BTreeSet<u64>,
    /// Turns up to this one may have been reported and forgotten.
    floor: u64,
    hidden: BTreeSet<Key>,
    reassigned: BTreeMap<Key, u64>,
    /// The highest key whose entry in `reassigned` was dropped for room.
    forgotten: Option<Key>,
    /// The limit a joined tree breaks, until the driver takes it.
    broken: Option<String>,
}

impl Trees {
    pub(super) fn new(limits: Option<Limits>) -> Self {
        Self {
            limits,
            follow_wait: crate::base::hooks::session_control_timeout("session-agent-follow")
                .unwrap_or(FOLLOW_WAIT),
            trees: BTreeMap::new(),
            reported: BTreeSet::new(),
            floor: 0,
            hidden: BTreeSet::new(),
            reassigned: BTreeMap::new(),
            forgotten: None,
            broken: None,
        }
    }

    /// Whether this chat shows agents, and so has trees.
    pub(super) fn shown(&self) -> bool {
        self.limits.is_some()
    }

    pub(super) fn has_tree(&self, turn: u64) -> bool {
        self.trees.contains_key(&turn)
    }

    /// Whether the turn had a tree that is final.
    pub(super) fn is_final(&self, turn: u64) -> bool {
        !self.has_tree(turn) && (turn <= self.floor || self.reported.contains(&turn))
    }

    /// Whether the ends of this execution and of its tree have their places.
    pub(super) fn has_room(&self, turn: u64, room: &Room) -> bool {
        let tree = self.trees.get(&turn).is_some_and(|tree| tree.place.is_some());
        room.execution.is_some() && (tree || room.tree.is_some())
    }

    /// An execution that is not published: nothing about it is shown.
    pub(super) fn hide(&mut self, data: &Value) {
        if self.hidden.len() == HIDDEN {
            self.hidden.pop_first();
        }
        self.hidden.insert(key(data));
    }

    /// Whether later events of this execution are dropped: it was never shown,
    /// or it may have been moved and its turn is no longer known.
    pub(super) fn is_hidden(&self, data: &Value) -> bool {
        let key = key(data);
        self.hidden.contains(&key)
            || (self.forgotten.as_ref().is_some_and(|forgotten| key <= *forgotten)
                && self.turn_of(data).is_none())
    }

    /// An execution that was given to another turn than its own: the app saw
    /// that turn on its start, so everything later of it has it too.
    pub(super) fn reassign(&mut self, data: &Value, turn: u64) {
        if self.reassigned.len() == HIDDEN
            && let Some((dropped, _)) = self.reassigned.pop_first()
        {
            self.forgotten = self.forgotten.take().max(Some(dropped));
        }
        self.reassigned.insert(key(data), turn);
    }

    /// The turn an execution was moved to, while that is known.
    pub(super) fn reassigned_turn(&self, data: &Value) -> Option<u64> {
        let key = key(data);
        let running = || {
            let mut trees = self.trees.values();
            trees.find_map(|tree| Some(tree.running.get(&key).filter(|run| run.moved)?.turn))
        };
        self.reassigned.get(&key).copied().or_else(running)
    }

    /// The turn of a running or reassigned execution.
    pub(super) fn turn_of(&self, data: &Value) -> Option<u64> {
        if let Some(turn) = self.reassigned_turn(data) {
            return Some(turn);
        }
        let key = key(data);
        let mut trees = self.trees.values();
        trees.find_map(|tree| Some(tree.running.get(&key)?.turn))
    }

    /// An execution was reported as running. The text of the limit it breaks.
    pub(super) fn started(&mut self, turn: u64, data: Value, room: Room) -> Option<String> {
        let limits = self.limits?;
        let key = key(&data);
        let moved = self.reassigned.contains_key(&key);
        let running: usize = self.trees.values().map(|tree| tree.running.len()).sum();
        let parent = data["parent_agent_id"].as_str();
        let depth = parent.map_or(1, |parent| {
            let known = self.trees.values().find_map(|tree| tree.depths.get(parent));
            known.copied().unwrap_or(1) + 1
        });
        let told = self.is_final(turn);
        let tree = self.trees.entry(turn).or_insert_with(|| Tree {
            open: room.open,
            shown: true,
            deadline: room.deadline,
            place: room.tree,
            told,
            ..Tree::default()
        });
        tree.starts += 1;
        tree.depths.insert(key.0.clone(), depth);
        let broken = sub_agents::broken_limit(limits, running as u64 + 1, tree.starts, depth);
        let execution = Execution { turn, data, place: room.execution, moved };
        tree.running.insert(key, execution);
        broken
    }

    /// The end of a running execution, else nothing: an execution ends once.
    /// `follows` says that the CLI will answer for it in a turn of its own.
    pub(super) fn ended(&mut self, data: Value, follows: bool, now: Instant) -> Option<End> {
        let key = key(&data);
        let tree = self.trees.values_mut().find(|tree| tree.running.contains_key(&key))?;
        let execution = tree.running.remove(&key)?;
        tree.last_end = Some(now);
        if follows {
            tree.expected.insert(key);
        }
        Some(End { turn: execution.turn, data, place: execution.place })
    }

    /// Every execution still running ends now, as stopped.
    pub(super) fn end_all(&mut self) -> Vec<End> {
        let ends = self.trees.values_mut().flat_map(|tree| {
            std::mem::take(&mut tree.running).into_values()
        });
        ends.map(|execution| {
            let mut data = execution.data;
            data["state"] = json!("stopped");
            data["result"] = Value::Null;
            data["truncated"] = json!(false);
            End { turn: execution.turn, data, place: execution.place }
        })
        .collect()
    }

    /// The turn that started a tree ended. `shown` is false for a turn of the
    /// CLI's own that the app never saw.
    pub(super) fn turn_ended(&mut self, turn: u64, shown: bool) {
        if let Some(tree) = self.trees.get_mut(&turn) {
            tree.open = false;
            tree.shown = shown;
        }
    }

    /// A turn of the CLI's own ended: it is the one that was expected for
    /// `ran`, and its agents join the tree of the user turn it follows.
    pub(super) fn followed(&mut self, cli: u64, follows: Option<u64>, ran: Option<Key>) {
        if let Some(ran) = ran {
            self.answered(&ran);
        }
        let Some(follows) = follows.filter(|turn| self.trees.contains_key(turn)) else {
            return;
        };
        let Some(joined) = self.trees.remove(&cli) else {
            return;
        };
        if let Some(tree) = self.trees.get_mut(&follows) {
            tree.starts += joined.starts;
            tree.running.extend(joined.running);
            tree.depths.extend(joined.depths);
            tree.expected.extend(joined.expected);
            tree.incomplete |= joined.incomplete;
            tree.last_end = tree.last_end.max(joined.last_end);
            let starts = tree.starts;
            let limits = self.limits;
            // A later join that keeps the limits takes nothing back.
            let broken = limits.and_then(|limits| sub_agents::broken_limit(limits, 0, starts, 0));
            self.broken = self.broken.take().or(broken);
        }
    }

    /// The end of this execution has its answer: no turn of the CLI's own is
    /// expected for it.
    pub(super) fn answered(&mut self, execution: &Key) {
        for tree in self.trees.values_mut() {
            tree.expected.remove(execution);
        }
    }

    /// The limit that joining two trees broke, once.
    pub(super) fn take_broken(&mut self) -> Option<String> {
        self.broken.take()
    }

    /// No expected turn comes any more: the CLI's session was left.
    pub(super) fn give_up(&mut self) {
        self.trees.values_mut().for_each(Tree::give_up);
    }

    pub(super) fn mark_incomplete(&mut self) {
        self.trees.values_mut().for_each(|tree| tree.incomplete = true);
    }

    /// Nothing is stopped twice by a deadline that was handled.
    pub(super) fn clear_deadlines(&mut self) {
        self.trees.values_mut().for_each(|tree| tree.deadline = None);
    }

    /// A turn starts: the time from now on does not count as waiting.
    pub(super) fn pause(&mut self, now: Instant) {
        for tree in self.trees.values_mut() {
            if let Some(since) = tree.idle_since.take() {
                tree.waited += now.saturating_duration_since(since);
            }
        }
    }

    /// Run the waits. `idle` is true while no turn runs, `answering` while one
    /// of the CLI's own does. True when a turn deadline passed with agents
    /// still running.
    pub(super) fn advance(&mut self, now: Instant, idle: bool, answering: bool) -> bool {
        let mut stop = false;
        self.pause(now);
        for tree in self.trees.values_mut() {
            tree.answering = answering;
            tree.idle_since = (idle && tree.waits()).then_some(now);
            if tree.follow_by(self.follow_wait).is_some_and(|by| by <= now) {
                tree.give_up();
            }
            if !tree.open && tree.deadline.is_some_and(|by| by <= now) {
                tree.deadline = None;
                stop |= !tree.running.is_empty();
                tree.give_up();
            }
        }
        stop
    }

    /// The next time at which `advance` changes something.
    pub(super) fn deadline(&self) -> Option<Instant> {
        let trees = self.trees.values();
        trees
            .flat_map(|tree| {
                let deadline = tree.deadline.filter(|_| !tree.open);
                [deadline, tree.follow_by(self.follow_wait)]
            })
            .flatten()
            .min()
    }

    /// Take every final tree. `closing` takes also what still waits.
    pub(super) fn take_final(&mut self, closing: bool) -> Vec<Final> {
        if closing {
            self.give_up();
        } else if self.broken.is_some() {
            // The broken limit is said before the end of its tree.
            return Vec::new();
        }
        let done: Vec<u64> = self
            .trees
            .iter()
            .filter(|(_, tree)| !tree.open && tree.running.is_empty() && tree.expected.is_empty())
            .map(|(turn, _)| *turn)
            .collect();
        let mut finals = Vec::new();
        for turn in done {
            let Some(tree) = self.trees.remove(&turn) else {
                continue;
            };
            // An agent that comes back for a reported turn reports no second time.
            if !tree.shown || tree.told || !self.reported.insert(turn) {
                continue;
            }
            if self.reported.len() > REPORTED
                && let Some(forgotten) = self.reported.pop_first()
            {
                self.floor = self.floor.max(forgotten);
            }
            finals.push(Final { turn, complete: !tree.incomplete, place: tree.place });
        }
        finals
    }
}

fn key(data: &Value) -> Key {
    let agent = data["agent_id"].as_str().unwrap_or_default().to_owned();
    (agent, data["execution"].as_u64().unwrap_or_default())
}

#[cfg(test)]
mod tests;
