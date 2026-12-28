//! Every order of small scripts, then random sequences. After each record the
//! ledger is compared with an oracle that reads only the list of past records
//! and shares nothing with the ledger. Compared is the exact outcome of every
//! request, whether it was ever shown, and which runs were interrupted.

use super::{Action, Asker, Ledger, Origin, Sender};
use crate::providers::Provider;
use crate::session::authority::ChildRequests;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Duration;
use tokio::time::Instant;

type Name = &'static str;

/// Where the start record says the run comes from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum From {
    Nothing,
    Call(Name),
    Root(u64),
}

/// Who sent a Codex record that names a thread.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum By {
    Turn(u64),
    Run(Name, Name),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum E {
    Open,
    TurnEnd,
    Stop,
    /// The driver closes the turns it stopped, without a placement.
    Closed,
    Tick,
    Init,
    Verified,
    Close,
    /// The CLI process is given up.
    Gone,
    /// Call ID, calling agent, call of the calling agent.
    Call(Name, Option<Name>, Option<Name>),
    Start(Name, Name, From),
    End(Name, Name),
    Ask(Name, Option<Name>, Option<Name>),
    Cancel(Name, Option<Name>),
    Named(Name, By),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Person,
    Policy,
    Codex,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Out {
    Wait,
    Grant,
    Refused,
    Withdrawn,
}

// ------------------------------------------------------------------ the ledger

#[derive(Clone)]
struct Run {
    ledger: Ledger,
    codex: bool,
    base: Instant,
    now: Instant,
    turn: u64,
    open: BTreeSet<u64>,
    /// Outcome and "ever shown" of every request in arrival order.
    out: Vec<(Out, bool)>,
    /// The latest open request of an ID.
    pending: BTreeMap<Name, usize>,
    /// An earlier request of a reused ID, until its withdrawal.
    replaced: Option<(Name, usize)>,
    /// The ledger's ticket of each shown request.
    tickets: BTreeMap<Name, u64>,
    /// What the returned interrupts cover.
    sent: BTreeSet<(String, String)>,
}

impl Run {
    fn new(mode: Mode, base: Instant) -> Self {
        let (provider, children) = match mode {
            Mode::Person => (Provider::Claude, ChildRequests::Detached),
            Mode::Policy => (Provider::Claude, ChildRequests::Named),
            Mode::Codex => (Provider::Codex, ChildRequests::Detached),
        };
        let mut ledger = Ledger::new(provider, children, mode == Mode::Policy);
        ledger.verified();
        Self {
            ledger,
            codex: mode == Mode::Codex,
            base,
            now: base,
            turn: 0,
            open: BTreeSet::new(),
            out: Vec::new(),
            pending: BTreeMap::new(),
            replaced: None,
            tickets: BTreeMap::new(),
            sent: BTreeSet::new(),
        }
    }

    fn record(&mut self, record: E) {
        let now = self.now;
        match record {
            E::Open => {
                self.turn += 1;
                self.open.insert(self.turn);
                self.ledger.turn_opened(self.turn);
            }
            E::TurnEnd => {
                if self.turn > 0 {
                    self.ledger.turn_ending(self.turn, now);
                    self.sweep();
                    self.ledger.turn_closed(self.turn);
                    self.open.remove(&self.turn);
                }
            }
            E::Stop => {
                self.ledger.stop();
            }
            E::Closed => {
                for turn in std::mem::take(&mut self.open) {
                    self.ledger.turn_closed(turn);
                }
            }
            E::Tick => self.now = now + Duration::from_secs(5),
            E::Init => self.ledger.verifying(),
            E::Verified => self.ledger.verified(),
            E::Close => self.ledger.close(),
            E::Gone => self.ledger.process_ended(),
            E::Call(id, agent, by) => self.ledger.call(id, by, agent),
            E::Named(agent, by) => {
                let sender = match by {
                    By::Turn(turn) => Sender::Turn(turn),
                    By::Run(agent, run) => Sender::Run {
                        agent: agent.into(),
                        run: run.into(),
                    },
                };
                self.ledger.named(agent, sender, true, now);
            }
            E::Start(agent, run, from) => {
                let origin = match from {
                    From::Call(call) if !self.codex => Origin::Call(Some(call)),
                    From::Root(turn) if self.codex => Origin::Root(Some(turn)),
                    _ if self.codex => Origin::Root(None),
                    _ => Origin::Call(None),
                };
                self.ledger.started(agent, run, origin, now);
            }
            E::End(agent, run) => self.ledger.ended(agent, run),
            E::Ask(id, agent, execution) => {
                let asker = agent.map(|agent| Asker { agent, execution });
                self.ledger
                    .asked(id, asker, false, now)
                    .expect("within the limits");
                // The withdrawal of an earlier request of this ID comes first.
                self.replaced = self.pending.insert(id, self.out.len()).map(|old| (id, old));
                self.out.push((Out::Wait, false));
            }
            E::Cancel(id, thread) => self.ledger.cancelled(id, thread),
        }
        self.sweep();
        for (id, index) in &self.pending {
            let shown = self.out[*index].0 == Out::Grant;
            let granted = self
                .tickets
                .get(id)
                .is_some_and(|&ticket| self.ledger.verdict(ticket, self.now));
            assert_eq!(granted, shown, "verdict of {id}");
        }
    }

    /// An allow must already be refused before the sweep that ends a request.
    fn sweep(&mut self) {
        let allowed: Vec<u64> = self
            .tickets
            .values()
            .copied()
            .filter(|&ticket| self.ledger.verdict(ticket, self.now))
            .collect();
        let before = self.due();
        let actions = self.ledger.sweep(self.now, false);
        let asked: BTreeSet<(String, String)> = actions
            .iter()
            .filter_map(|action| match action {
                Action::Interrupt { agent, run } => Some((agent.clone(), run.clone())),
                _ => None,
            })
            .collect();
        let marked: BTreeSet<_> = self.due().difference(&before).cloned().collect();
        if self.codex {
            assert_eq!(asked, marked, "one interrupt for each run");
        } else {
            // One interrupt stops the whole tree of Claude.
            assert_eq!(asked.len(), usize::from(!marked.is_empty()), "{marked:?}");
            assert!(asked.is_subset(&marked));
        }
        self.sent.extend(marked);
        for action in actions {
            if let Action::Refuse { ticket, .. } = &action {
                assert!(!allowed.contains(ticket), "allowed, then ended");
            }
            self.apply(action);
        }
    }

    fn end(&mut self, request: &str, shown: bool, how: Out) {
        let replaced = self.replaced.take_if(|(id, _)| *id == request);
        let index = replaced.map_or_else(
            || self.pending.remove(request).expect("an open request"),
            |(_, index)| index,
        );
        self.tickets.remove(request);
        assert_eq!(self.out[index].1, shown, "shown flag of {request}");
        self.out[index].0 = how;
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Show {
                request, ticket, ..
            } => {
                let (&id, &index) = self
                    .pending
                    .get_key_value(request.as_str())
                    .expect("an open request");
                self.tickets.insert(id, ticket);
                assert_eq!(self.out[index], (Out::Wait, false), "shown twice");
                self.out[index] = (Out::Grant, true);
            }
            Action::Refuse { request, shown, .. } => self.end(&request, shown, Out::Refused),
            Action::Withdraw { request, shown, .. } => self.end(&request, shown, Out::Withdrawn),
            Action::Interrupt { .. } | Action::StartNotice => {}
            Action::Update { .. } | Action::Unwanted { .. } => {}
        }
    }

    /// The runs the ledger counts as asked to stop.
    fn due(&self) -> BTreeSet<(String, String)> {
        self.ledger
            .agents
            .iter()
            .flat_map(|(native, agent)| {
                agent
                    .runs
                    .iter()
                    .filter(|(_, run)| run.due)
                    .map(move |(id, _)| (native.clone(), id.clone()))
            })
            .collect()
    }

    fn elapsed_ticks(&self) -> u64 {
        (self.now - self.base).as_secs() / 5
    }
}

