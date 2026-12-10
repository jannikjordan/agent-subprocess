use super::approvals;
use crate::failure::Result;
use crate::protocol::is_wire_id;
use crate::session::{ProviderEvent, ProviderEvents};
use serde_json::{Value, json};
use std::collections::HashMap;

const TEXT: usize = 256 * 1024;
const DATA: usize = 1024 * 1024;

#[derive(Default)]
pub(super) struct TurnEvents {
    output: HashMap<String, (String, bool)>,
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
                text_field(&mut data, "diff", &params["diff"]);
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
            "commandExecution" => {
                let mut data = tool(id, "commandExecution", "command", status);
                text_field(&mut data, "command", &item["command"]);
                text_field(&mut data, "cwd", &item["cwd"]);
                if let Some(exit) = item["exitCode"].as_i64() {
                    data["exit_code"] = json!(exit);
                }
                if completed {
                    let saved = self.output.remove(id);
                    if item["aggregatedOutput"].is_string() {
                        text_field(&mut data, "output", &item["aggregatedOutput"]);
                    } else if let Some((output, truncated)) = saved {
                        data["output"] = json!(output);
                        if truncated {
                            data["truncated"] = json!(true);
                        }
                    }
                }
                Some(("tool_call", data))
            }
            "fileChange" => patch_event(&item["id"], status, &item["changes"]),
            _ => None,
        }
    }

    fn output(&mut self, params: &Value) -> Option<(&'static str, Value)> {
        let id = params["itemId"].as_str().filter(|id| is_wire_id(id))?;
        let delta = params["delta"].as_str()?;
        if self.output.len() < 16 || self.output.contains_key(id) {
            let (output, truncated) = self.output.entry(id.to_owned()).or_default();
            if !*truncated {
                let chunk = prefix(delta, TEXT - output.len());
                output.push_str(chunk);
                *truncated = chunk.len() < delta.len();
            }
        }
        let mut data = tool(id, "commandExecution", "command", "updated");
        text_field(&mut data, "output", &params["delta"]);
        Some(("tool_call", data))
    }
}

fn patch_event(id: &Value, status: &str, changes: &Value) -> Option<(&'static str, Value)> {
    let changes = approvals::changes(changes)?;
    let id = id.as_str().filter(|id| is_wire_id(id))?;
    let mut data = tool(id, "apply_patch", "edit", status);
    let mut diff = String::new();
    let mut paths = Vec::new();
    let mut bytes = 0;
    for change in changes {
        let path = change["path"].as_str()?;
        let patch = change["diff"].as_str()?;
        let size = change["path"].to_string().len() + 1;
        if bytes + size > DATA / 2 {
            data["truncated"] = json!(true);
            break;
        }
        bytes += size;
        paths.push(json!(path));
        if !diff.is_empty() && !diff.ends_with('\n') && diff.len() < TEXT {
            diff.push('\n');
        }
        let chunk = prefix(patch, TEXT - diff.len());
        diff.push_str(chunk);
        if chunk.len() < patch.len() {
            data["truncated"] = json!(true);
        }
    }
    data["paths"] = json!(paths);
    data["diff"] = json!(diff);
    Some(("tool_call", data))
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

async fn emit(events: &ProviderEvents, turn: u64, kind: &str, mut data: Value) -> Result<()> {
    if kind == "tool_call" {
        for field in ["output", "diff", "paths", "command", "cwd"] {
            if data.to_string().len() <= DATA {
                break;
            }
            if let Some(fields) = data.as_object_mut() {
                fields.remove(field);
            }
            data["truncated"] = json!(true);
        }
    }
    events
        .send(ProviderEvent::Event(turn, kind.to_owned(), data))
        .await?;
    Ok(())
}
