//! The stops written to Claude in an app-only session, and their answers.

use super::Step;
use serde_json::Value;
use std::collections::VecDeque;

/// Only an answer later than this many stops is no longer known as one.
const KEPT: usize = 64;

#[derive(Default)]
pub(super) struct Stops {
    written: VecDeque<String>,
    /// The newest one, until it is answered. No other can settle.
    due: Option<String>,
}

impl Stops {
    pub(super) fn sent(&mut self, request: &str) {
        if self.written.len() == KEPT {
            self.written.pop_front();
        }
        self.written.push_back(request.to_owned());
        self.due = Some(request.to_owned());
    }

    /// The next turn expects no answer of this one.
    pub(super) fn turn_ended(&mut self) {
        self.due = None;
    }

    /// What a control reply means if it answers a stop. None for any other,
    /// which is the inventory's to check.
    pub(super) fn answer(&mut self, frame: &Value) -> Option<Step> {
        let id = frame["response"]["request_id"].as_str()?;
        if !self.written.iter().any(|written| written == id) {
            return None;
        }
        // A replaced, repeated or replayed answer settles nothing.
        let settles = frame["isReplay"] != true && self.due.take_if(|due| due == id).is_some();
        Some(if settles { Step::Record } else { Step::Settled })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_newest_stops_are_kept() {
        let mut stops = Stops::default();
        for number in 0..=KEPT {
            stops.sent(&number.to_string());
        }
        let answer = |id: usize| json!({"response":{"request_id":id.to_string()}});
        assert!(stops.answer(&answer(0)).is_none());
        assert!(matches!(stops.answer(&answer(1)), Some(Step::Settled)));
        assert!(matches!(stops.answer(&answer(KEPT)), Some(Step::Record)));
        assert_eq!(stops.written.len(), KEPT);
    }
}
