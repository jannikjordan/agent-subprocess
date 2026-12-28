//! The bounds of what the ledger keeps, and what leaves first.

use super::*;

impl Ledger {
    /// Every bound of what is kept. `keep` is the agent of the current record.
    pub(super) fn retain(&mut self, keep: &str) {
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
        // A run the app was told about stays until it ends.
        let unnamed = |agent: &Agent| {
            agent.names.is_empty() && agent.open.is_some() && !agent.reported_open()
        };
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

    /// These agents and every agent above them.
    pub(super) fn with_parents<'a>(&self, natives: impl Iterator<Item = &'a String>) -> BTreeSet<String> {
        let mut kept = BTreeSet::new();
        for native in natives {
            let mut next = Some(native);
            while let Some(native) = next.filter(|native| kept.insert((*native).clone())) {
                next = self.agents.get(native).and_then(|agent| agent.card.parent.as_ref());
            }
        }
        kept
    }

    /// Drop the longest unused agents without an open run. The parents of a
    /// reported open execution stay, so that its events keep naming them.
    fn trim_idle(&mut self, keep: &str) {
        if self.agents.len() <= IDLE_AGENTS {
            return;
        }
        let reported = self.agents.iter().filter(|(_, agent)| agent.reported_open());
        let needed = self.with_parents(reported.map(|(native, _)| native));
        while self.agents.len() > IDLE_AGENTS {
            let idle = || {
                let closed = self.agents.iter().filter(|(_, agent)| agent.open.is_none());
                closed.filter(|(native, _)| !needed.contains(*native))
            };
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
}
