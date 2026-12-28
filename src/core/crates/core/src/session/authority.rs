//! The one ledger for what a sub-agent may be granted. Records become facts
//! here as soon as they are read. Authority is never stored with a request:
//! [`Ledger::verdict`] computes it from the facts, and facts only narrow it.
//! No I/O, no await, no clock: `now` is a parameter.

use super::CONTROL_QUEUE;
use crate::base::failure::Failure;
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
/// Parents kept per call and calls kept per run; more are a conflict.
const EDGES: usize = 8;
/// Ended or replaced runs kept in the whole session.
const ENDED_RUNS: usize = 4096;
/// Agents kept without an open run.
const IDLE_AGENTS: usize = 1024;
/// Codex naming records kept.
const NAMES: usize = 1024;
/// Codex threads with an open run that no record named.
const UNNAMED: usize = 32;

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

/// A stop of the user turns up to `through` covers a run with any evidence for
/// one of them.
fn stops(through: u64, run: &Run) -> bool {
    through > 0 && run.lowest <= through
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
    /// An interrupt was asked for; it is supervised once it was sent.
    due: bool,
    sent: Option<Instant>,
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

/// What proof flows through.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    Call(String),
    Run(String, String),
}

#[derive(Clone)]
struct Request {
    /// Names this instance: the CLI may reuse the request ID.
    ticket: u64,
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

/// How a request ends without an answer of the app.
#[derive(Clone, Copy)]
enum End {
    Withdraw,
    Refuse { notice: bool },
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
        /// The app is told: it never saw a card.
        notice: bool,
    },
}

const REFUSE: Verdict = Verdict::Refuse { notice: false };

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
        /// Names the instance for `verdict` and `answered`.
        ticket: u64,
        turn: u64,
        agent_id: Option<String>,
        /// The card settles with the execution, not with the user turn.
        detached: bool,
    },
    /// The CLI gets a refusal. A shown card ends.
    Refuse {
        request: String,
        ticket: u64,
        shown: bool,
        notice: bool,
    },
    /// The CLI gave the request up; no answer.
    Withdraw {
        request: String,
        ticket: u64,
        shown: bool,
    },
    /// Claude's interrupt stops the whole tree and names one of its runs.
    Interrupt { agent: String, run: String },
    /// A Codex start stayed without proof.
    StartNotice,
}

#[derive(Clone)]
pub(crate) struct Ledger {
    codex: bool,
    children: ChildRequests,
    /// The driver decides by an automatic policy.
    policy: bool,
    scope: u64,
    latest: u64,
    /// The last turn number given out, to the app's turns and the CLI's own.
    turns: u64,
    /// The turn of the CLI's own that the main agent works in.
    main_turn: Option<u64>,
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
    tickets: u64,
    /// Actions of requests that already ended.
    due: Vec<Action>,
    /// The time of the last sweep: what it did not do is still a deadline.
    swept: Option<Instant>,
}

impl Ledger {
    /// A Claude session starts unverified.
    pub fn new(provider: Provider, children: ChildRequests, policy: bool) -> Self {
        Self {
            codex: provider == Provider::Codex,
            children,
            policy,
            scope: RandomState::new().hash_one(0),
            latest: 0,
            turns: 0,
            main_turn: None,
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
            tickets: 0,
            due: Vec::new(),
            swept: None,
        }
    }

    /// The app answers for a sub-agent.
    fn person(&self) -> bool {
        self.children == ChildRequests::Detached
    }

    /// No open turn grants anything any more.
    pub fn close_turns(&mut self) {
        self.open.clear();
    }

    /// Whether the user turn grants nothing. `u64::MAX` asks about the session.
    pub fn is_turn_closed(&self, turn: u64) -> bool {
        self.closed || turn != u64::MAX && !self.open.contains(&turn)
    }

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

    /// A new verification of the session holds back every new grant.
    pub fn verifying(&mut self) {
        self.verifying = true;
    }