// --------------------------------------------- the oracle: reads only the history

/// One run in the order in which it opened.
struct Life {
    run: Name,
    opened: usize,
    closed: Option<usize>,
}

/// Answers about one list of records. Nothing here is carried along.
struct Past<'a> {
    h: &'a [E],
    mode: Mode,
    now: usize,
    turns: Vec<u64>,
    lives: RefCell<BTreeMap<Name, Rc<Vec<Life>>>>,
}

/// The state, "ever shown" and "shown without a run" of one request.
type State = (Out, bool, bool);

impl<'a> Past<'a> {
    fn new(h: &'a [E], mode: Mode) -> Self {
        let mut turn = 0;
        let turns = h
            .iter()
            .map(|record| {
                turn += u64::from(*record == E::Open);
                turn
            })
            .collect();
        Self {
            h,
            mode,
            now: h.len() - 1,
            turns,
            lives: RefCell::default(),
        }
    }

    fn first(&self, wanted: E) -> Option<usize> {
        self.h.iter().position(|record| *record == wanted)
    }

    /// The record that ended a run: its end, or the loss of the process that
    /// had started it.
    fn first_end(&self, agent: Name, run: Name) -> Option<usize> {
        let gone = self.h.iter().enumerate().position(|(g, record)| {
            *record == E::Gone
                && self.h[..g]
                    .iter()
                    .any(|r| matches!(*r, E::Start(a, x, _) if (a, x) == (agent, run)))
        });
        self.first(E::End(agent, run)).into_iter().chain(gone).min()
    }

