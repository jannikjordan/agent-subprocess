//! What a held `compact()` turn hears of its compaction. Only the records of
//! the resumed session and of the one command sent count.

use super::super::compaction_records::{Records, Requested, is_record, of_prompt};
use crate::providers::session_events::prefix;
use crate::rules::run_rules::COMPACTION_MESSAGE_BYTES;
use serde_json::Value;

pub(crate) struct Verdict {
    session: String,
    records: Records,
    requested: Requested,
    /// The CLI's sentence for a failure.
    message: Option<String>,
    as_text: bool,
}

impl Verdict {
    pub(super) fn new(session: &str) -> Self {
        Self {
            session: session.to_owned(),
            records: Records::default(),
            requested: Requested::default(),
            message: None,
            as_text: false,
        }
    }

    pub(super) fn record(&mut self, frame: &Value, prompt: &str) {
        // Claude's own command takes no model turn.
        self.as_text |= frame["type"] == "result"
            && of_prompt(frame, prompt)
            && frame["num_turns"].as_u64().is_some_and(|turns| turns > 0);
        let own = is_record(frame)
            && frame["session_id"] == self.session.as_str()
            && of_prompt(frame, prompt);
        if !own || !self.records.admit(frame) {
            return;
        }
        self.requested.record(frame);
        if let Some(message) = frame["compact_error"].as_str() {
            self.message = cleaned(message);
        }
    }

    /// Started, succeeded and bounded by the record of a manual compaction.
    pub(crate) fn compacted(&self) -> bool {
        !self.as_text && self.requested.outcome("completed", false) == "completed"
    }

    /// The model answered the command as a prompt.
    pub(crate) fn taken_as_text(&self) -> bool {
        self.as_text
    }

    pub(crate) fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
}

/// Without control characters and at most as long as a chat shows it.
fn cleaned(message: &str) -> Option<String> {
    let plain: String = message.chars().filter(|c| !c.is_control()).collect();
    let plain = prefix(plain.trim(), COMPACTION_MESSAGE_BYTES);
    (!plain.is_empty()).then(|| plain.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SESSION: &str = "session";
    const PROMPT: &str = "prompt";

    fn records() -> [Value; 3] {
        let record = |id: &str, subtype: &str| {
            json!({"type":"system","subtype":subtype,"uuid":id,"session_id":SESSION})
        };
        let mut start = record("a", "status");
        start["status"] = json!("compacting");
        let mut success = record("b", "status");
        success["compact_result"] = json!("success");
        let mut boundary = record("c", "compact_boundary");
        boundary["compact_metadata"] = json!({"trigger":"manual"});
        [start, success, boundary]
    }

    fn verdict(frames: &[Value]) -> Verdict {
        let mut verdict = Verdict::new(SESSION);
        for frame in frames {
            verdict.record(frame, PROMPT);
        }
        verdict
    }

    #[test]
    fn only_the_manual_boundary_of_this_session_and_prompt_proves_it() {
        assert!(verdict(&records()).compacted());
        // Without any one of the records.
        for left_out in 0..3 {
            let mut frames = records().to_vec();
            frames.remove(left_out);
            assert!(!verdict(&frames).compacted(), "{left_out}");
        }
        for (name, value) in [
            ("session_id", json!("other")),
            ("user_message_uuid", json!("other")),
            ("parent_tool_use_id", json!("agent")),
        ] {
            for at in 0..3 {
                let mut frames = records();
                frames[at][name] = value.clone();
                assert!(!verdict(&frames).compacted(), "{name} {at}");
            }
        }
        let mut automatic = records();
        automatic[2]["compact_metadata"]["trigger"] = json!("auto");
        assert!(!verdict(&automatic).compacted());
    }

    #[test]
    fn a_turn_of_the_model_is_no_success_whatever_else_was_reported() {
        let mut frames = records().to_vec();
        frames.push(json!({"type":"result","session_id":SESSION,"num_turns":1}));
        let verdict = verdict(&frames);
        assert!(verdict.taken_as_text() && !verdict.compacted());
    }

    #[test]
    fn a_failure_keeps_a_bounded_sentence_without_control_characters() {
        let mut frames = records();
        frames[1]["compact_result"] = json!("failed");
        frames[1]["compact_error"] = json!(format!("No\u{1b}[31m\n{}", "é".repeat(4096)));
        let verdict = verdict(&frames[..2]);
        assert!(!verdict.compacted());
        let message = verdict.message().unwrap();
        assert!(message.starts_with("No[31m") && message.len() <= COMPACTION_MESSAGE_BYTES);
    }
}
