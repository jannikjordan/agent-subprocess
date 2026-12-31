//! The approval requests from arrival to their answer or withdrawal.

use super::*;

impl Ledger {
    /// The adapter gives up its process: what is not shown is never shown.
    pub fn refuse_unshown(&mut self) {
        self.end_requests(|request| (!request.shown).then_some(End::Refuse { notice: false }));
    }

    /// Remove every request the closure ends and queue its last action.
    pub(super) fn end_requests(&mut self, mut end: impl FnMut(&Request) -> Option<End>) {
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
        let user = self.open.get(&self.latest).copied().unwrap_or(0);
        let seen = self.main_turn.filter(|_| asker.is_none() || as_main).unwrap_or(user);
        let eligible = if self.policy { user } else { seen };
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
            eligible,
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

    /// The CLI withdrew a request. Codex names the thread, which has to be the
    /// one that asked (`None` is the main thread).
    pub fn cancelled(&mut self, id: &str, thread: Option<&str>) {
        let codex = self.codex;
        self.end_requests(|request| {
            let asked = !codex || request.agent.as_deref() == thread;
            (request.id == id && asked).then_some(End::Withdraw)
        });
    }
}
