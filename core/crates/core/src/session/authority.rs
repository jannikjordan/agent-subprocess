//! The one ledger for what a sub-agent may be granted. Records become facts
//! here as soon as they are read. Authority is never stored with a request:
//! [`Ledger::verdict`] computes it from the facts, and facts only narrow it.
//! No I/O, no await, no clock: `now` is a parameter.

use super::CONTROL_QUEUE;
use super::agents::ChildRequests;
use crate::failure::Failure;
use crate::providers::Provider;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::time::Duration;
use tokio::time::Instant;

/// How long a request waits for the record that places it.
pub(crate) const PLACE_WAIT: Duration = Duration::from_secs(5);
/// Requests that may wait for a record.
const WAITING: usize = 32;
/// Claude calls kept.
const CALLS: usize = 1024;
/// Ended or replaced runs kept in the whole session.
const ENDED_RUNS: usize = 4096;
/// Agents kept without an open run.
const IDLE_AGENTS: usize = 1024;
/// Codex naming records kept.
const NAMES: usize = 1024;
/// Codex threads kept that no record named.
const UNNAMED: usize = 32;

/// The lowest and the highest user turn there is proof for. Equal ends are one
/// turn, else the evidence conflicts.
type Proof = Option<(u64, u64)>;

fn join(a: Proof, b: Proof) -> Proof {
    match (a, b) {
        (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
        _ => a.or(b),
    }
}

fn one(proof: Proof) -> Option<u64> {
    proof.filter(|(low, high)| low == high).map(|(low, _)| low)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Open,
    Ended,
    Replaced,
}

#[derive(Clone)]
struct Run {
    state: State,
    proof: Proof,
    /// The lowest user turn there is any evidence for.
    lowest: u64,
    /// The root turns a Codex start named.
    root: Proof,
    /// The calls Claude start records named.
    calls: BTreeSet<String>,
    interrupted: Option<Instant>,
    /// Cancelled by a card: grants nothing, without an interrupt of its own.
    revoked: bool,
    /// When an open run was first reported.
    started: Option<Instant>,
    noticed: bool,
}

/// Who sent a Codex record that names a thread.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Sender {
    Turn(u64),
    Run { agent: String, run: String },
}

#[derive(Clone, Default)]
struct Agent {
    number: u64,
    used: u64,
    open: Option<String>,
    runs: BTreeMap<String, Run>,
    /// Shared by the requests since a run last ended or was replaced.
    until: Option<Instant>,
    names: BTreeSet<Sender>,
    /// Until when a named Codex thread whose start is missing counts as running.
    awaiting: Option<Instant>,
}

#[derive(Clone, Default)]
struct Call {
    proof: Proof,
    /// The calls that made this one.
    by: BTreeSet<String>,
    /// The runs that made this one.
    runs: BTreeSet<(String, String)>,
}

#[derive(Clone)]
struct Request {
    id: String,
    /// None is the main agent.
    agent: Option<String>,
    run: Option<String>,
    /// The user turn open at arrival, 0 is none.
    seen: u64,
    /// The deadline for placing the request.
    until: Instant,
    shown: bool,
    /// It was shown without a run.
    unrecorded: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Hold {
    Record,
    Verification,
}

enum Verdict {
    /// May be shown and allowed, under this user turn label (0 is none).
    Grant(u64),
    Wait(Hold),
    Refuse {
        /// No record placed the request in time.
        unplaced: bool,
    },
}

const REFUSE: Verdict = Verdict::Refuse { unplaced: false };

/// Who asks: the native agent ID, and for Codex the execution it names.
pub(crate) struct Asker<'a> {
    pub agent: &'a str,
    pub execution: Option<&'a str>,
}

/// Where a run comes from, as its start record says.
pub(crate) enum Origin<'a> {
    /// The call of Claude that started or resumed the agent.
    Call(Option<&'a str>),
    /// The user turn of the `rootTurnId` of Codex.
    Root(Option<u64>),
}

