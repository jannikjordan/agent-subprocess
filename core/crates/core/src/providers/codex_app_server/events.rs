use super::approvals;
use crate::failure::Result;
use crate::protocol::is_wire_id;
use crate::session::{ProviderEvent, ProviderEvents};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};

const TEXT: usize = 256 * 1024;
const DATA: usize = 1024 * 1024;
const OUTPUT_SLOTS: usize = 16;
const EXACT_OUTPUT_HISTORY_IDS: usize = 256;
const OUTPUT_HISTORY_WORDS: usize = 512;

#[derive(Default)]
struct TextPrefix {
    text: String,
    truncated: bool,
}

impl TextPrefix {
    fn append(&mut self, text: &str) {
        if !self.truncated {
            let chunk = prefix(text, TEXT - self.text.len());
            self.text.push_str(chunk);
            self.truncated = chunk.len() < text.len();
        }
    }
}

#[derive(Default)]
pub(super) struct TurnEvents {
    // A reserved command has no prefix until its first delta arrives.
    output: HashMap<String, Option<TextPrefix>>,
    output_history: OutputHistory,
}

// Keep evidence for the entire turn, including completed IDs whose cache was freed.
enum OutputHistory {
    Exact(HashSet<String>),
    Filtered(OutputFilter),
}

impl Default for OutputHistory {
    fn default() -> Self {
        Self::Exact(HashSet::new())
    }
}

impl OutputHistory {
    fn may_contain(&self, id: &str) -> bool {
        match self {
            Self::Exact(ids) => ids.contains(id),
            Self::Filtered(filter) => filter.may_contain(id),
        }
    }

    fn remember(&mut self, id: &str) {
        match self {
            Self::Exact(ids) if ids.contains(id) => {}
            Self::Exact(ids) if ids.len() < EXACT_OUTPUT_HISTORY_IDS => {
                ids.insert(id.to_owned());
            }
            Self::Exact(ids) => {
                let mut filter = OutputFilter::new();
                for previous in ids.drain() {
                    filter.insert(&previous);
                }
                filter.insert(id);
                *self = Self::Filtered(filter);
            }
            Self::Filtered(filter) => filter.insert(id),
        }
    }
}

// The Bloom filter never forgets an ID. Collisions can suppress a valid fallback,
// but cannot allow an incomplete stream to be reported as complete.
struct OutputFilter {
    words: Box<[u64; OUTPUT_HISTORY_WORDS]>,
    hash: RandomState,
}

impl OutputFilter {
    fn new() -> Self {
        Self {
            words: Box::new([0; OUTPUT_HISTORY_WORDS]),
            hash: RandomState::new(),
        }
    }

    fn locations(&self, id: &str) -> [(usize, u64); 3] {
        let hash = self.hash.hash_one(id);
        [0, 16, 32].map(|shift| {
            let bit = ((hash >> shift) as usize) % (OUTPUT_HISTORY_WORDS * 64);
            (bit / 64, 1 << (bit % 64))
        })
    }

    fn may_contain(&self, id: &str) -> bool {
        self.locations(id)
            .into_iter()
            .all(|(word, mask)| self.words[word] & mask != 0)
    }

    fn insert(&mut self, id: &str) {
        for (word, mask) in self.locations(id) {
            self.words[word] |= mask;
        }
    }
}

