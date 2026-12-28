//! How the evidence for the user turn of a call or execution flows.

use super::*;

impl Ledger {
    /// Who takes proof from whom.
    pub(super) fn dependents(&self) -> BTreeMap<Node, Vec<Node>> {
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
    pub(super) fn prove(&mut self, mut due: Vec<(Node, Proof)>) {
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

    pub(super) fn prove_call(&mut self, id: &str) -> Proof {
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

    pub(super) fn prove_run(&mut self, native: &str, id: &str) -> Proof {
        let agent = self.agents.get(native)?;
        let proof = self.proof_of(agent, agent.runs.get(id)?);
        let run = self.run_mut(native, id)?;
        run.proof = proof;
        for (low, _) in [run.proof, run.root].into_iter().flatten() {
            run.lowest = run.lowest.min(low);
        }
        proof
    }

    pub(super) fn proof_of(&self, agent: &Agent, run: &Run) -> Proof {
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
}
