use super::approvals;
use crate::base::failure::Result;
use crate::wire::protocol::is_wire_id;
use crate::providers::session_events::{
    self, DATA, IdHistory, TextPrefix, Voice, deltas, emit, file_changes, text_field, tool, tool_text,
};
#[cfg(test)]
use crate::providers::session_events::{EXACT_HISTORY_IDS, IdFilter, json_prefix};
use crate::session::ProviderEvents;
use serde_json::{Value, json};
use std::collections::HashMap;

const OUTPUT_SLOTS: usize = 16;
#[derive(Default)]
pub(super) struct TurnEvents {
    // A reserved command has no prefix until its first delta arrives.
    output: HashMap<String, Option<TextPrefix>>,
    output_history: IdHistory,
    /// How much unfinished output may be kept, where a sub-agent's share of the
    /// session limits it. None for the main agent, whose items bound it.
    pub(super) room: Option<usize>,
}

impl TurnEvents {
    pub async fn notification(
        &mut self,
        from: impl Into<Voice<'_>>,
        method: &str,
        params: &Value,
        events: &ProviderEvents,
    ) -> Result<()> {
        let from = from.into();
        if method == "item/agentMessage/delta" {
            if let Some(text) = params["delta"].as_str() {
                deltas(events, from, text).await?;
            }
            return Ok(());
        }
        let event = match method {
            "item/started" | "item/completed" => {
                self.item(method == "item/completed", &params["item"])
            }
            "item/commandExecution/outputDelta" => self.output(params),
            "item/fileChange/patchUpdated" => {
                patch_event(&params["itemId"], "updated", &params["changes"])
            }
            "turn/diff/updated" => {
                let mut data = tool("turn-diff", "apply_patch", "edit", "updated");
                if let Some(diff) = params["diff"].as_str() {
                    let mut remaining = DATA;
                    tool_text(&mut data, "diff", diff, &mut remaining);
                }
                Some(("tool_call", data))
            }
            "turn/plan/updated" => plan(&params["plan"]).map(|data| ("plan", data)),
            "thread/tokenUsage/updated" => Some(("usage", usage(&params["tokenUsage"]["total"]))),
            _ => None,
        };
        if let Some((kind, data)) = event {
            emit(events, from, kind, data).await?;
        }
        Ok(())
    }

    /// The bytes of unfinished output that are kept.
    pub(super) fn kept(&self) -> usize {
        self.output.values().flatten().map(|saved| saved.text.len()).sum()
    }

    fn item(&mut self, completed: bool, item: &Value) -> Option<(&'static str, Value)> {
        let id = item["id"].as_str().filter(|id| is_wire_id(id))?;
        let status = if !completed {
            "started"
        } else {
            match item["status"].as_str() {
                Some("failed") => "failed",
                Some("declined") => "declined",
                _ => "completed",
            }
        };
        match item["type"].as_str()? {
            "agentMessage" if completed => {
                let mut data = json!({});
                text_field(&mut data, "text", &item["text"]);
                data["text"]
                    .is_string()
                    .then_some(("answer_snapshot", data))
            }
            "commandExecution" => Some(("tool_call", self.command(id, status, item, completed))),
            "fileChange" => patch_event(&item["id"], status, &item["changes"]),
            _ => None,
        }
    }

    fn command(&mut self, id: &str, status: &str, item: &Value, completed: bool) -> Value {
        let mut data = tool(id, "commandExecution", "command", status);
        let mut remaining = DATA;
        if let Some(command) = item["command"].as_str() {
            tool_text(&mut data, "command", command, &mut remaining);
        }
        if let Some(cwd) = item["cwd"].as_str() {
            data["cwd"] = json!(cwd);
        }
        if let Some(exit) = item["exitCode"].as_i64() {
            data["exit_code"] = json!(exit);
        }
        if completed {
            let saved = self.output.remove(id);
            let incomplete = saved.is_none() && self.output_history.may_contain(id);
            self.output_history.remember(id);
            if let Some(output) = item["aggregatedOutput"].as_str() {
                tool_text(&mut data, "output", output, &mut remaining);
            } else if let Some(Some(saved)) = saved {
                tool_text(&mut data, "output", &saved.text, &mut remaining);
                if saved.truncated {
                    data["truncated"] = json!(true);
                }
            } else if incomplete {
                data["truncated"] = json!(true);
            }
        } else if self.output.len() < OUTPUT_SLOTS && !self.output_history.may_contain(id) {
            // Reserve admission while the ID is known fresh. Later filter collisions
            // cannot invalidate it, even before the first delta.
            self.output.entry(id.to_owned()).or_default();
        }
        data
    }

