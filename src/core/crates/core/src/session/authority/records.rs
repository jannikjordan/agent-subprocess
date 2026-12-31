//! What the CLI's records say about agents and their runs.

use super::*;

impl Ledger {
    pub(super) fn touch(&mut self, native: &str) -> &mut Agent {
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

    pub(super) fn run_mut(&mut self, native: &str, run: &str) -> Option<&mut Run> {
        self.agents.get_mut(native)?.runs.get_mut(run)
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
            number: 0,
        }
    }

    /// The range that stands for evidence the ledger will not keep: a conflict
    /// that every stop covers.
    pub(super) fn overflow(&self) -> Proof {
        Some((0, self.latest.max(1)))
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
        self.report_start(native);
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
                // Before the end is reported: no card of an ended execution stays.
                self.end_requests(|request| {
                    let of = request.agent.as_deref() == Some(native);
                    let of = of && request.run.as_ref() == Some(&replaced);
                    of.then_some(End::Refuse { notice: false })
                });
                self.report_end(native, &replaced, "stopped");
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
        self.report_start(native);
    }

    /// The end of a run. Its start may still be on the way: then the run is
    /// created as ended.
    pub fn ended(&mut self, native: &str, run: &str) {
        self.ended_as(native, run, "stopped");
    }

    /// The end of a run with the state the app is told. False for a run that
    /// had ended.
    pub fn ended_as(&mut self, native: &str, run: &str, outcome: &'static str) -> bool {
        let state = self
            .agents
            .get(native)
            .and_then(|agent| agent.runs.get(run))
            .map(|run| run.state);
        if state.is_some_and(|state| state != State::Open) {
            return false;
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
        // Before the end is reported: no card of an ended execution stays.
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
        self.report_end(native, run, outcome);
        self.retain(native);
        true
    }

    /// Whether a record of this session named or started the thread.
    pub fn named_thread(&self, native: &str) -> bool {
        self.agents
            .get(native)
            .is_some_and(|agent| !agent.names.is_empty())
    }
}
