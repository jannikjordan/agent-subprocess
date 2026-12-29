//! How full a chat is: the one reading of both providers, from the numbers the
//! CLI reported.

use serde_json::{Value, json};

/// The hello bit of the context and compaction events.
pub(crate) const FEATURE: &str = "chat_context";
/// The name of the feature in a status.
pub(crate) const USAGE: &str = "context_usage";
/// The setting and feature that names the window the CLI works with.
pub(crate) const WINDOW: &str = "context_window";
/// The kind of the event.
pub(crate) const KIND: &str = "context";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reading {
    used: Option<u64>,
    window: Option<u64>,
}

/// A whole number of tokens that the wire holds.
fn tokens(value: &Value) -> Option<u64> {
    value.as_u64().filter(|&count| i64::try_from(count).is_ok())
}

impl Reading {
    fn of(used: &Value, window: &Value) -> Option<Self> {
        let reading = Self { used: tokens(used), window: tokens(window) };
        (reading.used.is_some() || reading.window.is_some()).then_some(reading)
    }

    /// `thread/tokenUsage/updated`. `last` is the latest model request, so it
    /// is the fill; `total` is a running sum and never read.
    pub(crate) fn codex(params: &Value) -> Option<Self> {
        let usage = &params["tokenUsage"];
        Self::of(&usage["last"]["totalTokens"], &usage["modelContextWindow"])
    }

    /// The reply to `get_context_usage`.
    pub(crate) fn claude(body: &Value) -> Option<Self> {
        Self::of(&body["totalTokens"], &body["maxTokens"])
    }
}

/// The readings of one native session, which drop a repeated equal one.
#[derive(Default)]
pub(crate) struct Readings {
    reported: Option<Reading>,
    next: Option<Reading>,
}

impl Readings {
    pub(crate) fn observe(&mut self, reading: Option<Reading>) {
        if let Some(reading) = reading {
            self.next = Some(reading);
        }
    }

    /// The data of the event that is due.
    pub(crate) fn take(&mut self) -> Option<Value> {
        let reading = self.next.take().filter(|reading| self.reported != Some(*reading))?;
        self.reported = Some(reading);
        Some(json!({"used_tokens":reading.used, "window_tokens":reading.window}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(reading: Option<Reading>) -> Option<Value> {
        let mut readings = Readings::default();
        readings.observe(reading);
        readings.take()
    }

    #[test]
    fn codex_reads_the_last_request_and_never_the_running_sum() {
        let params = json!({"tokenUsage":{"last":{"totalTokens":21}, "total":{"totalTokens":42},
            "modelContextWindow":95000}});
        assert_eq!(read(Reading::codex(&params)), Some(json!({"used_tokens":21, "window_tokens":95000})));
    }

    #[test]
    fn a_missing_or_unusable_number_is_null() {
        for unusable in [Value::Null, json!(-1), json!(1.5), json!("9"), json!(u64::MAX)] {
            let body = json!({"totalTokens":unusable, "maxTokens":200000});
            let expected = json!({"used_tokens":null, "window_tokens":200000});
            assert_eq!(read(Reading::claude(&body)), Some(expected), "{body}");
        }
        assert!(Reading::claude(&json!({})).is_none());
        assert!(Reading::codex(&json!({"tokenUsage":{"total":{"totalTokens":4}}})).is_none());
    }

    #[test]
    fn an_equal_reading_is_reported_once() {
        let mut readings = Readings::default();
        let reading = Reading::claude(&json!({"totalTokens":1, "maxTokens":2}));
        readings.observe(reading);
        assert!(readings.take().is_some());
        readings.observe(reading);
        assert!(readings.take().is_none());
        readings.observe(Reading::claude(&json!({"totalTokens":2, "maxTokens":2})));
        assert!(readings.take().is_some());
    }
}