/// What the adapter has to do now. `request` is the native request ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Show {
        request: String,
        turn: u64,
        agent_id: Option<String>,
    },
    /// The CLI gets a refusal. A shown card ends.
    Refuse {
        request: String,
        shown: bool,
        notice: bool,
    },
    /// The CLI gave the request up; no answer.
    Withdraw {
        request: String,
        shown: bool,
    },
    Interrupt {
        agent: String,
        run: String,
    },
    /// A Codex start stayed without proof.
    StartNotice,
}

#[derive(Clone)]
pub(crate) struct Ledger {
    provider: Provider,
    children: ChildRequests,
    /// The driver decides by an automatic policy.
    policy: bool,
    scope: u64,
    latest: u64,
    open: BTreeSet<u64>,
    stopped_through: u64,
    closed: bool,
    verifying: bool,
    agents: BTreeMap<String, Agent>,
    agent_count: u64,
    clock: u64,
    calls: BTreeMap<String, Call>,
    call_order: VecDeque<String>,
    ended: VecDeque<(String, String)>,
    names: usize,
    /// Something left, so a repeated record cannot be told from a new one.
    lost: bool,
    requests: Vec<Request>,
    /// Actions of requests that already ended.
    due: Vec<Action>,
}

impl Ledger {
    /// A Claude session starts unverified.
    pub fn new(provider: Provider, children: ChildRequests, policy: bool) -> Self {
        Self {
            provider,
            children,
            policy,
            scope: RandomState::new().hash_one(0),
            latest: 0,
            open: BTreeSet::new(),
            stopped_through: 0,
            closed: false,
            verifying: provider == Provider::Claude,
            agents: BTreeMap::new(),
            agent_count: 0,
            clock: 0,
            calls: BTreeMap::new(),
            call_order: VecDeque::new(),
            ended: VecDeque::new(),
            names: 0,
            lost: false,
            requests: Vec::new(),
            due: Vec::new(),
        }
    }

    fn codex(&self) -> bool {
        self.provider == Provider::Codex
    }

    /// The app answers for a sub-agent.
    fn person(&self) -> bool {
        self.children == ChildRequests::Detached
    }

    /// The user turn a main record proves, 0 is none.
    fn main_turn(&self) -> u64 {
        self.latest
    }

    /// A user turn was sent to the CLI.
    pub fn turn_opened(&mut self, turn: u64) {
        self.latest = turn;
        self.open.insert(turn);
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
    }

    /// A new verification of the session holds back every new grant.
    pub fn verifying(&mut self) {
        self.verifying = true;
    }

    pub fn verified(&mut self) {
        self.verifying = false;
    }

    /// The session closed or failed.
    pub fn close(&mut self) {
        self.closed = true;
    }

    fn touch(&mut self, native: &str) -> &mut Agent {
        self.clock += 1;
        let count = &mut self.agent_count;
        let agent = self.agents.entry(native.to_owned()).or_insert_with(|| {
            *count += 1;
            Agent {
                number: *count,
                ..Agent::default()
            }
        });
        agent.used = self.clock;
        agent
    }

    fn forget(&mut self, native: &str) {
        if let Some(agent) = self.agents.remove(native) {
            self.names -= agent.names.len();
            self.ended.retain(|(of, _)| of != native);
        }
    }

    /// Drop the longest unused agents without an open run.
    fn trim_agents(&mut self, keep: &str) {
        while self.agents.len() > IDLE_AGENTS {
            let idle = || self.agents.iter().filter(|(_, agent)| agent.open.is_none());
            if idle().count() <= IDLE_AGENTS {
                return;
            }
            let oldest = idle()
                .filter(|(native, _)| *native != keep)
                .min_by_key(|(_, agent)| agent.used)
                .map(|(native, _)| native.clone());
            let Some(oldest) = oldest else { return };
            self.forget(&oldest);
            self.lost = true;
        }
    }

