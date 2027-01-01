//! The open runs: stops, interrupts, and what counts as running.

use super::*;

impl Ledger {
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

    pub(super) fn stopped(&self, run: &Run) -> bool {
        stops(self.stopped_through, run)
    }

    pub(super) fn open_runs(&self) -> impl Iterator<Item = (&String, &Agent, &Run)> {
        self.agents.iter().filter_map(|(native, agent)| {
            let run = agent.runs.get(agent.open.as_ref()?)?;
            Some((native, agent, run))
        })
    }

    /// Whether a stopped run has not ended yet.
    pub fn stopping(&self) -> bool {
        self.open_runs().any(|(.., run)| self.stopped(run))
    }

    /// Since when the earliest interrupted run is awaited.
    pub fn interrupted_since(&self) -> Option<Instant> {
        self.open_runs().filter_map(|(.., run)| run.sent).min()
    }

    /// Every open run with its agent.
    pub(super) fn open_runs_mut(&mut self) -> impl Iterator<Item = (&String, &String, &mut Run)> {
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

    pub(super) fn take_interrupts(&mut self) -> Vec<Action> {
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

    pub(super) fn take_notices(&mut self, now: Instant) -> Vec<Action> {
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
}