    pub fn verified(&mut self) {
        self.verifying = false;
    }

    /// The adapter gives up its process: what is not shown is never shown.
    pub fn refuse_unshown(&mut self) {
        self.end_requests(|request| (!request.shown).then_some(End::Refuse { notice: false }));
    }

    /// The CLI process is given up and reports no more ends: every open run
    /// ends here, and every open request is refused. A later record of one of
    /// these runs opens nothing.
    pub fn process_ended(&mut self) {
        self.end_requests(|_| Some(End::Refuse { notice: false }));
        let open: Vec<_> = self
            .agents
            .iter()
            .filter_map(|(native, agent)| Some((native.clone(), agent.open.clone()?)))
            .collect();
        for (native, run) in open {
            self.ended(&native, &run);
        }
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

    fn run_mut(&mut self, native: &str, run: &str) -> Option<&mut Run> {
        self.agents.get_mut(native)?.runs.get_mut(run)
    }

    /// Every bound of what is kept. `keep` is the agent of the current record.
    fn retain(&mut self, keep: &str) {
        while self.ended.len() > ENDED_RUNS {
            if let Some((native, run)) = self.ended.pop_front() {
                if let Some(agent) = self.agents.get_mut(&native) {
                    agent.runs.remove(&run);
                }
                self.lost = true;
            }
        }
        while self.calls.len() > CALLS {
            if let Some(oldest) = self.call_order.pop_front() {
                self.calls.remove(&oldest);
                self.lost = true;
            }
        }
        if self.codex {
            self.trim_unnamed();
        }
        self.trim_idle(keep);
    }

    /// The oldest open run of an unnamed Codex thread leaves. Ended runs stay.
    fn trim_unnamed(&mut self) {
        let unnamed = |agent: &Agent| agent.names.is_empty() && agent.open.is_some();
        while self.agents.values().filter(|agent| unnamed(agent)).count() > UNNAMED {
            let Some(oldest) = self
                .agents
                .iter()
                .filter(|(_, agent)| unnamed(agent))
                .min_by_key(|(_, agent)| agent.number)
                .map(|(native, _)| native.clone())
            else {
                return;
            };
            let Some(agent) = self.agents.get_mut(&oldest) else {
                return;
            };
            let run = agent.open.take().and_then(|open| agent.runs.remove(&open));
            if run.is_some_and(|run| !run.noticed) {
                self.due.push(Action::StartNotice);
            }
            if agent.runs.is_empty() {
                self.agents.remove(&oldest);
            }
        }
    }

    /// Drop the longest unused agents without an open run.
    fn trim_idle(&mut self, keep: &str) {
        while self.agents.len() > IDLE_AGENTS {
            let idle = || self.agents.iter().filter(|(_, agent)| agent.open.is_none());
            if idle().count() <= IDLE_AGENTS {
                return;
            }
            let Some(oldest) = idle()
                .filter(|(native, _)| *native != keep)
                .min_by_key(|(_, agent)| agent.used)
                .map(|(native, _)| native.clone())
            else {
                return;
            };
            if let Some(agent) = self.agents.remove(&oldest) {
                self.names -= agent.names.len();
                self.ended.retain(|(native, _)| *native != oldest);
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
            due: false,
            sent: None,
            revoked: false,
            started,
            noticed: false,
        }
    }

    /// The range that stands for evidence the ledger will not keep: a conflict
    /// that every stop covers.
    fn overflow(&self) -> Proof {
        Some((0, self.latest.max(1)))
    }

    /// A Claude call that starts or resumes a sub-agent. A call without any
    /// sender is the main agent's.
    pub fn call(&mut self, id: &str, by_call: Option<&str>, by_agent: Option<&str>) {
        let turn = self.latest;
        let by_run = by_agent.and_then(|agent| {
            let run = self.agents.get(agent)?.open.clone()?;
            Some((agent.to_owned(), run))
        });
        let overflow = self.overflow();
        if !self.calls.contains_key(id) {
            self.call_order.push_back(id.to_owned());
        }
        let call = self.calls.entry(id.to_owned()).or_default();
        let before = call.proof;
        if by_call.is_none() && by_agent.is_none() && turn > 0 {
            call.proof = join(call.proof, Some((turn, turn)));
        }
        let new_parents = usize::from(by_call.is_some_and(|by| !call.by.contains(by)))
            + usize::from(by_run.as_ref().is_some_and(|run| !call.runs.contains(run)));
        if call.by.len() + call.runs.len() + new_parents > EDGES {
            call.proof = join(call.proof, overflow);
        } else {
            call.by.extend(by_call.map(str::to_owned));
            call.runs.extend(by_run);
        }
        self.retain("");
        self.prove(vec![(Node::Call(id.to_owned()), before)]);
    }

    /// A Codex spawn or follow-up record names a thread. `item_started` is its
    /// `item/started` form, after which a new execution is due.
    pub fn named(&mut self, native: &str, sender: Sender, item_started: bool, now: Instant) {
        let room = self.names < NAMES;
        let agent = self.touch(native);
        if item_started || agent.runs.is_empty() {
            agent.awaiting = Some(now + PLACE_WAIT);
        }
        if room && agent.names.insert(sender) {
            self.names += 1;
        }
        self.retain(native);
        let runs = self.agents.get(native).into_iter().flat_map(|agent| {
            agent
                .runs
                .iter()
                .map(|(run, facts)| (Node::Run(native.to_owned(), run.clone()), facts.proof))
        });
        let seeds = runs.collect();
        self.prove(seeds);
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
                self.ended.push_back((native.to_owned(), replaced));
            }
            for request in &mut self.requests {
                if request.agent.as_deref() == Some(native) && request.run.is_none() {
                    request.run = Some(run.to_owned());
                }
            }
        }
        let overflow = self.overflow();
        let mut before = None;
        if let Some(known) = self.run_mut(native, run) {
            before = known.proof;
            match origin {
                Origin::Call(Some(call)) if !known.calls.contains(call) => {
                    if known.calls.len() < EDGES {
                        known.calls.insert(call.to_owned());
                    } else {
                        known.proof = join(known.proof, overflow);
                    }
                }
                Origin::Call(_) => {}
                Origin::Root(turn) => {
                    known.root = join(known.root, turn.map(|turn| (turn, turn)));
                }
            }
        }
        self.retain(native);
        self.prove(vec![(Node::Run(native.to_owned(), run.to_owned()), before)]);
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
        agent.open.take_if(|open| open == run);
        // A start that never came is no longer awaited. A record that named the
        // agent during this run stays pending.
        if state.is_none() {
            agent.awaiting = None;
        }
        agent
            .runs
            .entry(run.to_owned())
            .and_modify(|run| run.state = State::Ended)
            .or_insert(tombstone);
        self.ended.push_back((native.to_owned(), run.to_owned()));
        self.end_requests(|request| {
            if request.agent.as_deref() != Some(native) {
                return None;
            }
            match &request.run {
                Some(of) if of == run => Some(End::Withdraw),
                // It may belong to this run: it needs an answer.
                None => Some(End::Refuse { notice: false }),
                _ => None,
            }
        });
        self.retain(native);
    }

