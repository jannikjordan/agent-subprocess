//! The stops written to Claude in an app-only session, and their answers.

use super::Step;
use serde_json::Value;

#[derive(Default)]
pub(super) struct Stops {
    /// In the order written. Only the newest one can settle.
    written: Vec<String>,
    /// The newest one still waits for its answer.
    due: bool,
}

impl Stops {
    pub(super) fn sent(&mut self, request: &str) {
        self.written.push(request.to_owned());
        self.due = true;
    }

    /// The next turn expects no answer of this one.
    pub(super) fn turn_ended(&mut self) {
        self.due = false;
    }

    /// What a control reply means if it answers a stop. None for any other,
    /// which is the inventory's to check.
    pub(super) fn answer(&mut self, frame: &Value) -> Option<Step> {
        let id = frame["response"]["request_id"].as_str()?;
        let (newest, replaced) = self.written.split_last()?;
        let replayed = frame["isReplay"] == true;
        if newest == id && self.due && !replayed {
            self.due = false;
            Some(Step::Record)
        } else {
            // A replaced or replayed answer settles nothing.
            (replaced.iter().any(|sent| sent == id) || newest == id && replayed)
                .then_some(Step::Settled)
        }
    }
}
