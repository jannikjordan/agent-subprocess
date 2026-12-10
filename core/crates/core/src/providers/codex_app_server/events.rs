use super::approvals;
use crate::failure::Result;
use crate::protocol::is_wire_id;
use crate::session::{ProviderEvent, ProviderEvents};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const TEXT: usize = 256 * 1024;
const DATA: usize = 1024 * 1024;
const OUTPUT_SLOTS: usize = 16;
const LOST_OUTPUT_IDS: usize = 256;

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
    output: HashMap<String, TextPrefix>,
    lost_output: HashSet<String>,
    lost_output_overflow: bool,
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
            let lost = self.lost_output.remove(id) || self.lost_output_overflow;
            if let Some(output) = item["aggregatedOutput"].as_str() {
                tool_text(&mut data, "output", output, &mut remaining);
            } else if let Some(saved) = saved {
                tool_text(&mut data, "output", &saved.text, &mut remaining);
                if saved.truncated {
                    data["truncated"] = json!(true);
                }
            } else if lost {
                data["truncated"] = json!(true);
            }
        } else if self.lost_output_overflow && self.output.len() < OUTPUT_SLOTS {
            // A start identifies a fresh output stream even after loss tracking is exhausted.
            self.output.entry(id.to_owned()).or_default();
        }
        data
    }

    fn output(&mut self, params: &Value) -> Option<(&'static str, Value)> {
        let id = params["itemId"].as_str().filter(|id| is_wire_id(id))?;
        let delta = params["delta"].as_str()?;
        self.record_output(id, delta);
        let mut data = tool(id, "commandExecution", "command", "updated");
        let mut remaining = DATA;
        tool_text(&mut data, "output", delta, &mut remaining);
        Some(("tool_call", data))
    }

    fn record_output(&mut self, id: &str, delta: &str) {
        if let Some(saved) = self.output.get_mut(id) {
            saved.append(delta);
            return;
        }
        if self.lost_output_overflow || self.lost_output.contains(id) {
            return;
        }
        if self.output.len() < OUTPUT_SLOTS {
            self.output.entry(id.to_owned()).or_default().append(delta);
        } else if !delta.is_empty() {
            if self.lost_output.len() < LOST_OUTPUT_IDS {
                self.lost_output.insert(id.to_owned());
            } else {
                // After forgetting IDs, a later delta on any uncached ID could be a suffix.
                self.lost_output.clear();
                self.lost_output_overflow = true;
            }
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
    fn exhausted_loss_tracking_recovers_fresh_started_commands_and_rejects_stale_suffixes() {
        let mut turn = TurnEvents::default();
        for id in 0..OUTPUT_SLOTS + LOST_OUTPUT_IDS + 1 {
            turn.record_output(&id.to_string(), "prefix");
        }
        assert_eq!(turn.output.len(), OUTPUT_SLOTS);
        assert!(turn.lost_output.is_empty());
        assert_eq!(
            turn.command("0", "completed", &Value::Null, true)["output"],
            "prefix"
        );

        let id = OUTPUT_SLOTS.to_string();
        turn.record_output(&id, "suffix");
        let data = turn.command(&id, "completed", &Value::Null, true);
        assert_eq!(data["truncated"], true);
        assert!(data.get("output").is_none());

        turn.command("fresh", "started", &Value::Null, false);
        turn.record_output("fresh", "fresh ");
        turn.record_output("fresh", "output");
        let data = turn.command("fresh", "completed", &Value::Null, true);
        assert_eq!(data["output"], "fresh output");
        assert!(data.get("truncated").is_none());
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