    /// Remove every request the closure ends and queue its last action.
    fn end_requests(&mut self, mut end: impl FnMut(&Request) -> Option<End>) {
        let due = &mut self.due;
        self.requests.retain(|request| {
            let Some(end) = end(request) else {
                return true;
            };
            let (request, ticket, shown) = (request.id.clone(), request.ticket, request.shown);
            due.push(match end {
                End::Withdraw => Action::Withdraw {
                    request,
                    ticket,
                    shown,
                },
                End::Refuse { notice } => Action::Refuse {
                    request,
                    ticket,
                    shown,
                    notice,
                },
            });
            false
        });
    }

    /// A new approval request, whose ticket is returned. `answered_before` says
    /// that an answer to an earlier request of this ID was already written. An
    /// open request of the same ID is withdrawn first; the next sweep also
    /// returns that after an error.
    pub fn asked(
        &mut self,
        id: &str,
        asker: Option<Asker<'_>>,
        answered_before: bool,
        now: Instant,
    ) -> Result<u64, Failure> {
        let open = self.due.len();
        self.end_requests(|request| (request.id == id).then_some(End::Withdraw));
        let replaced = self.due.len() > open;
        // Without the opt-in a Claude app cannot tell a sub-agent apart, so
        // without a policy its request lives like the main agent's.
        let as_main = !self.codex && self.children == ChildRequests::AsBefore && !self.policy;
        let cli = self.main_turn.filter(|_| asker.is_none() && !self.policy);
        let seen = cli.or_else(|| self.open.get(&self.latest).copied()).unwrap_or(0);
        let (agent, run, until) = match asker.filter(|_| !as_main) {
            None => (None, None, now),
            Some(Asker { agent, execution }) => {
                let known = self.touch(agent);
                let run = execution.map(str::to_owned).or_else(|| known.open.clone());
                let until = *known.until.get_or_insert(now + PLACE_WAIT);
                self.retain(agent);
                (Some(agent.to_owned()), run, until)
            }
        };
        self.tickets += 1;
        let ticket = self.tickets;
        self.requests.push(Request {
            ticket,
            id: id.to_owned(),
            agent,
            run,
            seen,
            until,
            shown: false,
            unrecorded: false,
        });
        // One ID cannot name two actions of Codex.
        if answered_before || replaced && self.codex {
            self.end_requests(|request| {
                (request.ticket == ticket).then_some(End::Refuse { notice: false })
            });
        }
        if let Err(failure) = self.bound_waiting(now) {
            // The adapter refuses it with this failure.
            self.requests.retain(|request| request.ticket != ticket);
            return Err(failure);
        }
        Ok(ticket)
    }

