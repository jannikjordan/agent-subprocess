//! What a request may get, and what is due now.

use super::*;

impl Ledger {
    pub(super) fn judge(&self, request: &Request, now: Instant) -> Verdict {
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
            return if seen_open && self.open.contains(&request.eligible) {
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

    pub(super) fn public_id(&self, native: &str) -> Option<String> {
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
                    let (ticket, id) = (request.ticket, request.id.clone());
                    let (native, run) = (request.agent.clone(), request.run.clone());
                    let execution = agent_id.as_ref().zip(native).and_then(|(_, native)| {
                        self.execution_of(&native, run.as_deref())
                    });
                    shown.push(Action::Show {
                        request: id,
                        ticket,
                        turn,
                        agent_id,
                        execution,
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
