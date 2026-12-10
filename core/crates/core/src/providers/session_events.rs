//! Bounded wire fields shared by the interactive provider adapters.

use crate::failure::Result;
use crate::session::{ProviderEvent, ProviderEvents};
use serde_json::{Value, json};

pub(super) const TEXT: usize = 256 * 1024;
pub(super) const DATA: usize = 1024 * 1024;
#[derive(Default)]
pub(super) struct TextPrefix {
    pub(super) text: String,
    pub(super) truncated: bool,
}

impl TextPrefix {
    pub(super) fn append(&mut self, text: &str) {
        if !self.truncated {
            let chunk = prefix(text, TEXT - self.text.len());
            self.text.push_str(chunk);
            self.truncated = chunk.len() < text.len();
        }
    }
}

pub(super) fn tool(id: &str, tool: &str, category: &str, status: &str) -> Value {
    json!({"call_id":id,"tool":tool,"category":category,"status":status})
}

pub(super) fn prefix(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(super) fn text_field(data: &mut Value, field: &str, text: &Value) {
    if let Some(text) = text.as_str() {
        let chunk = prefix(text, TEXT);
        data[field] = json!(chunk);
        if chunk.len() < text.len() {
            data["truncated"] = json!(true);
        }
    }
}

// Count the JSON string contents. The caller budgets its quotes separately.
pub(super) fn json_prefix(text: &str, budget: usize) -> (&str, usize) {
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

pub(super) fn tool_text(data: &mut Value, field: &str, text: &str, budget: &mut usize) {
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

pub(super) async fn emit(
    events: &ProviderEvents,
    turn: u64,
    kind: &str,
    data: Value,
) -> Result<()> {
    events
        .send(ProviderEvent::Event(turn, kind.to_owned(), data))
        .await?;
    Ok(())
}

pub(super) async fn deltas(events: &ProviderEvents, turn: u64, mut text: &str) -> Result<()> {
    while !text.is_empty() {
        let chunk = prefix(text, TEXT);
        emit(events, turn, "answer_delta", json!({"text":chunk})).await?;
        text = &text[chunk.len()..];
    }
    Ok(())
}

pub(super) fn file_changes(data: &mut Value, changes: Vec<Value>, remaining: &mut usize) {
    *remaining = remaining.saturating_sub(r#"{"changes":[]}"#.len());
    let mut retained = Vec::new();
    let mut paths = Vec::new();
    let mut combined = TextPrefix::default();
    for mut change in changes {
        let Value::String(diff) = std::mem::replace(&mut change["diff"], json!("")) else {
            return;
        };
        let bytes = change.to_string().len() + usize::from(!retained.is_empty());
        if bytes > *remaining {
            data["truncated"] = json!(true);
            continue;
        }
        *remaining -= bytes;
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
    let typed = allocate_patch_diffs(retained, remaining, data);
    data["input"] = json!({"changes":typed});
    data["paths"] = json!(paths);
    tool_text(data, "diff", &combined.text, remaining);
    if combined.truncated {
        data["truncated"] = json!(true);
    }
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

pub(super) fn plan<'a>(items: impl IntoIterator<Item = (&'a str, &'a str)>) -> Value {
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut bytes = 0;
    for (text, status) in items {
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
    json!({"entries":entries,"truncated":truncated})
}