    /// Keep the bounds of the requests that cannot be decided yet.
    fn bound_waiting(&mut self, now: Instant) -> Result<(), Failure> {
        if self
            .requests
            .iter()
            .filter(|request| !request.shown)
            .count()
            > CONTROL_QUEUE
        {
            return Err(Failure::protocol(
                "The provider has too many live approvals.",
            ));
        }
        let waiting: Vec<usize> = (0..self.requests.len())
            .filter(|&index| self.holds(&self.requests[index], now, Hold::Record))
            .collect();
        if waiting.len() > WAITING {
            self.requests[waiting[0]].until = now;
        }
        Ok(())
    }

    fn holds(&self, request: &Request, now: Instant, by: Hold) -> bool {
        matches!(self.judge(request, now), Verdict::Wait(hold) if hold == by)
    }

    /// Whether a request waits only for the verification of the session.
    pub fn held_by_verification(&self, now: Instant) -> bool {
        self.requests
            .iter()
            .any(|request| self.holds(request, now, Hold::Verification))
    }

    /// The request got its answer at the write commit, before its ID can be
    /// used again. `ends_authority` is a cancel or an accepted plan: it ends the
    /// one Codex run of the request, and else the whole tree.
    pub fn answered(&mut self, ticket: u64, ends_authority: bool) {
        let index = self
            .requests
            .iter()
            .position(|request| request.ticket == ticket);
        let request = index.map(|index| self.requests.remove(index));
        if !ends_authority {
            return;
        }
        match request {
            Some(Request {
                agent: Some(agent),
                run: Some(run),
                ..
            }) if self.codex => {
                if let Some(run) = self.run_mut(&agent, &run) {
                    run.revoked = true;
                }
            }
            _ => {
                self.stop();
            }
        }
    }