    /// Keep the bound of Codex threads that no record named.
    fn trim_unnamed(&mut self) {
        if !self.codex() {
            return;
        }
        let unnamed = |agent: &Agent| agent.names.is_empty() && !agent.runs.is_empty();
        while self.agents.values().filter(|agent| unnamed(agent)).count() > UNNAMED {
            let oldest = self
                .agents
                .iter()
                .filter(|(_, agent)| unnamed(agent))
                .min_by_key(|(_, agent)| agent.number)
                .map(|(native, agent)| {
                    let noticed = agent.runs.values().any(|run| run.noticed);
                    (native.clone(), noticed)
                });
            let Some((oldest, noticed)) = oldest else {
                return;
            };
            self.forget(&oldest);
            if !noticed {
                self.due.push(Action::StartNotice);
            }
        }
    }

    fn retire(&mut self, native: &str, run: &str) {
        self.ended.push_back((native.to_owned(), run.to_owned()));
        if self.ended.len() > ENDED_RUNS
            && let Some((native, run)) = self.ended.pop_front()
        {
            if let Some(agent) = self.agents.get_mut(&native) {
                agent.runs.remove(&run);
            }
            self.lost = true;
        }
    }

    fn new_run(&self, state: State, started: Option<Instant>) -> Run {
        Run {
            state,
            proof: None,
            lowest: self.latest,
            root: None,
            calls: BTreeSet::new(),
            interrupted: None,
            revoked: false,
            started,
            noticed: false,
        }
    }

    /// A Claude call that starts or resumes a sub-agent. A call without any
    /// sender is the main agent's.
    pub fn call(&mut self, id: &str, by_call: Option<&str>, by_agent: Option<&str>) {
        let turn = self.main_turn();
        let by_run = by_agent.and_then(|agent| {
            let run = self.agents.get(agent)?.open.clone()?;
            Some((agent.to_owned(), run))
        });
        if !self.calls.contains_key(id) {
            if self.calls.len() == CALLS
                && let Some(oldest) = self.call_order.pop_front()
            {
                self.calls.remove(&oldest);
                self.lost = true;
            }
            self.call_order.push_back(id.to_owned());
        }
        let call = self.calls.entry(id.to_owned()).or_default();
        if by_call.is_none() && by_agent.is_none() && turn > 0 {
            call.proof = join(call.proof, Some((turn, turn)));
        }
        call.by.extend(by_call.map(str::to_owned));
        call.runs.extend(by_run);
        self.prove();
    }

    /// A Codex spawn or follow-up record names a thread. `item_started` is its
    /// `item/started` form, after which a new execution is due.
    pub fn named(&mut self, native: &str, sender: Sender, item_started: bool, now: Instant) {
        let room = self.names < NAMES;
        let agent = self.touch(native);
        if agent.open.is_none() && (item_started || agent.runs.is_empty()) {
            agent.awaiting = Some(now + PLACE_WAIT);
        }
        if room && agent.names.insert(sender) {
            self.names += 1;
        }
        self.trim_agents(native);
        self.prove();
    }

    /// A start record. A repeated one joins its evidence and opens nothing.
    pub fn started(&mut self, native: &str, run: &str, origin: Origin<'_>, now: Instant) {
        let known = self
            .agents
            .get(native)
            .is_some_and(|agent| agent.runs.contains_key(run));
        if !known {
            let new = self.new_run(State::Open, Some(now));
            let agent = self.touch(native);
            agent.awaiting = None;
            let replaced = agent.open.replace(run.to_owned());
            agent.runs.insert(run.to_owned(), new);
            if let Some(replaced) = replaced {
                agent.until = None;
                if let Some(old) = agent.runs.get_mut(&replaced) {
                    old.state = State::Replaced;
                }
                self.retire(native, &replaced);
            }
            for request in &mut self.requests {
                if request.agent.as_deref() == Some(native) && request.run.is_none() {
                    request.run = Some(run.to_owned());
                }
            }
        }
        if let Some(known) = self
            .agents
            .get_mut(native)
            .and_then(|agent| agent.runs.get_mut(run))
        {
            match origin {
                Origin::Call(call) => known.calls.extend(call.map(str::to_owned)),
                Origin::Root(turn) => {
                    known.root = join(known.root, turn.map(|turn| (turn, turn)));
                }
            }
        }
        self.trim_agents(native);
        self.trim_unnamed();
        self.prove();
    }

