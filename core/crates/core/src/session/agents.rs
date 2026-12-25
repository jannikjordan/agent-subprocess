//! The sub-agents of one session. Both adapters fill this table; approval
//! routing and stops read it. Nothing else keeps a list of children.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::time::Duration;
use tokio::time::Instant;

/// Agents kept without a running execution below them.
const IDLE: usize = 1024;
/// Ended executions and user turns kept per agent.
const HISTORY: usize = 8;
/// Records that may wait for another record, and how long.
const EARLY_RECORDS: usize = 32;
const EARLY_WAIT: Duration = Duration::from_secs(5);

/// How a session handles the approval requests of its sub-agents.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildRequests {
    /// The SDK did not opt in, so no frame names an agent.
    AsBefore,
    /// An automatic policy: the eligibility of the user turn decides.
    Named,
    /// The app answers, also after the user turn ended.
    Detached,
}

/// The agent execution that asked for an approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Owner {
    /// The core's ID, never the CLI's.
    pub agent_id: String,
    /// The core's number of the execution.
    pub serial: u64,
    /// The request settles with the execution, not with the user turn.
    pub detached: bool,
}

struct Run {
    execution: String,
    serial: u64,
    turn: u64,
    stop_sent: bool,
    revoked: bool,
}

/// Who started an agent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Parent<'a> {
    #[default]
    Unknown,
    Main,
    Agent(Cow<'a, str>),
}

impl Parent<'_> {
    fn into_owned(self) -> Parent<'static> {
        match self {
            Parent::Unknown => Parent::Unknown,
            Parent::Main => Parent::Main,
            Parent::Agent(agent) => Parent::Agent(agent.into_owned().into()),
        }
    }
}

#[derive(Default)]
struct Agent {
    id: u64,
    /// The first one a record proved; a follow-up never changes it.
    parent: Parent<'static>,
    /// User turns for which a spawn or follow-up record named the agent.
    turns: VecDeque<u64>,
    run: Option<Run>,
    ended: VecDeque<String>,
    used: u64,
}

/// Where a native execution stands.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// No start record of this execution arrived.
    Unproven,
    Running,
    Ended,
}

fn remember<T>(history: &mut VecDeque<T>, value: T) {
    if history.len() == HISTORY {
        history.pop_front();
    }
    history.push_back(value);
}

/// Agents by their native ID.
#[derive(Default)]
pub(crate) struct Agents {
    table: HashMap<String, Agent>,
    scope: Option<u64>,
    count: u64,
    executions: u64,
    clock: u64,
    stopped_through: u64,
    /// The adapter holds records that may still start an execution.
    pub unresolved: bool,
}

impl Agents {
    /// Accept a spawn or start record for a user turn. A parent agent must be
    /// known.
    pub fn enter(&mut self, native: &str, parent: Parent<'_>, turn: u64) -> bool {
        if matches!(&parent, Parent::Agent(parent) if !self.knows(parent)) {
            return false;
        }
        self.clock += 1;
        let count = &mut self.count;
        let agent = self.table.entry(native.to_owned()).or_insert_with(|| {
            *count += 1;
            Agent {
                id: *count,
                ..Agent::default()
            }
        });
        agent.used = self.clock;
        if agent.parent == Parent::Unknown {
            agent.parent = parent.into_owned();
        }
        if !agent.turns.contains(&turn) {
            remember(&mut agent.turns, turn);
        }
        self.trim(native);
        true
    }

    /// Forget the longest unused agents without a running execution. Only an
    /// agent that no retained one names as parent leaves.
    fn trim(&mut self, keep: &str) {
        while self.table.len() > IDLE {
            let parents: HashSet<&str> = self
                .table
                .values()
                .filter_map(|agent| match &agent.parent {
                    Parent::Agent(parent) => Some(parent.as_ref()),
                    _ => None,
                })
                .collect();
            let oldest = self
                .table
                .iter()
                .filter(|(native, agent)| {
                    agent.run.is_none() && *native != keep && !parents.contains(native.as_str())
                })
                .min_by_key(|(_, agent)| agent.used)
                .map(|(native, _)| native.clone());
            let Some(oldest) = oldest else {
                break;
            };
            self.table.remove(&oldest);
        }
    }

    pub fn knows(&self, native: &str) -> bool {
        self.table.contains_key(native)
    }

    /// Whether a record named the agent for this user turn.
    pub fn expects(&self, native: &str, turn: u64) -> bool {
        self.table
            .get(native)
            .is_some_and(|agent| agent.turns.contains(&turn))
    }

    /// Whether an execution of this agent ran or runs.
    pub fn started(&self, native: &str) -> bool {
        self.table
            .get(native)
            .is_some_and(|agent| agent.run.is_some() || !agent.ended.is_empty())
    }

    pub fn phase(&self, native: &str, execution: &str) -> Phase {
        match self.table.get(native) {
            Some(Agent { run: Some(run), .. }) if run.execution == execution => Phase::Running,
            Some(agent) if agent.ended.iter().any(|ended| ended == execution) => Phase::Ended,
            _ => Phase::Unproven,
        }
    }

    /// Open an execution of a known agent for a user turn. A repeated record
    /// changes nothing. `Some` holds the execution this one replaced.
    pub fn start(&mut self, native: &str, execution: &str, turn: u64) -> Option<Option<u64>> {
        if self.phase(native, execution) != Phase::Unproven {
            return None;
        }
        let agent = self.table.get_mut(native)?;
        self.executions += 1;
        let replaced = agent.run.replace(Run {
            execution: execution.to_owned(),
            serial: self.executions,
            turn,
            stop_sent: false,
            revoked: false,
        });
        Some(replaced.map(|run| {
            remember(&mut agent.ended, run.execution);
            run.serial
        }))
    }