    /// The CLI used the ID for something the ledger does not judge: no earlier
    /// request of it is left, shown or not.
    pub fn dropped(&mut self, id: &str) {
        self.end_requests(|request| (request.id == id).then_some(End::Withdraw));
    }

    /// Whether a record of this session named or started the thread.
    pub fn named_thread(&self, native: &str) -> bool {
        self.agents
            .get(native)
            .is_some_and(|agent| !agent.names.is_empty())
    }

    /// The CLI withdrew a request. Codex names the thread, which has to be the
    /// one that asked (`None` is the main thread).
    pub fn cancelled(&mut self, id: &str, thread: Option<&str>) {
        let codex = self.codex;
        self.end_requests(|request| {
            let asked = !codex || request.agent.as_deref() == thread;
            (request.id == id && asked).then_some(End::Withdraw)
        });
    }

    /// Stop every sub-agent of the turns so far, also those reported later, and
    /// refuse their open requests. The driver closes the turns themselves.
    /// Whether this changed anything.
    pub fn stop(&mut self) -> bool {
        let through = std::mem::replace(&mut self.stopped_through, self.latest);
        let open = self.due.len();
        self.end_requests(|request| {
            request
                .agent
                .is_some()
                .then_some(End::Refuse { notice: false })
        });
        through != self.latest || self.due.len() > open
    }

    fn stopped(&self, run: &Run) -> bool {
        stops(self.stopped_through, run)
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
        !self.codex && self.stopping()
    }

    /// Since when the earliest interrupted run is awaited.
    pub fn interrupted_since(&self) -> Option<Instant> {
        self.open_runs().filter_map(|(.., run)| run.sent).min()
    }

    /// Every open run with its agent.
    fn open_runs_mut(&mut self) -> impl Iterator<Item = (&String, &String, &mut Run)> {
        self.agents.iter_mut().filter_map(|(native, agent)| {
            let open = agent.open.as_ref()?;
            Some((native, open, agent.runs.get_mut(open)?))
        })
    }

    /// The adapter sent an interrupt: of one Codex run, or of the whole tree,
    /// also one of a turn. Whether a run is awaited because of it.
    pub fn interrupt_sent(&mut self, of: Option<(&str, &str)>, now: Instant) -> bool {
        let through = self.stopped_through;
        let mut awaited = false;
        for (native, open, run) in self.open_runs_mut() {
            let covered = of.is_none_or(|of| of == (native.as_str(), open.as_str()));
            if covered && stops(through, run) {
                run.due = true;
                run.sent.get_or_insert(now);
                awaited = true;
            }
        }
        awaited
    }

    fn take_interrupts(&mut self) -> Vec<Action> {
        let through = self.stopped_through;
        let mut due = Vec::new();
        for (native, open, run) in self.open_runs_mut() {
            if stops(through, run) && !run.due {
                run.due = true;
                due.push(Action::Interrupt {
                    agent: native.clone(),
                    run: open.clone(),
                });
            }
        }
        // One interrupt stops the whole tree of Claude.
        if !self.codex {
            due.truncate(1);
        }
        due
    }