    /// The end of a run. Its start may still be on the way: then the run is
    /// created as ended.
    pub fn ended(&mut self, native: &str, run: &str) {
        let state = self
            .agents
            .get(native)
            .and_then(|agent| agent.runs.get(run))
            .map(|run| run.state);
        if state.is_some_and(|state| state != State::Open) {
            return;
        }
        let tombstone = self.new_run(State::Ended, None);
        let agent = self.touch(native);
        agent.until = None;
        agent.awaiting = None;
        agent.open.take_if(|open| open == run);
        agent
            .runs
            .entry(run.to_owned())
            .and_modify(|run| run.state = State::Ended)
            .or_insert(tombstone);
        self.retire(native, run);
        self.remove_requests(|request| {
            if request.agent.as_deref() != Some(native) {
                return None;
            }
            match &request.run {
                Some(of) if of == run => Some(Action::Withdraw {
                    request: request.id.clone(),
                    shown: request.shown,
                }),
                // It may belong to this run: it needs an answer.
                None => Some(refusal(request, false)),
                _ => None,
            }
        });
        self.trim_agents(native);
        self.trim_unnamed();
        self.prove();
    }

    /// End every request the closure gives an action for.
    fn remove_requests(&mut self, mut end: impl FnMut(&Request) -> Option<Action>) {
        let due = &mut self.due;
        self.requests.retain(|request| match end(request) {
            Some(action) => {
                due.push(action);
                false
            }
            None => true,
        });
    }

    /// A new approval request. `answered_before` says that an answer to an
    /// earlier request of this ID was already written. Returns the withdrawal
    /// of an open request of the same ID, which comes first.
    pub fn asked(
        &mut self,
        id: &str,
        asker: Option<Asker<'_>>,
        answered_before: bool,
        now: Instant,
    ) -> Result<Option<Action>, Failure> {
        let old = self.remove(id).map(|old| Action::Withdraw {
            request: old.id,
            shown: old.shown,
        });
        // Without the opt-in a Claude app cannot tell a sub-agent apart, so
        // without a policy its request lives like the main agent's.
        let as_main = !self.codex() && self.children == ChildRequests::AsBefore && !self.policy;
        let asker = asker.filter(|_| !as_main);
        let seen = self.open.get(&self.latest).copied().unwrap_or(0);
        let (agent, run, until) = match asker {
            None => (None, None, now),
            Some(Asker { agent, execution }) => {
                let known = self.touch(agent);
                let run = execution.map(str::to_owned).or_else(|| known.open.clone());
                let until = *known.until.get_or_insert(now + PLACE_WAIT);
                (Some(agent.to_owned()), run, until)
            }
        };
        let request = Request {
            id: id.to_owned(),
            agent,
            run,
            seen,
            until,
            shown: false,
            unrecorded: false,
        };
        // One ID cannot name two actions of Codex.
        if answered_before || old.is_some() && self.codex() {
            self.due.push(refusal(&request, false));
        } else {
            if let Some(agent) = request.agent.clone() {
                self.trim_agents(&agent);
            }
            self.requests.push(request);
            self.bound_waiting(now)?;
        }
        Ok(old)
    }

    fn held(&self, request: &Request, now: Instant, by: Hold) -> bool {
        matches!(self.judge(request, now), Verdict::Wait(hold) if hold == by)
    }

    /// Keep the bounds of the requests that cannot be decided yet.
    fn bound_waiting(&mut self, now: Instant) -> Result<(), Failure> {
        let ledger = &*self;
        let waiting = |by| {
            ledger
                .requests
                .iter()
                .enumerate()
                .filter(move |(_, request)| ledger.held(request, now, by))
                .map(|(index, _)| index)
        };
        if waiting(Hold::Verification).count() > CONTROL_QUEUE {
            return Err(Failure::protocol(
                "The provider has too many live approvals.",
            ));
        }
        let records: Vec<usize> = waiting(Hold::Record).collect();
        if records.len() > WAITING {
            self.requests[records[0]].until = now;
        }
        Ok(())
    }

