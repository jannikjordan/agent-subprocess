use super::codec;
use crate::failure::Result;
use crate::providers::session_events::{
    DATA, TEXT, TextPrefix, deltas, emit, file_changes, plan, prefix, tool, tool_text,
};
use crate::session::{ProviderEvents, approval::over_preview_cap};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

const CALLS: usize = 128;
const TASKS: usize = 128;

#[derive(Default)]
pub(super) struct Events {
    calls: HashMap<String, Option<Call>>,
    tasks: BTreeMap<String, (String, &'static str)>,
    tasks_incomplete: bool,
}

struct Call {
    name: String,
    parent: Option<String>,
}

impl Call {
    fn event(&self, id: &str, status: &str) -> Value {
        let category = match self.name.as_str() {
            "Read" => "read",
            "Edit" | "NotebookEdit" => "edit",
            "Write" => "write",
            "Bash" => "command",
            "Glob" | "Grep" => "search",
            "WebFetch" | "WebSearch" => "web",
            "EnterPlanMode" | "ExitPlanMode" => "switch_mode",
            "Agent" | "TodoWrite" => "task",
            name if name.starts_with("Task") => "task",
            name if name.starts_with("mcp__") => "mcp",
            _ => "other",
        };
        let mut data = tool(id, &self.name, category, status);
        if let Some(parent) = &self.parent {
            data["parent_call_id"] = json!(parent);
        }
        data
    }
}

impl Events {
    pub(super) fn start_turn(&mut self) {
        self.calls.clear();
    }