    fn output(&mut self, params: &Value) -> Option<(&'static str, Value)> {
        let id = params["itemId"].as_str().filter(|id| is_wire_id(id))?;
        let Some(delta) = params["delta"].as_str() else {
            // A malformed delta leaves a gap in this command's output.
            if let Some(Some(saved)) = self.output.get_mut(id) {
                saved.truncated = true;
            } else {
                self.output.remove(id);
                self.output_history.remember(id);
            }
            return None;
        };
        self.record_output(id, delta);
        let mut data = tool(id, "commandExecution", "command", "updated");
        let mut remaining = DATA;
        tool_text(&mut data, "output", delta, &mut remaining);
        Some(("tool_call", data))
    }

    fn record_output(&mut self, id: &str, delta: &str) {
        let room = self.room.map(|room| room.saturating_sub(self.kept()));
        let fits = room.map_or(delta, |room| session_events::prefix(delta, room));
        let cut = fits.len() < delta.len();
        let append = |saved: &mut TextPrefix| {
            saved.append(fits);
            saved.truncated |= cut;
        };
        if let Some(saved) = self.output.get_mut(id) {
            append(saved.get_or_insert_with(TextPrefix::default));
            return;
        }
        if self.output_history.may_contain(id) {
            return;
        }
        if self.output.len() < OUTPUT_SLOTS {
            let mut saved = TextPrefix::default();
            append(&mut saved);
            self.output.insert(id.to_owned(), Some(saved));
        } else if !delta.is_empty() {
            self.output_history.remember(id);
        }
    }
}

fn patch_event(id: &Value, status: &str, changes: &Value) -> Option<(&'static str, Value)> {
    let changes = approvals::changes(changes)?;
    let id = id.as_str().filter(|id| is_wire_id(id))?;
    let mut data = tool(id, "apply_patch", "edit", status);
    let mut remaining = DATA;
    file_changes(&mut data, changes, &mut remaining);
    Some(("tool_call", data))
}

fn plan(plan: &Value) -> Option<Value> {
    Some(session_events::plan(plan.as_array()?.iter().filter_map(
        |entry| {
            let text = entry["step"].as_str()?;
            let status = match entry["status"].as_str() {
                Some("inProgress") => "in_progress",
                Some(status @ ("pending" | "completed")) => status,
                _ => return None,
            };
            Some((text, status))
        },
    )))
}