    fn remove(&mut self, id: &str) -> Option<Request> {
        let index = self.requests.iter().position(|request| request.id == id)?;
        Some(self.requests.remove(index))
    }

    /// The request got its answer.
    pub fn answered(&mut self, id: &str) {
        self.remove(id);
    }

    /// The CLI withdrew a request. Codex names the thread, which has to be the
    /// one that asked (`None` is the main thread).
    pub fn cancelled(&mut self, id: &str, thread: Option<&str>) {
        let codex = self.codex();
        self.remove_requests(|request| {
            (request.id == id && (!codex || request.agent.as_deref() == thread)).then(|| {
                Action::Withdraw {
                    request: request.id.clone(),
                    shown: request.shown,
                }
            })
        });
    }

    /// Stop every sub-agent of the turns so far, also those reported later.
    /// The driver closes the turns themselves.
    pub fn stop(&mut self) {
        if self.latest == 0 {
            return;
        }
        self.stopped_through = self.latest;
        self.remove_requests(|request| request.agent.is_some().then(|| refusal(request, false)));
        self.prove();
    }

    /// Cancel one Codex run.
    pub fn stop_run(&mut self, native: &str, run: &str) {
        if let Some(run) = self
            .agents
            .get_mut(native)
            .and_then(|agent| agent.runs.get_mut(run))
        {
            run.revoked = true;
        }
    }

    fn stopped(&self, run: &Run) -> bool {
        self.stopped_through > 0 && run.lowest <= self.stopped_through
    }

    fn open_runs(&self) -> impl Iterator<Item = (&String, &Agent, &Run)> {
        self.agents.iter().filter_map(|(native, agent)| {
            let run = agent.runs.get(agent.open.as_ref()?)?;
            Some((native, agent, run))
        })
    }

    /// Whether a stopped run has not ended yet.
    pub fn stopping(&self) -> bool {
        self.open_runs().any(|(.., run)| self.stopped(run))
    }

    /// Claude's interrupt stops the whole tree, so no new turn may start while
    /// a stopped run is left.
    pub fn holds_new_turn(&self) -> bool {
        !self.codex() && self.stopping()
    }

    /// Since when the earliest interrupted run is awaited.
    pub fn interrupted_since(&self) -> Option<Instant> {
        self.open_runs()
            .filter_map(|(.., run)| run.interrupted)
            .min()
    }

    /// An interrupt of the whole tree was sent, also one of a turn.
    pub fn interrupted(&mut self, now: Instant) {
        self.take_interrupts(now);
    }

    fn take_interrupts(&mut self, now: Instant) -> Vec<Action> {
        let through = self.stopped_through;
        let mut due = Vec::new();
        for (native, agent) in &mut self.agents {
            let Some(open) = &agent.open else { continue };
            let Some(run) = agent.runs.get_mut(open) else {
                continue;
            };
            if through > 0 && run.lowest <= through && run.interrupted.is_none() {
                run.interrupted = Some(now);
                due.push(Action::Interrupt {
                    agent: native.clone(),
                    run: open.clone(),
                });
            }
        }
        due
    }

    /// When an open Codex run of an unnamed thread stops counting, if ever.
    fn unnamed_until(&self, agent: &Agent, run: &Run) -> Option<Instant> {
        let ours = run.root.is_some_and(|(low, _)| low > 0);
        (self.codex() && agent.names.is_empty() && !ours)
            .then(|| run.started.map(|started| started + PLACE_WAIT))
            .flatten()
    }

    /// Whether the driver has to count a sub-agent as running.
    pub fn running(&self, now: Instant) -> bool {
        self.open_runs()
            .any(|(_, agent, run)| self.unnamed_until(agent, run).is_none_or(|by| now < by))
            || self
                .agents
                .values()
                .any(|agent| agent.awaiting.is_some_and(|by| now < by))
    }