    /// Was user turn `t` open right after record number `at`?
    fn turn_open(&self, t: u64, at: usize) -> bool {
        0 < t
            && t <= self.turns[at]
            && !self.h[..=at].iter().enumerate().any(|(i, record)| {
                *record == E::TurnEnd && self.turns[i] == t
                    || *record == E::Closed && self.turns[i] >= t
            })
    }

    /// For a child, a stopped turn is not open even before it is closed.
    fn open_to_a_child(&self, t: u64, at: usize) -> bool {
        self.turn_open(t, at) && !(0..=at).any(|i| self.h[i] == E::Stop && self.turns[i] >= t)
    }

    /// A run opens with its first start, unless its end is known, and lasts
    /// until its end or the opening of another one.
    fn life(&self, agent: Name) -> Rc<Vec<Life>> {
        if let Some(life) = self.lives.borrow().get(agent) {
            return life.clone();
        }
        let mut starts: Vec<(Name, usize)> = Vec::new();
        for (i, record) in self.h.iter().enumerate() {
            if let E::Start(a, run, _) = *record
                && a == agent
                && !starts.iter().any(|(r, _)| *r == run)
                && self.first_end(a, run).is_none_or(|end| end > i)
            {
                starts.push((run, i));
            }
        }
        let life: Vec<Life> = starts
            .iter()
            .map(|&(run, opened)| Life {
                run,
                opened,
                closed: starts
                    .iter()
                    .map(|&(_, j)| j)
                    .filter(|&j| j > opened)
                    .chain(self.first_end(agent, run))
                    .min(),
            })
            .collect();
        let life = Rc::new(life);
        self.lives.borrow_mut().insert(agent, life.clone());
        life
    }

    /// The records with which the agent was seen to stop working.
    fn ends(&self, agent: Name) -> Vec<usize> {
        let life = self.life(agent);
        let mut out = Vec::new();
        let mut seen = Vec::new();
        for (i, record) in self.h.iter().enumerate() {
            if let E::End(a, run) = *record
                && a == agent
                && !seen.contains(&run)
            {
                seen.push(run);
                let lived = life.iter().find(|l| l.run == run);
                if lived.is_none_or(|l| l.closed == Some(i)) {
                    out.push(i);
                }
            }
        }
        out.extend(
            life.iter()
                .filter_map(|l| l.closed)
                .filter(|&c| matches!(self.h[c], E::Start(..) | E::Gone)),
        );
        out.sort_unstable();
        out
    }