    /// When an open Codex run of an unnamed thread stops counting, if ever.
    fn unnamed_until(&self, agent: &Agent, run: &Run) -> Option<Instant> {
        let ours = run.root.is_some_and(|(low, _)| low > 0);
        (self.codex && agent.names.is_empty() && !ours)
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
    pub fn deadline(&self) -> Option<Instant> {
        let requests = self
            .requests
            .iter()
            .filter(|request| !request.shown)
            .map(|request| request.until);
        let runs = self.open_runs().flat_map(|(_, agent, run)| {
            let notice = (self.codex && !run.noticed && run.proof.is_none())
                .then(|| run.started.map(|started| started + PLACE_WAIT))
                .flatten();
            [notice, self.unnamed_until(agent, run)]
        });
        let awaiting = self.agents.values().filter_map(|agent| agent.awaiting);
        requests
            .chain(runs.flatten())
            .chain(awaiting)
            .filter(|by| self.swept.is_none_or(|at| *by > at))
            .min()
    }

    fn take_notices(&mut self, now: Instant) -> Vec<Action> {
        if !self.codex {
            return Vec::new();
        }
        let through = self.stopped_through;
        let mut due = Vec::new();
        for (.., run) in self.open_runs_mut() {
            let late = run.started.is_some_and(|at| at + PLACE_WAIT <= now);
            if late && !run.noticed && run.proof.is_none() && !stops(through, run) {
                run.noticed = true;
                due.push(Action::StartNotice);
            }
        }
        due
    }

    /// Who takes proof from whom.
    fn dependents(&self) -> BTreeMap<Node, Vec<Node>> {
        let mut map: BTreeMap<Node, Vec<Node>> = BTreeMap::new();
        for (id, call) in &self.calls {
            let calls = call.by.iter().map(|by| Node::Call(by.clone()));
            let runs = call
                .runs
                .iter()
                .map(|(a, r)| Node::Run(a.clone(), r.clone()));
            for from in calls.chain(runs) {
                map.entry(from).or_default().push(Node::Call(id.clone()));
            }
        }
        for (native, agent) in &self.agents {
            for (id, run) in &agent.runs {
                let calls = run.calls.iter().map(|call| Node::Call(call.clone()));
                let senders = agent.names.iter().filter(|_| run.root.is_some());
                let senders = senders.filter_map(|sender| match sender {
                    Sender::Turn(_) => None,
                    Sender::Run { agent, run } => Some(Node::Run(agent.clone(), run.clone())),
                });
                for from in calls.chain(senders) {
                    let to = Node::Run(native.clone(), id.clone());
                    map.entry(from).or_default().push(to);
                }
            }
        }
        map
    }

    /// Join the evidence of what changed, and of what depends on it. Each entry
    /// carries the proof before its record.
    fn prove(&mut self, mut due: Vec<(Node, Proof)>) {
        let mut dependents = None;
        while let Some((node, before)) = due.pop() {
            let after = match &node {
                Node::Call(id) => self.prove_call(id),
                Node::Run(agent, run) => self.prove_run(agent, run),
            };
            if after == before {
                continue;
            }
            let map = dependents.get_or_insert_with(|| self.dependents());
            for next in map.get(&node).into_iter().flatten() {
                let proof = match next {
                    Node::Call(id) => self.calls.get(id).and_then(|call| call.proof),
                    Node::Run(agent, run) => self
                        .agents
                        .get(agent)
                        .and_then(|agent| agent.runs.get(run))
                        .and_then(|run| run.proof),
                };
                due.push((next.clone(), proof));
            }
        }
    }

    fn prove_call(&mut self, id: &str) -> Proof {
        let call = self.calls.get(id)?;
        let by = call.by.iter().filter_map(|by| self.calls.get(by)?.proof);
        let runs = call
            .runs
            .iter()
            .filter_map(|(agent, run)| self.agents.get(agent)?.runs.get(run)?.proof);
        let proof = by
            .chain(runs)
            .fold(call.proof, |all, more| join(all, Some(more)));
        self.calls.get_mut(id)?.proof = proof;
        proof
    }

    fn prove_run(&mut self, native: &str, id: &str) -> Proof {
        let agent = self.agents.get(native)?;
        let proof = self.proof_of(agent, agent.runs.get(id)?);
        let run = self.run_mut(native, id)?;
        run.proof = proof;
        for (low, _) in [run.proof, run.root].into_iter().flatten() {
            run.lowest = run.lowest.min(low);
        }
        proof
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
        // Two different roots conflict. One root needs a record that names the
        // thread; a sender run proves it with its whole range, so a later
        // conflict of the sender reaches this run too.
        let mut proven = (low != high).then_some(run.root);
        for sender in &agent.names {
            let by = match sender {
                Sender::Turn(turn) => (*turn == low).then_some(None),
                Sender::Run { agent, run } => self
                    .agents
                    .get(agent)
                    .and_then(|agent| agent.runs.get(run))
                    .and_then(|run| run.proof)
                    .filter(|&(from, to)| (from..=to).contains(&low))
                    .map(Some),
            };
            if let Some(by) = by {
                proven = Some(join(join(proven.flatten(), by), run.root));
            }
        }
        join(proof, proven.flatten())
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
        if !person && self.codex {
            return Verdict::Refuse { notice: true };
        }
        // For a child, a stopped turn is not open even before the driver says so.
        let seen_open = seen_open && request.seen > self.stopped_through;
        if !person && self.lost || (!person || request.unrecorded) && !seen_open {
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
        let grant = if self.codex {
            one(proof)
        } else if run.is_some() {
            (person || one(proof) == Some(request.seen)).then(|| one(proof).unwrap_or(0))
        } else {
            let known = agent.is_some_and(|agent| !agent.runs.is_empty());
            (seen_open && (person || !known)).then_some(request.seen)
        };
        let unplaced = proof.is_none() && !request.shown && (self.codex || seen_open);
        grant.map_or(Verdict::Refuse { notice: unplaced }, Verdict::Grant)
    }

    /// Whether an allow may be written for this request now.
    pub fn verdict(&self, ticket: u64, now: Instant) -> bool {
        self.requests
            .iter()
            .find(|request| request.ticket == ticket)
            .is_some_and(|request| matches!(self.judge(request, now), Verdict::Grant(_)))
    }

    fn public_id(&self, native: &str) -> Option<String> {
        let number = self.agents.get(native)?.number;
        Some(format!("g{:016x}-{number}", self.scope))
    }

    /// What is due now. Every action is returned once. `turn_running` says that
    /// the CLI still works on a user turn. Claude then holds its interrupts
    /// back. Codex, which passes it until the turn's own interrupt is sent,
    /// holds them back only for a stop of that turn.
    pub fn sweep(&mut self, now: Instant, turn_running: bool) -> Vec<Action> {
        self.swept = Some(now);
        let mut shown = Vec::new();
        let mut refused = BTreeMap::new();
        for index in 0..self.requests.len() {
            let request = &self.requests[index];
            match self.judge(request, now) {
                Verdict::Grant(turn) if !request.shown => {
                    let agent_id = request
                        .agent
                        .as_deref()
                        .filter(|_| self.children != ChildRequests::AsBefore)
                        // An agent that no record names looks like the main one.
                        .filter(|agent| self.agents.get(*agent).is_some_and(|a| !a.runs.is_empty()))
                        .and_then(|agent| self.public_id(agent));
                    let detached = self.person() && request.run.is_some();
                    let request = &mut self.requests[index];
                    request.shown = true;
                    request.unrecorded = request.agent.is_some() && request.run.is_none();
                    shown.push(Action::Show {
                        request: request.id.clone(),
                        ticket: request.ticket,
                        turn,
                        agent_id,
                        detached,
                    });
                }
                Verdict::Refuse { notice } => {
                    refused.insert(request.ticket, notice);
                }
                _ => {}
            }
        }
        self.end_requests(|request| {
            refused
                .get(&request.ticket)
                .map(|&notice| End::Refuse { notice })
        });
        let mut actions = std::mem::take(&mut self.due);
        actions.append(&mut shown);
        // A Claude interrupt would hit a healthy turn too.
        let idle = !turn_running && self.open.iter().all(|turn| *turn <= self.stopped_through);
        // Codex stops each thread on its own, so only the stopped turn waits.
        let codex = self.codex && (!turn_running || self.latest > self.stopped_through);
        if codex || !self.codex && idle {
            actions.extend(self.take_interrupts());
        }
        actions.extend(self.take_notices(now));
        actions
    }
}

#[cfg(test)]
mod order_tests;
#[cfg(test)]
mod tests;