impl TurnEvents {
    pub async fn notification(
        &mut self,
        turn: u64,
        method: &str,
        params: &Value,
        events: &ProviderEvents,
    ) -> Result<()> {
        if method == "item/agentMessage/delta" {
            if let Some(mut text) = params["delta"].as_str() {
                while !text.is_empty() {
                    let chunk = prefix(text, TEXT);
                    emit(events, turn, "answer_delta", json!({"text":chunk})).await?;
                    text = &text[chunk.len()..];
                }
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
            emit(events, turn, kind, data).await?;
        }
        Ok(())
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
        if let Some(saved) = self.output.get_mut(id) {
            saved.get_or_insert_with(TextPrefix::default).append(delta);
            return;
        }
        if self.output_history.may_contain(id) {
            return;
        }
        if self.output.len() < OUTPUT_SLOTS {
            let mut saved = TextPrefix::default();
            saved.append(delta);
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
    let mut remaining = DATA - r#"{"changes":[]}"#.len();
    let mut retained = Vec::new();
    let mut paths = Vec::new();
    let mut combined = TextPrefix::default();
    for mut change in changes {
        let Value::String(diff) = std::mem::replace(&mut change["diff"], json!("")) else {
            return None;
        };
        let bytes = change.to_string().len() + usize::from(!retained.is_empty());
        if bytes > remaining {
            data["truncated"] = json!(true);
            continue;
        }
        remaining -= bytes;
        paths.push(change["path"].clone());
        if let Some(destination) = change.get("move_path") {
            paths.push(destination.clone());
        }
        if !combined.text.is_empty() && !combined.text.ends_with('\n') {
            combined.append("\n");
        }
        combined.append(&diff);
        retained.push((change, diff));
    }
    let typed = allocate_patch_diffs(retained, &mut remaining, &mut data);
    data["input"] = json!({"changes":typed});
    data["paths"] = json!(paths);
    tool_text(&mut data, "diff", &combined.text, &mut remaining);
    if combined.truncated {
        data["truncated"] = json!(true);
    }
    Some(("tool_call", data))
}

fn allocate_patch_diffs(
    mut changes: Vec<(Value, String)>,
    remaining: &mut usize,
    data: &mut Value,
) -> Vec<Value> {
    // Budget all identities first, then fit complete diffs from smallest to largest.
    // The remaining bytes go to prefixes in provider order, which the wire preserves.
    let mut complete = changes
        .iter()
        .enumerate()
        .filter(|(_, (_, diff))| diff.len() <= TEXT)
        .map(|(index, (_, diff))| (json_prefix(diff, usize::MAX).1, index))
        .collect::<Vec<_>>();
    complete.sort_unstable();
    for (bytes, index) in complete {
        if bytes > *remaining {
            break;
        }
        *remaining -= bytes;
        let (change, diff) = &mut changes[index];
        change["diff"] = Value::String(std::mem::take(diff));
    }

    changes
        .into_iter()
        .map(|(mut change, diff)| {
            if !diff.is_empty() {
                let (chunk, bytes) = json_prefix(&diff, *remaining);
                *remaining -= bytes;
                change["diff"] = json!(chunk);
                data["truncated"] = json!(true);
            }
            change
        })
        .collect()
}

fn plan(plan: &Value) -> Option<Value> {
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut bytes = 0;
    for entry in plan.as_array()? {
        let Some(text) = entry["step"].as_str() else {
            continue;
        };
        let status = match entry["status"].as_str() {
            Some("inProgress") => "in_progress",
            Some(status @ ("pending" | "completed")) => status,
            _ => continue,
        };
        let chunk = prefix(text, TEXT);
        let entry = json!({"text":chunk,"status":status});
        bytes += entry.to_string().len() + 1;
        if bytes > DATA {
            truncated = true;
            break;
        }
        truncated |= chunk.len() < text.len();
        entries.push(entry);
    }
    Some(json!({"entries":entries,"truncated":truncated}))
}

fn usage(total: &Value) -> Value {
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

fn tool(id: &str, tool: &str, category: &str, status: &str) -> Value {
    json!({"call_id":id,"tool":tool,"category":category,"status":status})
}

fn prefix(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn text_field(data: &mut Value, field: &str, text: &Value) {
    if let Some(text) = text.as_str() {
        let chunk = prefix(text, TEXT);
        data[field] = json!(chunk);
        if chunk.len() < text.len() {
            data["truncated"] = json!(true);
        }
    }
}

// Count the JSON string contents. The caller budgets its quotes separately.
fn json_prefix(text: &str, budget: usize) -> (&str, usize) {
    let text = prefix(text, TEXT);
    let mut bytes = 0;
    for (index, ch) in text.char_indices() {
        let cost = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if bytes + cost > budget {
            return (&text[..index], bytes);
        }
        bytes += cost;
    }
    (text, bytes)
}

fn tool_text(data: &mut Value, field: &str, text: &str, budget: &mut usize) {
    if let Some(available) = budget.checked_sub(2) {
        let (chunk, bytes) = json_prefix(text, available);
        *budget -= bytes + 2;
        data[field] = json!(chunk);
        if chunk.len() == text.len() {
            return;
        }
    }
    data["truncated"] = json!(true);
}

async fn emit(events: &ProviderEvents, turn: u64, kind: &str, data: Value) -> Result<()> {
    events
        .send(ProviderEvent::Event(turn, kind.to_owned(), data))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replayed_starts_keep_lost_output_incomplete_after_history_overflow() {
        let mut turn = TurnEvents::default();
        let overflow_id = OUTPUT_SLOTS + EXACT_OUTPUT_HISTORY_IDS;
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
    fn output_history_allows_fresh_commands_and_keeps_completed_ids_retired() {
        let mut turn = TurnEvents::default();
        for id in 0..=OUTPUT_SLOTS + EXACT_OUTPUT_HISTORY_IDS {
            turn.record_output(&id.to_string(), "prefix");
        }
        turn.command("0", "completed", &Value::Null, true);
        assert!(matches!(turn.output_history, OutputHistory::Filtered(_)));

        // A genuine new ID can collide with the filter. Select one proven absent.
        let fresh = (0..EXACT_OUTPUT_HISTORY_IDS)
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
            output_history: OutputHistory::Filtered(OutputFilter::new()),
            ..TurnEvents::default()
        };
        assert!(!turn.output_history.may_contain("fresh"));
        turn.command("fresh", "started", &Value::Null, false);

        // Set the bits unrelated IDs could set before the command's first delta.
        let OutputHistory::Filtered(filter) = &mut turn.output_history else {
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
        let mut filter = OutputFilter::new();
        filter.words.fill(u64::MAX);
        turn.output_history = OutputHistory::Filtered(filter);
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