    pub(super) async fn receive(
        &mut self,
        events: &ProviderEvents,
        turn: u64,
        frame: &Value,
    ) -> Result<()> {
        let parent = &frame["parent_tool_use_id"];
        let parent = if parent.is_null() {
            None
        } else if let Ok(id) = codec::id(parent) {
            Some(id)
        } else {
            return Ok(());
        };
        let content = frame["message"]["content"].as_array();
        match (frame["type"].as_str(), content) {
            (Some("stream_event"), _) if parent.is_none() => {
                let event = &frame["event"];
                if event["type"] == "content_block_delta"
                    && event["delta"]["type"] == "text_delta"
                    && let Some(text) = event["delta"]["text"].as_str()
                {
                    deltas(events, turn, text).await?;
                }
            }
            (Some("assistant"), Some(blocks)) => {
                if parent.is_none()
                    && frame["message"]["model"] != "<synthetic>"
                    && let Some(text) = output_text(&frame["message"]["content"])
                {
                    emit(
                        events,
                        turn,
                        "answer_snapshot",
                        json!({
                            "text":text.text, "truncated":text.truncated,
                        }),
                    )
                    .await?;
                }
                for block in blocks.iter().filter(|block| block["type"] == "tool_use") {
                    self.start_call(events, turn, parent, block).await?;
                }
            }
            (Some("user"), Some(blocks)) => {
                // Claude's structured result belongs to a message, so only a single
                // result block makes it authoritative for a particular call.
                let results = blocks.iter().filter(|block| block["type"] == "tool_result");
                let structured = if results.clone().take(2).count() == 1 {
                    &frame["tool_use_result"]
                } else {
                    &Value::Null
                };
                for block in results {
                    self.complete_call(events, turn, parent, block, structured)
                        .await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn start_call(
        &mut self,
        events: &ProviderEvents,
        turn: u64,
        parent: Option<&str>,
        block: &Value,
    ) -> Result<()> {
        let (Ok(id), Ok(name)) = (codec::id(&block["id"]), codec::id(&block["name"])) else {
            return Ok(());
        };
        if let Some(previous) = self.calls.get_mut(id) {
            // Different calls with the same ID cannot safely share one result.
            *previous = None;
            return Ok(());
        }
        let call = Call {
            name: name.to_owned(),
            parent: parent.map(str::to_owned),
        };
        let mut data = call.event(id, "started");
        if self.calls.len() < CALLS {
            self.calls.insert(id.to_owned(), Some(call));
        } else {
            data["truncated"] = json!(true);
        }
        let input = &block["input"];
        let mut budget = DATA;
        if name == "Bash"
            && let Some(command) = input["command"].as_str()
        {
            tool_text(&mut data, "command", command, &mut budget);
        }
        let paths = json!(
            codec::paths(input)
                .filter(|path| path.len() <= TEXT)
                .collect::<Vec<_>>()
        );
        let bytes = paths.to_string().len();
        if bytes <= budget && !paths.as_array().unwrap().is_empty() {
            budget -= bytes;
            data["paths"] = paths;
        }
        if !over_preview_cap(input) && input.to_string().len() <= budget {
            data["input"] = input.clone();
        } else {
            data["truncated"] = json!(true);
        }
        emit(events, turn, "tool_call", data).await
    }

    async fn complete_call(
        &mut self,
        events: &ProviderEvents,
        turn: u64,
        parent: Option<&str>,
        block: &Value,
        structured: &Value,
    ) -> Result<()> {
        let Ok(id) = codec::id(&block["tool_use_id"]) else {
            return Ok(());
        };
        let call = self.calls.get_mut(id).filter(|call| {
            call.as_ref()
                .is_some_and(|call| call.parent.as_deref() == parent)
        });
        let Some(call) = call.and_then(Option::take) else {
            return Ok(());
        };
        let failed =
            block["is_error"] == true || (call.name == "Bash" && structured["interrupted"] == true);
        let mut data = call.event(id, if failed { "failed" } else { "completed" });
        let mut budget = DATA;
        if !failed && matches!(call.name.as_str(), "Edit" | "Write") {
            file_result(&mut data, &mut budget, structured, &call.name);
        }
        let bash = call.name == "Bash";
        let output = if bash && structured["stdout"].is_string() && structured["isImage"] != true {
            &structured["stdout"]
        } else {
            &block["content"]
        };
        if let Some(text) = output_text(output) {
            tool_text(&mut data, "output", &text.text, &mut budget);
            if text.truncated
                || structured["file"]["truncatedByTokenCap"] == true
                || (bash && structured["persistedOutputPath"].is_string())
            {
                data["truncated"] = json!(true);
            }
        }
        emit(events, turn, "tool_call", data).await?;
        if !failed && parent.is_none() {
            if call.name == "TodoWrite"
                && let Some(todos) = structured["newTodos"].as_array()
            {
                emit(
                    events,
                    turn,
                    "plan",
                    plan(todos.iter().filter_map(|todo| {
                        Some((todo["content"].as_str()?, task_status(&todo["status"])?))
                    })),
                )
                .await?;
            } else if self.task_result(&call.name, structured) {
                let mut data = plan(
                    self.tasks
                        .values()
                        .map(|(text, status)| (text.as_str(), *status)),
                );
                if self.tasks_incomplete {
                    data["truncated"] = json!(true);
                }
                emit(events, turn, "plan", data).await?;
            }
        }
        Ok(())
    }

    fn task_result(&mut self, name: &str, result: &Value) -> bool {
        match name {
            "TaskCreate" => self.save_task(&result["task"], Some("pending")),
            "TaskGet" => self.save_task(&result["task"], None),
            "TaskList" => {
                let Some(tasks) = result["tasks"].as_array() else {
                    return false;
                };
                self.tasks.clear();
                self.tasks_incomplete = false;
                for task in tasks {
                    self.save_task(task, None);
                }
            }
            "TaskUpdate" if result["success"] == true => {
                let Ok(id) = codec::id(&result["taskId"]) else {
                    return false;
                };
                let status = &result["statusChange"]["to"];
                if status == "deleted" {
                    self.tasks.remove(id);
                } else if let Some(status) = task_status(status)
                    && let Some(task) = self.tasks.get_mut(id)
                {
                    task.1 = status;
                } else {
                    // A status update alone cannot identify an unseen task's text.
                    self.tasks_incomplete = true;
                }
            }
            _ => return false,
        }
        true
    }

    fn save_task(&mut self, task: &Value, default: Option<&'static str>) {
        let entry = codec::id(&task["id"])
            .ok()
            .zip(task["subject"].as_str())
            .zip(task_status(&task["status"]).or(default));
        if let Some(((id, text), status)) = entry {
            let existing = self.tasks.get(id).map_or(0, |(text, _)| text.len());
            let retained = self
                .tasks
                .values()
                .map(|(text, _)| text.len())
                .sum::<usize>()
                - existing;
            if self.tasks.len() < TASKS || self.tasks.contains_key(id) {
                let chunk = prefix(text, TEXT.min(DATA - retained));
                self.tasks_incomplete |= chunk.len() < text.len();
                self.tasks.insert(id.to_owned(), (chunk.to_owned(), status));
                return;
            }
        }
        self.tasks_incomplete = true;
    }
}

fn task_status(value: &Value) -> Option<&'static str> {
    match value.as_str()? {
        "pending" => Some("pending"),
        "in_progress" => Some("in_progress"),
        "completed" => Some("completed"),
        _ => None,
    }
}

fn output_text(value: &Value) -> Option<TextPrefix> {
    let mut output = TextPrefix::default();
    if let Some(text) = value.as_str() {
        output.append(text);
        return Some(output);
    }
    let mut texts = value
        .as_array()?
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .peekable();
    texts.peek()?;
    for text in texts {
        output.append(text);
    }
    Some(output)
}

fn file_result(data: &mut Value, budget: &mut usize, result: &Value, name: &str) {
    let Some(path) = result["filePath"]
        .as_str()
        .filter(|path| !path.is_empty() && path.len() <= TEXT)
    else {
        data["truncated"] = json!(true);
        return;
    };
    let kind = match (name, result["type"].as_str()) {
        ("Edit", _) | ("Write", Some("update")) => "update",
        ("Write", Some("create")) => "add",
        _ => {
            data["truncated"] = json!(true);
            return;
        }
    };
    let patch = structured_patch(&result["structuredPatch"]);
    // A real create can have an empty structuredPatch. Preserve the typed add,
    // but do not synthesize a complete diff from the proposed contents.
    let omitted = patch.as_ref().is_none_or(|patch| {
        patch.text.is_empty() && (kind == "update" || result["content"].as_str() != Some(""))
    });
    let patch = patch.unwrap_or_default();
    *budget = budget.saturating_sub(json!([path]).to_string().len());
    file_changes(
        data,
        vec![json!({"path":path,"kind":kind,"diff":patch.text})],
        budget,
    );
    if omitted || patch.truncated {
        data["truncated"] = json!(true);
    }
}

fn structured_patch(value: &Value) -> Option<TextPrefix> {
    let mut output = TextPrefix::default();
    for hunk in value.as_array()? {
        let (old_start, old_lines) = (hunk["oldStart"].as_u64()?, hunk["oldLines"].as_u64()?);
        let (new_start, new_lines) = (hunk["newStart"].as_u64()?, hunk["newLines"].as_u64()?);
        output.append(&format!(
            "@@ -{old_start},{old_lines} +{new_start},{new_lines} @@\n"
        ));
        let (mut old, mut new) = (0, 0);
        for line in hunk["lines"].as_array()? {
            let line = line.as_str()?;
            match line.as_bytes().first()? {
                b' ' => {
                    old += 1;
                    new += 1;
                }
                b'-' => old += 1,
                b'+' => new += 1,
                b'\\' => {}
                _ => return None,
            }
            output.append(line);
            output.append("\n");
        }
        if (old, new) != (old_lines, new_lines) {
            return None;
        }
    }
    Some(output)
}