    /// End an execution and return its number. A completion that arrives
    /// before its start is remembered, so that the start opens nothing.
    pub fn end(&mut self, native: &str, execution: &str) -> Option<u64> {
        if self.phase(native, execution) == Phase::Ended {
            return None;
        }
        let agent = self.table.get_mut(native)?;
        let ended = agent.run.take_if(|run| run.execution == execution);
        remember(&mut agent.ended, execution.to_owned());
        ended.map(|run| run.serial)
    }

    /// The owner of a request the running execution of this agent makes now.
    pub fn owner(&mut self, native: &str, detached: bool) -> Option<Owner> {
        let agent = self.table.get(native)?;
        let (id, serial) = (agent.id, agent.run.as_ref()?.serial);
        let count = self.count;
        let scope = *self
            .scope
            .get_or_insert_with(|| RandomState::new().hash_one(count));
        Some(Owner {
            agent_id: format!("g{scope:016x}-{id}"),
            serial,
            detached,
        })
    }

    fn runs(&self) -> impl Iterator<Item = &Run> {
        self.table.values().filter_map(|agent| agent.run.as_ref())
    }

    /// Whether an execution may still be granted something.
    pub fn authorizes(&self, serial: u64) -> bool {
        self.runs()
            .any(|run| run.serial == serial && !run.revoked && !self.stopped(run.turn))
    }

    pub fn revoke(&mut self, serial: u64) {
        for run in self.table.values_mut().filter_map(|agent| agent.run.as_mut()) {
            run.revoked |= run.serial == serial;
        }
    }

    pub fn revoke_execution(&mut self, native: &str, execution: &str) {
        let run = self.table.get_mut(native).and_then(|agent| agent.run.as_mut());
        if let Some(run) = run.filter(|run| run.execution == execution) {
            run.revoked = true;
        }
    }

    /// The running execution of an agent and its user turn.
    pub fn execution(&self, native: &str) -> Option<(&str, u64)> {
        let run = self.table.get(native)?.run.as_ref()?;
        Some((&run.execution, run.turn))
    }

    /// The user turn an agent works, or last worked, for. 0 is no known turn.
    pub fn turn_of(&self, native: &str) -> Option<u64> {
        let agent = self.table.get(native)?;
        let turn = agent.run.as_ref().map(|run| run.turn);
        turn.or_else(|| agent.turns.back().copied())
    }

    /// Running executions, and records that may still start one.
    pub fn busy(&self) -> bool {
        self.unresolved || self.runs().next().is_some()
    }

    /// A stop covers every execution of this user turn and earlier ones,
    /// including those reported later.
    pub fn stop(&mut self, through: u64) {
        self.stopped_through = self.stopped_through.max(through);
    }

    /// Turn 0 is an execution of no known turn: every stop covers it.
    pub fn stopped(&self, turn: u64) -> bool {
        self.stopped_through > 0 && turn <= self.stopped_through
    }

    /// Whether a stopped execution has not ended yet.
    pub fn stopping(&self) -> bool {
        self.runs().any(|run| self.stopped(run.turn))
    }

    /// Running executions that a stop covers and that were not interrupted yet.
    pub fn take_stops(&mut self) -> Vec<(String, String)> {
        let through = self.stopped_through;
        let covered = |turn| through > 0 && turn <= through;
        self.table
            .iter_mut()
            .filter_map(|(native, agent)| Some((native, agent.run.as_mut()?)))
            .filter(|(_, run)| !run.stop_sent && covered(run.turn))
            .map(|(native, run)| {
                run.stop_sent = true;
                (native.clone(), run.execution.clone())
            })
            .collect()
    }
}

/// Records that wait for another record of their agent. One budget covers all
/// of them, and handling one again never extends its time.
pub(crate) struct Early<T> {
    records: Vec<(String, Instant, T)>,
    /// The deadline of the record being handled again.
    replaying: Option<Instant>,
}

impl<T> Default for Early<T> {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            replaying: None,
        }
    }
}

impl<T> Early<T> {
    /// Hold a record, or hand it back when no more can wait.
    pub fn hold(&mut self, key: &str, record: T) -> Option<T> {
        if self.records.len() == EARLY_RECORDS {
            return Some(record);
        }
        let by = self
            .replaying
            .unwrap_or_else(|| Instant::now() + EARLY_WAIT);
        self.records.push((key.to_owned(), by, record));
        None
    }

    /// The records under a key in arrival order, to be handled again.
    pub fn take(&mut self, key: &str) -> Vec<(Instant, T)> {
        self.records
            .extract_if(.., |(held, ..)| held == key)
            .map(|(_, by, record)| (by, record))
            .collect()
    }

    /// Set while a taken record is handled, so that it keeps its deadline.
    pub fn replaying(&mut self, by: Option<Instant>) {
        self.replaying = by;
    }

    pub fn records(&self) -> impl Iterator<Item = (&str, &T)> {
        self.records
            .iter()
            .map(|(key, _, record)| (key.as_str(), record))
    }

    /// Take the records that still wait, whatever their key.
    pub fn take_all(&mut self, mut wanted: impl FnMut(&str, &T) -> bool) -> Vec<T> {
        self.records
            .extract_if(.., |(key, _, record)| wanted(key, record))
            .map(|(.., record)| record)
            .collect()
    }

    pub fn expired(&mut self) -> Vec<T> {
        let now = Instant::now();
        self.records
            .extract_if(.., |(_, by, _)| *by <= now)
            .map(|(.., record)| record)
            .collect()
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.records.iter().map(|(_, by, _)| *by).min()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[cfg(test)]
mod tests;