    fn turns_of_call(&self, call: Name, deep: u8) -> BTreeSet<u64> {
        let mut out = BTreeSet::new();
        for (i, record) in self.h.iter().enumerate() {
            if let E::Call(c, agent, by) = *record
                && deep < 9
                && c == call
            {
                if agent.is_none() && by.is_none() && self.turns[i] > 0 {
                    out.insert(self.turns[i]);
                }
                if let Some(by) = by {
                    out.extend(self.turns_of_call(by, deep + 1));
                }
                if let Some(agent) = agent {
                    for l in self.life(agent).iter() {
                        if l.opened < i && l.closed.is_none_or(|closed| i < closed) {
                            out.extend(self.turns_of_run(agent, l.run, deep + 1));
                        }
                    }
                }
            }
        }
        out
    }

    /// The user turns that the records prove for a run.
    fn turns_of_run(&self, agent: Name, run: Name, deep: u8) -> BTreeSet<u64> {
        let mut out = BTreeSet::new();
        let roots: BTreeSet<u64> = self
            .h
            .iter()
            .filter_map(|record| match *record {
                E::Start(a, r, From::Root(turn)) if (a, r) == (agent, run) => Some(turn),
                _ => None,
            })
            .collect();
        if self.mode == Mode::Codex && roots.len() > 1 {
            out.extend(&roots);
        }
        for record in self.h {
            let E::Start(a, r, from) = *record else {
                continue;
            };
            if deep >= 9 || (a, r) != (agent, run) {
                continue;
            }
            match from {
                From::Call(call) if self.mode != Mode::Codex => {
                    out.extend(self.turns_of_call(call, deep + 1));
                }
                From::Root(turn) if self.mode == Mode::Codex => {
                    for record in self.h {
                        match *record {
                            E::Named(a, By::Turn(t)) if a == agent && t == turn => {
                                out.insert(turn);
                            }
                            E::Named(a, By::Run(x, y)) if a == agent => {
                                let sender = self.turns_of_run(x, y, deep + 1);
                                let range = sender.first().zip(sender.last());
                                if range.is_some_and(|(&low, &high)| (low..=high).contains(&turn)) {
                                    out.insert(turn);
                                    out.extend(sender);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// A stop covers what was reported before the next user turn opened, and
    /// everything with any evidence for a turn up to the stopped one.
    fn stopped(&self, agent: Name, run: Name) -> bool {
        let opened = self
            .life(agent)
            .iter()
            .find(|l| l.run == run)
            .expect("a life")
            .opened;
        let mut signs = self.turns_of_run(agent, run, 0);
        if self.mode == Mode::Codex {
            signs.extend(self.h.iter().filter_map(|record| match *record {
                E::Start(a, r, From::Root(turn)) if (a, r) == (agent, run) => Some(turn),
                _ => None,
            }));
        }
        self.h.iter().enumerate().any(|(i, record)| {
            let at = self.turns[i];
            *record == E::Stop
                && at > 0
                && (opened < i || self.turns[opened] == at || signs.iter().any(|&t| t <= at))
        })
    }

    /// What must be true now for the request that arrived at record `at`.
    /// `before` is its last outcome; what ended never comes back.
    fn expected(&self, at: usize, before: State, twin: bool) -> State {
        let (state, shown, unrecorded) = before;
        if matches!(state, Out::Refused | Out::Withdrawn) {
            return before;
        }
        let (h, now) = (self.h, self.now);
        let last = h[now];
        let E::Ask(id, agent, execution) = h[at] else {
            unreachable!("requests come from Ask records")
        };
        let refused = (Out::Refused, shown, unrecorded);
        let withdrawn = (Out::Withdrawn, shown, unrecorded);
        let wait = (Out::Wait, false, false);
        // The CLI took it back, or used its ID again.
        if at < now && matches!(last, E::Ask(i, ..) if i == id) {
            return withdrawn;
        }
        if matches!(last, E::Cancel(i, x) if i == id && (self.mode != Mode::Codex || x == agent)) {
            return withdrawn;
        }
        if at == now && twin && self.mode == Mode::Codex {
            return refused;
        }
        if h.contains(&E::Close) || last == E::Gone || last == E::Stop && agent.is_some() {
            return refused;
        }
        let seen = if self.turn_open(self.turns[at], at) {
            self.turns[at]
        } else {
            0
        };
        let open = |at: usize| match agent {
            Some(_) => self.open_to_a_child(seen, at),
            None => self.turn_open(seen, at),
        };
        let is_open = open(now);
        // The end of the turn places what waits for it, stopped or not.
        let closes_now = last == E::TurnEnd && at < now && seen > 0 && self.turns[now] == seen;
        let verifying = h
            .iter()
            .rev()
            .find(|record| matches!(record, E::Init | E::Verified))
            == Some(&E::Init);
        let Some(agent) = agent else {
            return if !is_open {
                refused
            } else if shown || verifying {
                before
            } else {
                (Out::Grant, true, false)
            };
        };
        let life = self.life(agent);
        let lived = |run: Name| life.iter().find(|l| l.run == run);
        let run = if self.mode == Mode::Codex {
            let run = execution.filter(|&run| lived(run).is_some());
            if let Some(execution) = execution {
                let end = E::End(agent, execution);
                if at < now && last == end && self.first(end) == Some(now) {
                    return match run.and_then(lived) {
                        Some(l) if l.closed != Some(now) => refused,
                        _ => withdrawn,
                    };
                }
                if self.first(end).is_some() {
                    return refused;
                }
            }
            run
        } else {
            let run = life
                .iter()
                .find(|l| l.opened < at && l.closed.is_none_or(|closed| closed > at))
                .or_else(|| {
                    life.iter()
                        .filter(|l| l.opened > at)
                        .min_by_key(|l| l.opened)
                })
                .map(|l| l.run);
            if let E::End(_, ended) = last
                && at < now
                && self.ends(agent).contains(&now)
            {
                if run == Some(ended) && lived(ended).is_some_and(|l| l.closed == Some(now)) {
                    return withdrawn;
                }
                if run.is_none() {
                    return refused;
                }
            }
            run
        };
        if let Some(run) = run
            && (lived(run).is_some_and(|l| l.closed.is_some()) || self.stopped(agent, run))
        {
            return refused;
        }
        let policy = self.mode == Mode::Policy;
        if (policy || unrecorded) && !is_open && !closes_now {
            return refused;
        }
        // The wait: from the agent's first request since it last stopped working.
        let since = self.ends(agent).into_iter().filter(|&x| x < at).max();
        let first = (since.map_or(0, |x| x + 1)..=at)
            .find(|&x| matches!(h[x], E::Ask(_, Some(a), _) if a == agent))
            .expect("the request itself");
        let late = shown || h[first..].contains(&E::Tick);
        let turns = run.map_or_else(BTreeSet::new, |run| self.turns_of_run(agent, run, 0));
        if self.mode == Mode::Codex {
            return if turns.is_empty() && !late {
                wait
            } else if turns.len() == 1 {
                (Out::Grant, true, false)
            } else {
                refused
            };
        }
        if run.is_none() {
            // It needs its own turn. At the end of that turn it is decided first.
            let known = h
                .iter()
                .any(|record| matches!(*record, E::Start(a, ..) | E::End(a, _) if a == agent));
            let yes = !(policy && known) && (!closes_now || open(now - 1));
            if closes_now {
                return (Out::Refused, shown || yes && !verifying, unrecorded);
            }
            if !late {
                return wait;
            }
            if !yes || !is_open {
                return refused;
            }
        } else {
            if (policy || unrecorded) && !is_open {
                return refused;
            }
            if turns.is_empty() && !late {
                return wait;
            }
            if policy && turns != [seen].into() {
                return refused;
            }
        }
        if shown {
            before
        } else if verifying {
            wait
        } else {
            (Out::Grant, true, run.is_none())
        }
    }
}

#[derive(Clone, Default)]
struct Oracle {
    asks: Vec<(usize, State)>,
    sent: BTreeSet<(String, String)>,
}

impl Oracle {
    /// The next oracle. Only outcomes that can never change back are carried.
    fn after(&self, mode: Mode, h: &[E]) -> Self {
        let past = Past::new(h, mode);
        let now = h.len() - 1;
        let mut asks = self.asks.clone();
        let mut twin = false;
        if let E::Ask(id, ..) = h[now] {
            twin = asks.iter().any(|&(at, (state, ..))| {
                matches!(h[at], E::Ask(i, ..) if i == id) && matches!(state, Out::Wait | Out::Grant)
            });
            asks.push((now, (Out::Wait, false, false)));
        }
        for (at, state) in &mut asks {
            *state = past.expected(*at, *state, twin);
        }
        let idle = !(1..=past.turns[now]).any(|t| past.open_to_a_child(t, now));
        let mut sent = self.sent.clone();
        if mode == Mode::Codex || idle {
            let started: BTreeSet<Name> = h
                .iter()
                .filter_map(|record| match *record {
                    E::Start(a, ..) => Some(a),
                    _ => None,
                })
                .collect();
            for agent in started {
                for l in past.life(agent).iter() {
                    if l.closed.is_none() && past.stopped(agent, l.run) {
                        sent.insert((agent.to_owned(), l.run.to_owned()));
                    }
                }
            }
        }
        Self { asks, sent }
    }
}

fn differs(run: &Run, oracle: &Oracle) -> Option<String> {
    let want = oracle.asks.iter().map(|&(_, (out, shown, _))| (out, shown));
    if !run.out.iter().copied().eq(want.clone()) {
        let want: Vec<_> = want.collect();
        return Some(format!("ledger {:?}, oracle {want:?}", run.out));
    }
    let sent = &run.sent;
    (*sent != oracle.sent)
        .then(|| format!("interrupted: ledger {sent:?}, oracle {:?}", oracle.sent))
}

fn step(mode: Mode, run: &mut Run, oracle: &Oracle, h: &[E]) -> Oracle {
    run.record(h[h.len() - 1]);
    let next = oracle.after(mode, h);
    if let Some(bad) = differs(run, &next) {
        panic!(
            "{mode:?}: {bad}\n   after {} ticks: {h:?}",
            run.elapsed_ticks()
        );
    }
    next
}

// --------------------------------------------------------------------- scripts

const O: E = E::Open;
const END_TURN: E = E::TurnEnd;
const X: E = E::Stop;
const CLOSED: E = E::Closed;
const T: E = E::Tick;
const I: E = E::Init;
const V: E = E::Verified;
const C1: E = E::Call("c1", None, None);
const C3: E = E::Call("c3", None, None);
const R1: E = E::Start("A", "r1", From::Call("c1"));
const R2: E = E::Start("A", "r2", From::Call("c3"));
const END1: E = E::End("A", "r1");
const ASK: E = E::Ask("q", Some("A"), None);
const C2: E = E::Call("c2", Some("A"), Some("c1"));
const B1: E = E::Start("B", "b1", From::Call("c2"));
const ASK_B: E = E::Ask("q", Some("B"), None);
const ASK_W: E = E::Ask("q", Some("W"), None);
const MAIN1: E = E::Named("A", By::Turn(1));
const MAIN2: E = E::Named("A", By::Turn(2));
const S1: E = E::Start("A", "r1", From::Root(1));
const S2: E = E::Start("A", "r2", From::Root(2));
const S1_LATE_ROOT: E = E::Start("A", "r1", From::Root(1));
const ASK1: E = E::Ask("q", Some("A"), Some("r1"));
const ASK2: E = E::Ask("p", Some("A"), Some("r2"));

const CLAUDE: [&[E]; 18] = [
    // one child
    &[O, C1, R1, ASK, END1, X, E::Ask("p", Some("A"), None)],
    // end before start, ask after end
    &[O, C1, END1, R1, ASK, T, END1, END_TURN],
    // resumed, late start
    &[O, C1, R1, END1, ASK, C3, R2, T],
    // resumed after a stop
    &[O, C1, R1, X, O, C3, R2, ASK],
    // duplicate end and start after resume
    &[O, C1, R1, END1, R2, END1, R1, ASK],
    // late start, next turn
    &[O, C1, END_TURN, O, R1, ASK, X, T],
    // nested conflict
    &[O, C1, R1, C2, B1, ASK_B, O, END1],
    // resumed parent
    &[O, C1, O, C3, R2, C2, B1, ASK_B],
    // resumed parent, stop
    &[O, C1, X, O, C3, R2, C2, B1, ASK_B],
    // recycled and cancelled
    &[
        O,
        C1,
        R1,
        ASK,
        E::Ask("q", None, None),
        E::Cancel("q", None),
        END_TURN,
        T,
    ],
    // unrecorded
    &[
        O,
        ASK_W,
        T,
        E::Start("W", "w1", From::Nothing),
        X,
        O,
        E::End("W", "w1"),
        END_TURN,
    ],
    // two starts disagree
    &[
        O,
        C1,
        O,
        C3,
        R1,
        E::Start("A", "r1", From::Call("c3")),
        ASK,
        X,
    ],
    // close
    &[O, C1, R1, ASK, T, E::Close, END1],
    // verified again, child
    &[O, C1, R1, I, ASK, V, END1, END_TURN],
    // verified again, main and unrecorded
    &[O, I, E::Ask("m", None, None), ASK_W, T, V, X, END_TURN],
    // stop and turn close apart
    &[O, C1, R1, ASK, E::Ask("m", None, None), X, CLOSED],
    // stop before the first turn
    &[ASK, X, O, C1, R1, T],
    // the process is replaced under a running child
    &[O, C1, R1, ASK, E::Ask("m", None, None), X, E::Gone, R1],
];

const CODEX: [&[E]; 6] = [
    // codex child
    &[O, MAIN1, S1, ASK1, END1, X, E::Cancel("q", Some("B")), T],
    // codex nested, sender proven late
    &[
        O,
        MAIN1,
        S1,
        E::Named("B", By::Run("A", "r1")),
        E::Start("B", "b1", From::Root(1)),
        E::Ask("q", Some("B"), Some("b1")),
        X,
        T,
    ],
    // codex follow-up in two turns
    &[O, O, MAIN1, MAIN2, S1, S2, ASK1, ASK2],
    // codex root of a stopped turn
    &[O, X, O, S1, MAIN1, ASK1, END_TURN, T],
    // codex reused id
    &[O, MAIN1, S1, ASK1, ASK1, E::Cancel("q", Some("A")), T, END1],
    // codex sender whose proof conflicts later
    &[
        O,
        O,
        MAIN2,
        S1_LATE_ROOT,
        E::Named("B", By::Run("A", "r1")),
        E::Start("B", "b1", From::Root(2)),
        E::Start("A", "r1", From::Root(2)),
        E::Ask("q", Some("B"), Some("b1")),
    ],
];

/// The number of distinct orders of a script.
fn orders_of(script: &[E]) -> u64 {
    let factorial = |n: u64| (1..=n).product::<u64>();
    let mut distinct: Vec<(E, u64)> = Vec::new();
    for &record in script {
        match distinct.iter_mut().find(|(r, _)| *r == record) {
            Some((_, count)) => *count += 1,
            None => distinct.push((record, 1)),
        }
    }
    distinct
        .iter()
        .fold(factorial(script.len() as u64), |all, &(_, count)| {
            all / factorial(count)
        })
}

/// Every order; a shared beginning runs once.
fn walk(mode: Mode, run: &Run, oracle: &Oracle, h: &mut Vec<E>, rest: &[E], length: usize) -> u64 {
    let (next, mut count): (&[E], u64) = if rest.is_empty() {
        // Afterwards nothing may still wait without a reason.
        (&[T], 1)
    } else {
        (rest, 0)
    };
    for (index, &record) in next.iter().enumerate() {
        if next[..index].contains(&record) {
            continue;
        }
        let mut run = run.clone();
        h.push(record);
        let oracle = step(mode, &mut run, oracle, h);
        if h.len() <= length {
            let mut left = rest.to_vec();
            left.remove(index);
            count += walk(mode, &run, &oracle, h, &left, length);
        }
        h.pop();
    }
    count
}

fn every_order(mode: Mode, script: &[E]) {
    let run = Run::new(mode, Instant::now());
    let count = walk(
        mode,
        &run,
        &Oracle::default(),
        &mut Vec::new(),
        script,
        script.len(),
    );
    assert_eq!(count, orders_of(script), "no order may be left out");
}

#[test]
fn the_scripts_have_the_number_of_orders_of_the_model() {
    let claude: u64 = CLAUDE.iter().map(|script| 2 * orders_of(script)).sum();
    let codex: u64 = CODEX.iter().map(|script| orders_of(script)).sum();
    assert_eq!(
        claude + codex,
        1_149_120 + 2 * (5040 + 720) + 20_160 + 2 * 20_160
    );
}

macro_rules! claude_orders {
    ($($name:ident = $index:literal),+ $(,)?) => {$(
        mod $name {
            use super::*;

            #[test]
            fn person() {
                every_order(Mode::Person, CLAUDE[$index]);
            }

            #[test]
            fn policy() {
                every_order(Mode::Policy, CLAUDE[$index]);
            }
        }
    )+};
}

claude_orders!(
    one_child = 0,
    end_before_start = 1,
    resumed_late_start = 2,
    resumed_after_stop = 3,
    duplicate_after_resume = 4,
    late_start_next_turn = 5,
    nested_conflict = 6,
    resumed_parent = 7,
    resumed_parent_stop = 8,
    recycled_and_cancelled = 9,
    unrecorded = 10,
    two_starts_disagree = 11,
    closed_session = 12,
    verified_again_child = 13,
    verified_again_main = 14,
    stop_and_close_apart = 15,
    stop_before_the_first_turn = 16,
    process_replaced = 17,
);

macro_rules! codex_orders {
    ($($name:ident = $index:literal),+ $(,)?) => {$(
        #[test]
        fn $name() {
            every_order(Mode::Codex, CODEX[$index]);
        }
    )+};
}

codex_orders!(
    codex_child = 0,
    codex_sender_proven_late = 1,
    codex_follow_up_in_two_turns = 2,
    codex_root_of_a_stopped_turn = 3,
    codex_reused_id = 4,
    codex_sender_conflicts_later = 5,
);

// -------------------------------------------------------------- random sequences

/// SplitMix64 with a fixed seed: the same sequences on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % bound as u64) as usize
    }
}

const SHARDS: u64 = 30;
const SEQUENCES: u64 = 1_500_000;

fn random_sequences(shard: u64) {
    let claude: Vec<E> = CLAUDE
        .concat()
        .into_iter()
        .filter(|record| *record != E::Close)
        .collect();
    let codex = CODEX.concat();
    let mut random = Random(shard + 1);
    let base = Instant::now();
    for _ in 0..SEQUENCES / SHARDS {
        let (mode, pool) = if random.below(4) == 0 {
            (Mode::Codex, &codex)
        } else if random.below(2) == 0 {
            (Mode::Person, &claude)
        } else {
            (Mode::Policy, &claude)
        };
        let mut run = Run::new(mode, base);
        let mut oracle = Oracle::default();
        let mut h = Vec::new();
        for _ in 0..8 + random.below(9) {
            h.push(pool[random.below(pool.len())]);
            oracle = step(mode, &mut run, &oracle, &h);
        }
    }
}

macro_rules! random_shards {
    ($($name:ident = $shard:literal),+ $(,)?) => {$(
        #[test]
        fn $name() {
            random_sequences($shard);
        }
    )+};
}

random_shards!(
    random_00 = 0,
    random_01 = 1,
    random_02 = 2,
    random_03 = 3,
    random_04 = 4,
    random_05 = 5,
    random_06 = 6,
    random_07 = 7,
    random_08 = 8,
    random_09 = 9,
    random_10 = 10,
    random_11 = 11,
    random_12 = 12,
    random_13 = 13,
    random_14 = 14,
    random_15 = 15,
    random_16 = 16,
    random_17 = 17,
    random_18 = 18,
    random_19 = 19,
    random_20 = 20,
    random_21 = 21,
    random_22 = 22,
    random_23 = 23,
    random_24 = 24,
    random_25 = 25,
    random_26 = 26,
    random_27 = 27,
    random_28 = 28,
    random_29 = 29,
);