pub(super) fn usage(total: &Value) -> Value {
    let mut usage = serde_json::Map::new();
    for (native, wire) in [
        ("inputTokens", "input_tokens"),
        ("cachedInputTokens", "cached_input_tokens"),
        ("cacheWriteInputTokens", "cache_write_input_tokens"),
        ("outputTokens", "output_tokens"),
        ("reasoningOutputTokens", "reasoning_output_tokens"),
        ("totalTokens", "total_tokens"),
    ] {
        if let Some(count) = total[native].as_u64() {
            usage.insert(wire.to_owned(), json!(count));
        }
    }
    json!({"usage":usage})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replayed_starts_keep_lost_output_incomplete_after_history_overflow() {
        let mut turn = TurnEvents::default();
        let overflow_id = OUTPUT_SLOTS + EXACT_HISTORY_IDS;
        for id in 0..=overflow_id + 1 {
            let started = id == OUTPUT_SLOTS;
            let id = id.to_string();
            if started {
                turn.command(&id, "started", &Value::Null, false);
            }
            turn.record_output(&id, "prefix");
        }
        assert_eq!(turn.output.len(), OUTPUT_SLOTS);
        assert_eq!(
            turn.command("0", "completed", &Value::Null, true)["output"],
            "prefix"
        );

        for older in [OUTPUT_SLOTS, overflow_id, overflow_id + 1] {
            let id = older.to_string();
            turn.command(&id, "started", &Value::Null, false);
            turn.record_output(&id, "suffix");
            let data = turn.command(&id, "completed", &Value::Null, true);
            assert_eq!(data["truncated"], true, "{id}");
            assert!(data.get("output").is_none(), "{id}");
        }
    }

    #[test]
    fn unfinished_output_stays_within_its_room_and_says_so() {
        let mut turn = TurnEvents { room: Some(4), ..TurnEvents::default() };
        turn.record_output("a", "abc");
        turn.record_output("b", "xyz");
        assert_eq!(turn.kept(), 4);
        for (id, output) in [("a", "abc"), ("b", "x")] {
            let data = turn.command(id, "completed", &Value::Null, true);
            assert_eq!(data["output"], output);
            assert_eq!(data.get("truncated").is_some(), id == "b");
        }
    }

    #[test]
    fn output_history_allows_fresh_commands_and_keeps_completed_ids_retired() {
        let mut turn = TurnEvents::default();
        for id in 0..=OUTPUT_SLOTS + EXACT_HISTORY_IDS {
            turn.record_output(&id.to_string(), "prefix");
        }
        turn.command("0", "completed", &Value::Null, true);
        assert!(matches!(turn.output_history, IdHistory::Filtered(_)));

        // A genuine new ID can collide with the filter. Select one proven absent.
        let fresh = (0..EXACT_HISTORY_IDS)
            .map(|index| format!("fresh-{index}"))
            .find(|id| !turn.output_history.may_contain(id))
            .expect("fresh ID outside the loss history");
        turn.command(&fresh, "started", &Value::Null, false);
        turn.record_output(&fresh, "fresh ");
        turn.record_output(&fresh, "output");
        let data = turn.command(&fresh, "completed", &Value::Null, true);
        assert_eq!(data["output"], "fresh output");
        assert!(data.get("truncated").is_none());

        turn.command(&fresh, "started", &Value::Null, false);
        turn.record_output(&fresh, "late suffix");
        let replay = turn.command(&fresh, "completed", &Value::Null, true);
        assert_eq!(replay["truncated"], true);
        assert!(replay.get("output").is_none());

        let authoritative = turn.command(
            &fresh,
            "completed",
            &json!({"aggregatedOutput":"provider snapshot"}),
            true,
        );
        assert_eq!(authoritative["output"], "provider snapshot");
        assert!(authoritative.get("truncated").is_none());
    }

    #[test]
    fn fresh_start_keeps_its_output_slot_after_a_history_collision() {
        let mut turn = TurnEvents {
            output_history: IdHistory::Filtered(IdFilter::new()),
            ..TurnEvents::default()
        };
        assert!(!turn.output_history.may_contain("fresh"));
        turn.command("fresh", "started", &Value::Null, false);

        // Set the bits unrelated IDs could set before the command's first delta.
        let IdHistory::Filtered(filter) = &mut turn.output_history else {
            panic!("expected a history filter");
        };
        for (word, mask) in filter.locations("fresh") {
            filter.words[word] |= mask;
        }
        assert!(turn.output_history.may_contain("fresh"));
        turn.record_output("fresh", "fresh ");
        turn.record_output("fresh", "output");
        let data = turn.command("fresh", "completed", &Value::Null, true);
        assert_eq!(data["output"], "fresh output");
        assert!(data.get("truncated").is_none());
    }

    #[test]
    fn saturated_output_history_marks_uncertain_fallback_as_truncated() {
        let mut turn = TurnEvents::default();
        turn.record_output("cached", "known output");
        turn.command("silent", "started", &Value::Null, false);
        let mut filter = IdFilter::new();
        filter.words.fill(u64::MAX);
        turn.output_history = IdHistory::Filtered(filter);
        turn.command("uncertain", "started", &Value::Null, false);
        turn.record_output("uncertain", "unverified");
        let data = turn.command("uncertain", "completed", &Value::Null, true);
        assert_eq!(data["truncated"], true);
        assert!(data.get("output").is_none());
        let cached = turn.command("cached", "completed", &Value::Null, true);
        assert_eq!(cached["output"], "known output");
        assert!(cached.get("truncated").is_none());
        let silent = turn.command("silent", "completed", &Value::Null, true);
        assert!(silent.get("output").is_none());
        assert!(silent.get("truncated").is_none());
    }

    #[test]
    fn malformed_output_delta_stops_the_prefix_even_when_later_deltas_are_valid() {
        let mut turn = TurnEvents::default();
        turn.record_output("cached", "prefix");
        turn.command("reserved", "started", &Value::Null, false);
        for id in ["cached", "reserved", "uncached"] {
            assert!(turn.output(&json!({"itemId":id,"delta":17})).is_none());
            turn.record_output(id, "suffix");
        }
        let cached = turn.command("cached", "completed", &Value::Null, true);
        assert_eq!(cached["output"], "prefix");
        assert_eq!(cached["truncated"], true);
        for id in ["reserved", "uncached"] {
            let data = turn.command(id, "completed", &Value::Null, true);
            assert!(data.get("output").is_none());
            assert_eq!(data["truncated"], true);
        }
    }

    #[test]
    fn json_prefix_counts_the_same_escapes_as_the_wire_serializer() {
        let text = (0..=127).map(char::from).collect::<String>() + "é🦀";
        for (index, ch) in text.char_indices() {
            let bytes = json!(&text[..index]).to_string().len() - 2;
            let next_bytes = json!(&text[..index + ch.len_utf8()]).to_string().len() - 2;
            assert_eq!(json_prefix(&text, next_bytes - 1), (&text[..index], bytes));
        }
    }
}
