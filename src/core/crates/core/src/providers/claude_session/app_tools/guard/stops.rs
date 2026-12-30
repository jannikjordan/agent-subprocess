//! The stops written to Claude in an app-only session, and their answers.

use super::Step;
use serde_json::Value;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Stops {
    written: HashSet<String>,
    /// The newest one, until it is answered. No other can settle.
    due: Option<String>,
}

impl Stops {
    pub(super) fn sent(&mut self, request: &str) {
        self.written.insert(request.to_owned());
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
        if !self.written.contains(id) {
            return None;
        }
        // A replaced, repeated or replayed answer settles nothing.
        let settles = frame["isReplay"] != true && self.due.take_if(|due| due == id).is_some();
        Some(if settles { Step::Record } else { Step::Settled })
    }
}
