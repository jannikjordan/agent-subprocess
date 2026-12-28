//! A provider session that replaces the earlier one in the same chat.

use super::Ledger;

impl Ledger {
    /// The CLI went on in a new session. Its agents, spawn proofs and requests
    /// start afresh; turns, tickets and public agent numbers only grow.
    pub fn new_generation(&mut self) {
        self.process_ended();
        self.agents.clear();
        self.calls.clear();
        self.call_order.clear();
        self.ended.clear();
        self.names = 0;
        self.lost = false;
        self.main_turn = None;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Asker, ChildRequests, Origin};
    use super::*;
    use crate::providers::Provider;
    use tokio::time::Instant;

    #[test]
    fn nothing_of_an_earlier_session_proves_a_later_record() {
        let mut ledger = Ledger::new(Provider::Claude, ChildRequests::Detached, false);
        ledger.call("spawn", None, None);
        ledger.started("agent", "first", Origin::Call(Some("spawn")), Instant::now());
        let asker = Asker { agent: "agent", execution: None };
        ledger.asked("held", Some(asker), false, Instant::now()).unwrap();
        let (turns, tickets, agents) = (ledger.turns, ledger.tickets, ledger.agent_count);
        ledger.new_generation();
        assert!(ledger.requests.is_empty() && ledger.agents.is_empty() && ledger.calls.is_empty());
        ledger.started("agent", "second", Origin::Call(Some("spawn")), Instant::now());
        assert!(ledger.agents["agent"].runs["second"].proof.is_none());
        assert_eq!((ledger.turns, ledger.tickets), (turns, tickets));
        assert!(ledger.agents["agent"].number > agents);
    }
}
