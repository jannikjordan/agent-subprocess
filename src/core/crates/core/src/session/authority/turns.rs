//! Turn numbers and which turns may still grant.

use super::*;

impl Ledger {
    /// The CLI went on in a new session. Its spawn proofs and requests start
    /// afresh; turns, tickets and public agent numbers only grow. Claude lets
    /// a background agent go on, so each open run stays, as stopped and
    /// awaited: the agents to stop.
    pub fn new_generation(&mut self, now: Instant) -> Vec<String> {
        self.end_requests(|_| Some(End::Refuse { notice: false }));
        let open: Vec<String> = self.open_runs().map(|(native, ..)| native.clone()).collect();
        let kept = self.with_parents(open.iter());
        self.agents.retain(|native, _| kept.contains(native));
        for agent in self.agents.values_mut() {
            agent.names.clear();
            (agent.awaiting, agent.until) = (None, None);
        }
        for (.., run) in self.open_runs_mut() {
            (run.due, run.revoked) = (true, true);
            run.sent.get_or_insert(now);
        }
        self.calls.clear();
        self.call_order.clear();
        self.ended.clear();
        self.names = 0;
        self.lost = false;
        self.main_turn = None;
        open
    }

    /// Claude confirmed that it stopped this agent.
    pub fn stop_confirmed(&mut self, native: &str) {
        let open = self.agents.get(native).and_then(|agent| agent.open.clone());
        if let Some(run) = open {
            self.ended(native, &run);
        }
    }

    /// Claude's interrupt stops the whole tree, so no new turn may start while
    /// a stopped run is left.
    pub fn holds_new_turn(&self) -> bool {
        // A reset revokes the runs it left: their stops are awaited too.
        !self.codex && (self.stopping() || self.open_runs().any(|(.., run)| run.revoked))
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

    /// The request's grant lasts only while `turn` is open, too; turn 0 never is.
    pub fn bind(&mut self, ticket: u64, turn: u64) {
        if let Some(request) = self.requests.iter_mut().find(|request| request.ticket == ticket) {
            request.eligible = turn;
        }
    }

    /// The user turn grants nothing any more.
    pub fn turn_closed(&mut self, turn: u64) {
        self.open.remove(&turn);
        self.main_turn.take_if(|main| *main == turn);
    }

    /// The one turn that the parent of a sub-agent's record is proven to be of.
    pub fn owner_of(&self, by_call: Option<&str>, by_agent: Option<&str>) -> Option<u64> {
        let call = by_call.and_then(|id| self.calls.get(id)?.proof);
        let run = by_agent.and_then(|agent| {
            let agent = self.agents.get(agent)?;
            agent.runs.get(agent.open.as_ref()?)?.proof
        });
        one(join(call, run))
    }

    /// A Claude call that starts or resumes a sub-agent. A call without any
    /// sender is the main agent's.
    pub fn call(&mut self, id: &str, by_call: Option<&str>, by_agent: Option<&str>) {
        // The main agent may work in a turn of the CLI's own.
        let turn = self.main_turn.unwrap_or(self.latest);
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

    #[cfg(all(test, unix))]
    pub(crate) fn has_call(&self, id: &str) -> bool {
        self.calls.contains_key(id)
    }
}