    /// The next time at which `sweep` or `running` changes without a record.
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        let requests = self
            .requests
            .iter()
            .filter(|request| !request.shown)
            .map(|request| request.until);
        let runs = self.open_runs().flat_map(|(_, agent, run)| {
            let notice = (self.codex() && !run.noticed && run.proof.is_none())
                .then(|| run.started.map(|started| started + PLACE_WAIT))
                .flatten();
            [notice, self.unnamed_until(agent, run)]
        });
        let awaiting = self.agents.values().filter_map(|agent| agent.awaiting);
        requests
            .chain(runs.flatten())
            .chain(awaiting)
            .filter(|by| *by > now)
            .min()
    }

    fn take_notices(&mut self, now: Instant) -> Vec<Action> {
        if !self.codex() {
            return Vec::new();
        }
        let through = self.stopped_through;
        let mut due = Vec::new();
        for agent in self.agents.values_mut() {
            let Some(run) = agent.open.as_ref().and_then(|run| agent.runs.get_mut(run)) else {
                continue;
            };
            let late = run.started.is_some_and(|at| at + PLACE_WAIT <= now);
            let stopped = through > 0 && run.lowest <= through;
            if late && !run.noticed && run.proof.is_none() && !stopped {
                run.noticed = true;
                due.push(Action::StartNotice);
            }
        }
        due
    }

    /// Join the evidence until nothing changes.
    fn prove(&mut self) {
        loop {
            let calls: Vec<(String, Proof)> =
                self.calls
                    .iter()
                    .filter_map(|(id, call)| {
                        let by = call.by.iter().filter_map(|by| self.calls.get(by)?.proof);
                        let runs = call.runs.iter().filter_map(|(agent, run)| {
                            self.agents.get(agent)?.runs.get(run)?.proof
                        });
                        let proof = by
                            .chain(runs)
                            .fold(call.proof, |all, more| join(all, Some(more)));
                        (proof != call.proof).then(|| (id.clone(), proof))
                    })
                    .collect();
            let ledger = &*self;
            let runs: Vec<(String, String, Proof)> = ledger
                .agents
                .iter()
                .flat_map(|(native, agent)| {
                    agent.runs.iter().filter_map(move |(id, run)| {
                        let proof = ledger.proof_of(agent, run);
                        (proof != run.proof).then(|| (native.clone(), id.clone(), proof))
                    })
                })
                .collect();
            if calls.is_empty() && runs.is_empty() {
                break;
            }
            for (id, proof) in calls {
                if let Some(call) = self.calls.get_mut(&id) {
                    call.proof = proof;
                }
            }
            for (agent, run, proof) in runs {
                if let Some(run) = self
                    .agents
                    .get_mut(&agent)
                    .and_then(|agent| agent.runs.get_mut(&run))
                {
                    run.proof = proof;
                }
            }
        }
        for run in self
            .agents
            .values_mut()
            .flat_map(|agent| agent.runs.values_mut())
        {
            for (low, _) in [run.proof, run.root].into_iter().flatten() {
                run.lowest = run.lowest.min(low);
            }
        }
    }

    fn proof_of(&self, agent: &Agent, run: &Run) -> Proof {
        let calls = run
            .calls
            .iter()
            .filter_map(|call| self.calls.get(call)?.proof);
        let proof = calls.fold(run.proof, |all, more| join(all, Some(more)));
        let Some((low, high)) = run.root else {
            return proof;
        };
        // Two different roots conflict; one root needs a record naming the thread.
        let proven = low != high
            || agent.names.iter().any(|sender| match sender {
                Sender::Turn(turn) => *turn == low,
                Sender::Run { agent, run } => {
                    let run = self.agents.get(agent).and_then(|agent| agent.runs.get(run));
                    run.is_some_and(|run| one(run.proof) == Some(low))
                }
            });
        if proven { join(proof, run.root) } else { proof }
    }

    fn judge(&self, request: &Request, now: Instant) -> Verdict {
        let verdict = self.may(request, now);
        match verdict {
            Verdict::Grant(_) if self.verifying && !request.shown => {
                Verdict::Wait(Hold::Verification)
            }
            _ => verdict,
        }
    }

    /// The plan's verdict table, apart from the verification.
    fn may(&self, request: &Request, now: Instant) -> Verdict {
        if self.closed {
            return REFUSE;
        }
        let seen_open = self.open.contains(&request.seen);
        let Some(native) = &request.agent else {
            return if seen_open {
                Verdict::Grant(request.seen)
            } else {
                REFUSE
            };
        };
        let person = self.person();
        if self.codex() && !person || !person && self.lost {
            return REFUSE;
        }
        // For a child, a stopped turn is not open even before the driver says so.
        let seen_open = seen_open && request.seen > self.stopped_through;
        if (!person || request.unrecorded) && !seen_open {
            return REFUSE;
        }
        let agent = self.agents.get(native);
        let run = request
            .run
            .as_ref()
            .and_then(|run| agent?.runs.get(run.as_str()));
        if run.is_some_and(|run| self.stopped(run) || run.revoked || run.state != State::Open) {
            return REFUSE;
        }
        let proof = run.and_then(|run| run.proof);
        if proof.is_none() && !request.shown && now < request.until {
            return Verdict::Wait(Hold::Record);
        }
        let unplaced = Verdict::Refuse {
            unplaced: proof.is_none() && !request.shown && (self.codex() || seen_open),
        };
        if self.codex() {
            return one(proof).map_or(unplaced, Verdict::Grant);
        }
        if run.is_some() {
            return if person || one(proof) == Some(request.seen) {
                Verdict::Grant(one(proof).unwrap_or(0))
            } else {
                unplaced
            };
        }
        let known = agent.is_some_and(|agent| !agent.runs.is_empty());
        if seen_open && (person || !known) {
            Verdict::Grant(request.seen)
        } else {
            unplaced
        }
    }

    /// Whether an allow may be written for this request now.
    pub fn verdict(&self, id: &str, now: Instant) -> bool {
        self.requests
            .iter()
            .find(|request| request.id == id)
            .is_some_and(|request| matches!(self.judge(request, now), Verdict::Grant(_)))
    }

    fn public_id(&self, native: &str) -> Option<String> {
        let number = self.agents.get(native)?.number;
        Some(format!("g{:016x}-{number}", self.scope))
    }

    /// What is due now. Every action is returned once.
    pub fn sweep(&mut self, now: Instant) -> Vec<Action> {
        let mut actions = std::mem::take(&mut self.due);
        let mut index = 0;
        while index < self.requests.len() {
            let request = &self.requests[index];
            match self.judge(request, now) {
                Verdict::Grant(turn) if !request.shown => {
                    let agent_id = request
                        .agent
                        .as_deref()
                        .filter(|_| self.children != ChildRequests::AsBefore)
                        .and_then(|agent| self.public_id(agent));
                    let request = &mut self.requests[index];
                    request.shown = true;
                    request.unrecorded = request.agent.is_some() && request.run.is_none();
                    actions.push(Action::Show {
                        request: request.id.clone(),
                        turn,
                        agent_id,
                    });
                    index += 1;
                }
                Verdict::Refuse { unplaced } => {
                    let request = self.requests.remove(index);
                    actions.push(refusal(&request, unplaced));
                }
                _ => index += 1,
            }
        }
        // A Claude interrupt would hit a healthy turn too.
        if self.codex() || self.open.iter().all(|turn| *turn <= self.stopped_through) {
            actions.extend(self.take_interrupts(now));
        }
        actions.extend(self.take_notices(now));
        actions
    }
}

fn refusal(request: &Request, notice: bool) -> Action {
    Action::Refuse {
        request: request.id.clone(),
        shown: request.shown,
        notice,
    }
}

#[cfg(test)]
mod order_tests;
#[cfg(test)]
mod tests;
