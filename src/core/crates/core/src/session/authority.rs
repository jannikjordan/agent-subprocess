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
    /// Its execution number once the app was told; 0 before that.
    number: u32,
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
    /// What the app is told about it, and how often it has started.
    card: reports::Card,
    executions: u32,
    /// The last execution the app was told about.
    last: Option<String>,
}

impl Agent {
    /// Its open execution was reported as running.
    fn reported_open(&self) -> bool {
        let open = self.open.as_ref().and_then(|open| self.runs.get(open));
        open.is_some_and(|run| run.number > 0)
    }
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
    /// The turn that asked, whose end takes the request back. 0 is none.
    seen: u64,
    /// The turn that must be open for a grant too. Under a policy a turn of
    /// the CLI's own makes nothing eligible, so this stays the user turn.
    eligible: u64,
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
        execution: Option<u32>,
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
    /// What the app learns about an execution, on the turn it belongs to.
    Update { turn: u64, data: serde_json::Value, follows: bool },
    /// An agent started although sub-agents are switched off.
    Unwanted,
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
    sub_agents: crate::rules::sub_agents::SubAgents,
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
            sub_agents: Default::default(),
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

    /// A new verification of the session holds back every new grant.
    pub fn verifying(&mut self) {
        self.verifying = true;
    }

    pub fn verified(&mut self) {
        self.verifying = false;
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
}

#[cfg(test)]
mod order_tests;
#[cfg(test)]
mod tests;
mod bounds;
mod proof;
mod records;
pub(crate) mod reports;
mod requests;
mod runs;
mod turns;
mod verdict;
