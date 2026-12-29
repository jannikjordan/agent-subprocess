//! One compaction of a turn, from its start to its end. Both adapters keep one
//! per turn; the driver adds the end that the CLI never reported.

use crate::providers::session_events::prefix;
use crate::rules::run_rules::COMPACTION_MESSAGE_BYTES;
use serde_json::{Value, json};

/// The kind of the event.
pub(crate) const KIND: &str = "compaction";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trigger {
    Requested,
    Automatic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    Completed,
    Failed,
    Interrupted,
}

impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Automatic => "automatic",
        }
    }
}

impl End {
    fn name(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }

    /// The end of a compaction without a verdict, by how its turn ended. A
    /// turn that succeeded proves no success of the compaction.
    pub(crate) fn of_turn(interrupted: bool) -> Self {
        if interrupted { Self::Interrupted } else { Self::Failed }
    }
}

fn data(status: &str, trigger: Value, message: Option<&str>) -> Value {
    let message = message
        .filter(|text| !text.is_empty())
        .map(|text| prefix(text, COMPACTION_MESSAGE_BYTES));
    json!({"status":status, "trigger":trigger, "message":message})
}

/// An end the driver writes itself, with the trigger of the start.
pub(crate) fn missing_end(end: End, trigger: Value) -> Value {
    data(end.name(), trigger, None)
}

struct Open {
    /// The CLI's ID of it, where it names one.
    item: Option<String>,
    trigger: Option<Trigger>,
    /// The CLI reported success; the record that names the trigger is due.
    succeeded: bool,
}

/// The open compaction of one turn.
#[derive(Default)]
pub(crate) struct Compaction {
    open: Option<Open>,
    /// The last record that ended one; the same one again ends no other.
    record: Option<String>,
}

impl Compaction {
    /// The CLI started one. It reports a running one again, which adds
    /// nothing; after a success the next one begins.
    pub(crate) fn start(&mut self, trigger: Option<Trigger>) -> Vec<Value> {
        let mut events = Vec::new();
        if self.open.as_ref().is_some_and(|open| !open.succeeded) {
            return events;
        }
        events.extend(self.end(End::Completed, None));
        self.open = Some(Open { item: None, trigger, succeeded: false });
        events.push(data("started", json!(trigger.map(Trigger::name)), None));
        events
    }

    /// The start of an item. The one that ended last starts nothing again.
    pub(crate) fn start_item(&mut self, item: Option<&str>, trigger: Option<Trigger>) -> Vec<Value> {
        if item.is_some() && item == self.record.as_deref() {
            return Vec::new();
        }
        let events = self.start(trigger);
        if !events.is_empty()
            && let Some(open) = &mut self.open
        {
            open.item = item.map(str::to_owned);
        }
        events
    }

    /// The end of an item. Another one than the open one ends nothing.
    pub(crate) fn end_item(&mut self, item: Option<&str>) -> Option<Value> {
        self.open.as_ref().filter(|open| open.item.as_deref() == item)?;
        self.record = item.map(str::to_owned);
        self.end(End::Completed, None)
    }

    /// The CLI reports success, and a record still follows.
    pub(crate) fn succeed(&mut self) {
        if let Some(open) = &mut self.open {
            open.succeeded = true;
        }
    }

    /// The record after a success. One without a success says nothing.
    pub(crate) fn boundary(&mut self, record: Option<&str>, trigger: Option<Trigger>) -> Option<Value> {
        if record.is_some() && record == self.record.as_deref() {
            return None;
        }
        let open = self.open.as_mut().filter(|open| open.succeeded)?;
        open.trigger = trigger.or(open.trigger);
        self.record = record.map(str::to_owned);
        self.end(End::Completed, None)
    }

    /// A failure without a trigger of its own.
    pub(crate) fn forget_trigger(&mut self) {
        if let Some(open) = &mut self.open {
            open.trigger = None;
        }
    }

    /// The end of the open compaction, if one is open.
    pub(crate) fn end(&mut self, end: End, message: Option<&str>) -> Option<Value> {
        let open = self.open.take()?;
        Some(data(end.name(), json!(open.trigger.map(Trigger::name)), message))
    }

    /// The turn ends while a success waits for its record. A confirmed
    /// interrupt stays an interrupt.
    pub(crate) fn settle(&mut self, interrupted: bool) -> Option<Value> {
        self.open.as_ref().filter(|open| open.succeeded)?;
        let end = if interrupted { End::Interrupted } else { End::Completed };
        self.end(end, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn statuses(events: &[Value]) -> Vec<&str> {
        events.iter().map(|event| event["status"].as_str().expect("status")).collect()
    }

    #[test]
    fn every_start_has_one_end() {
        let mut open = Compaction::default();
        assert_eq!(statuses(&open.start(Some(Trigger::Automatic))), ["started"]);
        assert!(open.start(Some(Trigger::Automatic)).is_empty());
        assert!(open.boundary(None, None).is_none());
        open.succeed();
        let next = open.start(None);
        assert_eq!(statuses(&next), ["completed", "started"]);
        assert_eq!(next[0]["trigger"], "automatic");
        assert_eq!(open.end(End::Failed, Some("no")).expect("open")["message"], "no");
        assert!(open.end(End::Failed, None).is_none());
        assert!(open.settle(false).is_none());
    }

    #[test]
    fn the_record_after_a_success_names_the_trigger_and_counts_once() {
        let mut open = Compaction::default();
        open.start(None);
        open.succeed();
        let end = open.boundary(Some("one"), Some(Trigger::Requested)).expect("waiting");
        assert_eq!((end["status"].as_str(), end["trigger"].as_str()), (Some("completed"), Some("requested")));
        assert!(open.boundary(Some("one"), None).is_none());
        open.start(None);
        open.succeed();
        assert!(open.boundary(Some("one"), None).is_none());
        assert!(open.boundary(Some("two"), None).is_some());
    }

    #[test]
    fn a_success_without_its_record_settles_with_the_turn() {
        for (interrupted, status) in [(false, "completed"), (true, "interrupted")] {
            let mut open = Compaction::default();
            open.start(Some(Trigger::Automatic));
            assert!(open.settle(interrupted).is_none());
            open.succeed();
            assert_eq!(open.settle(interrupted).expect("waiting")["status"], status);
        }
        assert_eq!(missing_end(End::of_turn(false), Value::Null)["status"], "failed");
        assert_eq!(missing_end(End::of_turn(true), Value::Null)["status"], "interrupted");
    }

    #[test]
    fn a_long_message_is_cut_at_the_limit() {
        let mut open = Compaction::default();
        open.start(None);
        let long = "é".repeat(COMPACTION_MESSAGE_BYTES);
        let message = open.end(End::Failed, Some(&long)).expect("open")["message"].clone();
        assert_eq!(message.as_str().map(str::len), Some(COMPACTION_MESSAGE_BYTES));
    }
}
