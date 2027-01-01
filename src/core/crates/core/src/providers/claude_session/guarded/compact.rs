//! What a held `compact()` turn hears of its compaction. Only the live records
//! of the resumed session and of the one command sent count, up to its result.

use super::super::codec::prompt_match;
use super::super::compaction_records::{Records, Requested, is_record, of_prompt};
use crate::providers::session_events::prefix;
use crate::rules::run_rules::COMPACTION_MESSAGE_BYTES;
use crate::run::run_usage::claude_invocation;
use serde_json::Value;

pub(crate) struct Verdict {
    session: String,
    records: Records,
    requested: Requested,
    /// The CLI's sentence for a failure.
    message: Option<String>,
    as_text: bool,
    /// The result arrived: nothing that follows changes the verdict.
    closed: bool,
    /// That result is this command's and reports no turn of the model.
    answered: bool,
}

impl Verdict {
    pub(super) fn new(session: &str) -> Self {
        Self {
            session: session.to_owned(),
            records: Records::default(),
            requested: Requested::default(),
            message: None,
            as_text: false,
            closed: false,
            answered: false,
        }
    }

    pub(super) fn record(&mut self, frame: &Value, prompt: &str) {
        // A replay marker, however it is written, keeps a record from counting.
        if self.closed || !frame.as_object().is_some_and(claude_invocation) {
            return;
        }
        if frame["type"] == "result" {
            self.close(frame, prompt);
            return;
        }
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

    /// Claude's own command takes no model turn, and its result says so.
    fn close(&mut self, frame: &Value, prompt: &str) {
        self.closed = true;
        let turns = frame["num_turns"].as_u64();
        self.as_text = of_prompt(frame, prompt) && turns.is_some_and(|turns| turns > 0);
        self.answered = turns == Some(0)
            && frame["session_id"] == self.session.as_str()
            && of_prompt(frame, prompt)
            && prompt_match(frame, prompt) == Some(true);
    }

    /// Started, succeeded, bounded by the record of a manual compaction, and
    /// answered without a turn of the model.
    pub(crate) fn compacted(&self) -> bool {
        self.answered && self.requested.outcome("completed", false) == "completed"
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

    fn result(turns: Value) -> Value {
        json!({"type":"result","session_id":SESSION,"num_turns":turns,"user_message_uuid":PROMPT})
    }

    fn finished() -> Vec<Value> {
        records().into_iter().chain([result(json!(0))]).collect()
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
        assert!(verdict(&finished()).compacted());
        // Without any one of the records.
        for left_out in 0..3 {
            let mut frames = finished();
            frames.remove(left_out);
            assert!(!verdict(&frames).compacted(), "{left_out}");
        }
        for (name, value) in [
            ("session_id", json!("other")),
            ("user_message_uuid", json!("other")),
            ("parent_tool_use_id", json!("agent")),
        ] {
            for at in 0..3 {
                let mut frames = finished();
                frames[at][name] = value.clone();
                assert!(!verdict(&frames).compacted(), "{name} {at}");
            }
        }
        let mut automatic = finished();
        automatic[2]["compact_metadata"]["trigger"] = json!("auto");
        assert!(!verdict(&automatic).compacted());
    }

    #[test]
    fn a_turn_of_the_model_is_no_success_whatever_else_was_reported() {
        let mut frames = records().to_vec();
        frames.push(json!({"type":"result","session_id":SESSION,"num_turns":1}));
        frames.push(result(json!(0)));
        let verdict = verdict(&frames);
        assert!(verdict.taken_as_text() && !verdict.compacted());
    }

    #[test]
    fn a_replayed_record_proves_nothing() {
        for (at, marker) in (0..4).flat_map(|at| {
            [json!(true), json!("true"), json!(1), Value::Null].map(|marker| (at, marker))
        }) {
            let mut frames = finished();
            frames[at]["isReplay"] = marker.clone();
            assert!(!verdict(&frames).compacted(), "{at} {marker}");
        }
        let mut live = finished();
        live.iter_mut().for_each(|frame| frame["isReplay"] = json!(false));
        assert!(verdict(&live).compacted());
    }

    #[test]
    fn success_needs_the_result_of_this_command_without_a_turn() {
        for (name, value) in [("num_turns", Value::Null), ("num_turns", json!("0")),
            ("num_turns", json!(-1)), ("num_turns", json!(0.5)), ("session_id", json!("other")),
            ("user_message_uuid", json!("other")), ("user_message_uuid", Value::Null)] {
            let mut frames = finished();
            frames[3][name] = value.clone();
            assert!(!verdict(&frames).compacted(), "{name} {value}");
        }
        for name in ["num_turns", "user_message_uuid"] {
            let mut frames = finished();
            frames[3].as_object_mut().unwrap().remove(name);
            assert!(!verdict(&frames).compacted(), "{name} missing");
        }
    }

    #[test]
    fn a_record_after_the_result_changes_nothing() {
        for late in 0..3 {
            let mut frames = finished();
            let record = frames.remove(late);
            frames.push(record);
            assert!(!verdict(&frames).compacted(), "{late}");
        }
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
