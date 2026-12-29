//! The `get_context_usage` request of a chat: one is out at a time, asked
//! after a turn. No answer, an error or a late one changes no turn.

use super::*;
use crate::providers::context::{KIND, Reading, Readings};

/// The ID space of these requests, so that every earlier one is known.
const PREFIX: &str = "context-";

#[derive(Default)]
pub(super) struct ContextUsage {
    asked: u64,
    /// The request that is out, and until when its answer is waited for.
    open: Option<(u64, Instant)>,
    /// A turn ended while one was out.
    again: bool,
    /// The CLI answered with an error; this process is not asked again.
    refused: bool,
    /// The session was reset in this turn, and the CLI names no window yet.
    reset: bool,
    closing: bool,
    readings: Readings,
}

/// What a reply of one of these requests leads to.
#[derive(Default)]
struct Answered {
    event: Option<Value>,
    request: Option<Value>,
}

impl ContextUsage {
    fn request(&mut self) -> Value {
        self.asked += 1;
        self.open = Some((self.asked, control_deadline(hook_label!("claude-context"))));
        codec::control(&format!("{PREFIX}{}", self.asked), "get_context_usage")
    }

    /// A turn ended: the request to send, if one is due.
    fn turn_ended(&mut self) -> Option<Value> {
        if std::mem::take(&mut self.reset) || self.refused || self.closing {
            return None;
        }
        if self.open.is_some_and(|(_, by)| Instant::now() < by) {
            self.again = true;
            return None;
        }
        Some(self.request())
    }

    /// None for a reply to anything else.
    fn reply(&mut self, frame: &Value) -> Option<Answered> {
        let response = &frame["response"];
        let id = response["request_id"].as_str()?.strip_prefix(PREFIX)?;
        let number = id.parse::<u64>().ok().filter(|number| {
            (1..=self.asked).contains(number) && number.to_string() == id
        })?;
        let mut answered = Answered::default();
        // A reply that was given up, or of the session before a reset.
        if self.open.is_none_or(|(open, _)| open != number) {
            return Some(answered);
        }
        self.open = None;
        if response["subtype"] != "success" {
            self.refused = true;
            return Some(answered);
        }
        self.readings.observe(Reading::claude(&response["response"]));
        answered.event = self.readings.take();
        if std::mem::take(&mut self.again) && !self.closing {
            answered.request = Some(self.request());
        }
        Some(answered)
    }

    /// No request is sent while the chat closes; true, as the loop's flag.
    pub(super) fn close(&mut self) -> bool {
        self.closing = true;
        true
    }

    /// The CLI goes on in a new session.
    pub(super) fn session_reset(&mut self) {
        self.open = None;
        self.again = false;
        self.reset = true;
        self.readings = Readings::default();
    }
}

impl Connection<'_> {
    /// Ask how full the chat is, without waiting for the answer.
    pub(super) fn ask_context(&mut self) {
        if !self.settings.context_events || !self.attested || self.failed {
            return;
        }
        if let Some(request) = self.context.turn_ended() {
            // A lost pipe is reported by the writer.
            let _ = self.send(request);
        }
    }

    /// True when the frame answers one of these requests.
    pub(super) async fn context_reply(&mut self, frame: &Value) -> Result<bool> {
        if frame["type"] != "control_response" {
            return Ok(false);
        }
        let Some(answered) = self.context.reply(frame) else {
            return Ok(false);
        };
        if let Some(data) = answered.event {
            self.events.send(ProviderEvent::SessionEvent(KIND, data)).await?;
        }
        if let Some(request) = answered.request {
            let _ = self.send(request);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id(request: &Value) -> &str {
        request["request_id"].as_str().expect("request ID")
    }

    fn answer(id: &str, subtype: &str, used: u64) -> Value {
        json!({"type":"control_response", "response":{"request_id":id, "subtype":subtype,
            "response":{"totalTokens":used, "maxTokens":100}}})
    }

    #[test]
    fn one_request_is_out_and_a_later_turn_asks_once_more() {
        let mut usage = ContextUsage::default();
        let first = usage.turn_ended().expect("asked");
        assert!(usage.turn_ended().is_none());
        assert!(usage.turn_ended().is_none());
        let answered = usage.reply(&answer(id(&first), "success", 1)).expect("ours");
        assert!(answered.event.is_some());
        let second = answered.request.expect("asked again");
        assert_ne!(id(&first), id(&second));
        // The same number again is not the open one and reports nothing.
        let late = usage.reply(&answer(id(&first), "success", 2)).expect("ours");
        assert!(late.event.is_none() && late.request.is_none());
        assert!(usage.reply(&answer(id(&second), "success", 2)).expect("ours").request.is_none());
    }

    #[test]
    fn only_issued_ids_are_known() {
        let mut usage = ContextUsage::default();
        usage.turn_ended();
        for foreign in ["context-0", "context-2", "context-01", "context-x", "interrupt-1"] {
            assert!(usage.reply(&answer(foreign, "success", 1)).is_none(), "{foreign}");
        }
    }

    #[test]
    fn an_error_ends_the_asking_and_a_reset_drops_the_open_request() {
        let mut usage = ContextUsage::default();
        let first = usage.turn_ended().expect("asked");
        assert!(usage.reply(&answer(id(&first), "error", 1)).expect("ours").event.is_none());
        assert!(usage.turn_ended().is_none());

        let mut usage = ContextUsage::default();
        let first = usage.turn_ended().expect("asked");
        usage.session_reset();
        assert!(usage.reply(&answer(id(&first), "success", 1)).expect("ours").event.is_none());
        assert!(usage.turn_ended().is_none());
        assert!(usage.turn_ended().is_some());
    }

    #[test]
    fn a_request_without_an_answer_expires() {
        let mut usage = ContextUsage::default();
        usage.turn_ended();
        usage.open = usage.open.map(|(number, _)| (number, Instant::now()));
        assert!(usage.turn_ended().is_some());
    }
}
