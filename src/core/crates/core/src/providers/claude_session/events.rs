use super::checked::Checked;
use super::codec;
use super::replay::ReplayWindow;
use crate::base::failure::Result;
use crate::providers::session_events::{
    DATA, TEXT, TextPrefix, Voice, deltas, emit, file_changes, plan, prefix, tool, tool_text, tool_value,
};
use crate::session::authority::reports::Speaker;
use crate::session::{ProviderEvent, ProviderEvents};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

const CALLS: usize = 128;
const TURN_CALL_IDS: usize = 4096;
const TOOL_FRAME_IDS: usize = 16_384;
const TASKS: usize = 128;

#[derive(Default)]
pub(super) struct Events {
    calls: HashMap<String, Call>,
    /// Calls of earlier turns that never got an end.
    earlier: HashMap<String, Call>,
    seen_calls: ReplayWindow<String, TURN_CALL_IDS>,
    tool_frames: ReplayWindow<(String, String), TOOL_FRAME_IDS>,
    tasks: BTreeMap<String, (String, &'static str)>,
    /// A call is open that nothing tracks, so its end is never reported.
    cut: bool,
    task_snapshot_complete: bool,
    /// The relay of an app-only session reports calls itself.
    tool_calls_omitted: bool,
}

struct Call {
    /// The turn that published the start, and the sub-agent that made it.
    turn: u64,
    agent: Option<Speaker>,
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
    pub(super) fn omit_tool_calls(&mut self) {
        self.tool_calls_omitted = true;
    }

    pub(super) fn start_turn(&mut self) {
        let room = CALLS - self.earlier.len();
        self.cut |= self.calls.len() > room;
        self.earlier.extend(self.calls.drain().take(room));
        self.seen_calls.clear();
    }

    /// End every published call that has no end, in its own turn, as an
    /// interrupted call ends. The ends are marked truncated when calls beyond
    /// the tracking limit get none.
    pub(super) async fn end_calls(&mut self, events: &ProviderEvents) -> Result<()> {
        let open = std::mem::take(&mut self.calls).into_iter();
        for (id, call) in open.chain(std::mem::take(&mut self.earlier)) {
            let mut data = call.event(&id, "failed");
            if self.cut {
                data["truncated"] = json!(true);
            }
            if let Some(agent) = &call.agent {
                agent.name(&mut data);
            }
            events.send(ProviderEvent::Late(call.turn, "tool_call", data)).await?;
        }
        Ok(())
    }

    /// Show what a record says. True when text of an answer was among it.
    pub(super) async fn receive(
        &mut self,
        events: &ProviderEvents,
        from: impl Into<Voice<'_>>,
        prompt_id: &str,
        frame: &Checked,
        answers: bool,
    ) -> Result<bool> {
        let from = from.into();
        // A child's text is shown only with its agent's name on it.
        let speaks = answers && (!frame.child() || from.agent.is_some());
        let matches_prompt = codec::prompt_match(frame, prompt_id);
        if matches_prompt == Some(false) {
            return Ok(false);
        }
        let mut answered = false;
        let frame_id = codec::id(&frame["uuid"]).ok();
        let parent = &frame["parent_tool_use_id"];
        let parent = if parent.is_null() {
            None
        } else if let Ok(id) = codec::id(parent) {
            Some(id)
        } else {
            return Ok(false);
        };
        let content = frame["message"]["content"].as_array();
        match (frame["type"].as_str(), content) {
            (Some("stream_event"), _) if speaks => {
                let event = &frame["event"];
                if event["type"] == "content_block_delta"
                    && event["delta"]["type"] == "text_delta"
                    && let Some(text) = event["delta"]["text"].as_str()
                {
                    answered |= !text.is_empty();
                    deltas(events, from, text).await?;
                }
            }
            (Some("assistant"), Some(blocks)) => {
                if speaks
                    && frame["message"]["model"] != "<synthetic>"
                    && let Some(text) = assistant_text(frame)
                {
                    answered = true;
                    emit(
                        events,
                        from,
                        "answer_snapshot",
                        json!({
                            "text":text.text, "truncated":text.truncated,
                        }),
                    )
                    .await?;
                }
                for block in blocks.iter().filter(|block| block["type"] == "tool_use") {
                    if let Ok(id) = codec::id(&block["id"])
                        && self.new_tool_frame(frame_id, id, matches_prompt)
                    {
                        self.start_call(events, from, parent, id, block).await?;
                    }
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
                    if let Ok(id) = codec::id(&block["tool_use_id"])
                        && self.new_tool_frame(frame_id, id, matches_prompt)
                    {
                        self.complete_call(events, from, parent, id, block, structured)
                            .await?;
                    }
                }
            }
            _ => {}
        }
        Ok(answered)
    }

    fn new_tool_frame(
        &mut self,
        frame_id: Option<&str>,
        call_id: &str,
        matches_prompt: Option<bool>,
    ) -> bool {
        if self.tool_calls_omitted {
            return false;
        }
        frame_id.map_or(matches_prompt == Some(true), |id| {
            self.tool_frames.insert((id.to_owned(), call_id.to_owned()))
        })
    }

    async fn start_call(
        &mut self,
        events: &ProviderEvents,
        from: impl Into<Voice<'_>>,
        parent: Option<&str>,
        id: &str,
        block: &Value,
    ) -> Result<()> {
        let from = from.into();
        let Ok(name) = codec::id(&block["name"]) else {
            return Ok(());
        };
        // A conflicting start must invalidate even an active ID aged out of history.
        let was_active = self.calls.remove(id).is_some();
        let fresh = self.seen_calls.insert(id.to_owned());
        if was_active || !fresh {
            return Ok(());
        }
        let call = Call {
            turn: from.turn,
            agent: from.agent.cloned(),
            name: name.to_owned(),
            parent: parent.map(str::to_owned),
        };
        let mut data = call.event(id, "started");
        if self.calls.len() < CALLS {
            self.calls.insert(id.to_owned(), call);
        } else {
            self.cut = true;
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
        if paths.as_array().is_some_and(|paths| !paths.is_empty()) {
            data["paths"] = paths;
        }
        tool_value(&mut data, "input", input, &mut budget);
        Ok(emit(events, from, "tool_call", data).await?)
    }

    async fn complete_call(
        &mut self,
        events: &ProviderEvents,
        from: Voice<'_>,
        parent: Option<&str>,
        id: &str,
        block: &Value,
        structured: &Value,
    ) -> Result<()> {
        let calls = if self.calls.contains_key(id) { &mut self.calls } else { &mut self.earlier };
        if !calls.get(id).is_some_and(|call| call.parent.as_deref() == parent) {
            return Ok(());
        }
        let call = calls.remove(id).expect("matched call");
        let failed =
            block["is_error"] == true || (call.name == "Bash" && structured["interrupted"] == true);
        let mut data = call.event(id, if failed { "failed" } else { "completed" });
        let mut budget = DATA;
        if !failed && matches!(call.name.as_str(), "Edit" | "Write") {
            file_result(&mut data, &mut budget, structured, &call.name);
        }
        let bash = call.name == "Bash";
        let image = structured["type"] == "image" || (bash && structured["isImage"] == true);
        let output = if bash
            && !image
            && let Some(stdout) = structured["stdout"].as_str()
        {
            let mut output = TextPrefix::default();
            output.append(stdout);
            if let Some(stderr) = structured["stderr"]
                .as_str()
                .filter(|text| !text.is_empty())
            {
                if !stdout.is_empty() && !stdout.ends_with('\n') {
                    output.append("\n");
                }
                output.append(stderr);
            }
            Some(output)
        } else {
            output_text(&block["content"], true)
        };
        if let Some(text) = output {
            if !text.text.is_empty() || !text.truncated {
                tool_text(&mut data, "output", &text.text, &mut budget);
            }
            if text.truncated {
                data["truncated"] = json!(true);
            }
        }
        if image
            || structured["file"]["truncatedByTokenCap"] == true
            || (bash && structured["persistedOutputPath"].is_string())
        {
            data["truncated"] = json!(true);
        }
        // A child's voice already names its own turn.
        if from.agent.is_some() || call.turn == from.turn {
            emit(events, from, "tool_call", data).await?;
        } else {
            events.send(ProviderEvent::Late(call.turn, "tool_call", data)).await?;
        }
        if !failed && parent.is_none() {
            if from.agent.is_some() {
                // The plan is the main agent's.
            } else if call.name == "TodoWrite"
                && let Some(todos) = structured["newTodos"].as_array()
            {
                let mut data = plan(todos.iter().filter_map(|todo| {
                    Some((todo["content"].as_str()?, task_status(&todo["status"])?))
                }));
                if data["entries"]
                    .as_array()
                    .is_some_and(|entries| entries.len() < todos.len())
                {
                    data["truncated"] = json!(true);
                }
                emit(events, from, "plan", data).await?;
            } else if self.task_result(&call.name, structured) {
                let mut data = plan(
                    self.tasks
                        .values()
                        .map(|(text, status)| (text.as_str(), *status)),
                );
                if !self.task_snapshot_complete {
                    data["truncated"] = json!(true);
                }
                emit(events, from, "plan", data).await?;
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
                self.task_snapshot_complete = true;
                for task in tasks {
                    self.save_task(task, None);
                }
            }
            "TaskUpdate" if result["success"] == true => {
                let Ok(id) = codec::id(&result["taskId"]) else {
                    return false;
                };
                let status = &result["statusChange"]["to"];
                let updated_fields = result["updatedFields"].as_array();
                self.task_snapshot_complete &= updated_fields.is_some();
                if status == "deleted" {
                    self.tasks.remove(id);
                } else if updated_fields
                    .is_some_and(|fields| fields.iter().any(|field| field == "subject"))
                {
                    // The receipt confirms a rename without returning the new subject.
                    self.tasks.remove(id);
                    self.task_snapshot_complete = false;
                } else if let Some(status) = task_status(status)
                    && let Some(task) = self.tasks.get_mut(id)
                {
                    task.1 = status;
                } else {
                    // A status update alone cannot identify an unseen task's text.
                    self.task_snapshot_complete = false;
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
                self.task_snapshot_complete &= chunk.len() == text.len();
                self.tasks.insert(id.to_owned(), (chunk.to_owned(), status));
                return;
            }
        }
        self.task_snapshot_complete = false;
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

pub(super) fn provider_truncated(frame: &Value) -> bool {
    frame["aborted"] == true
        || frame["truncated"] == true
        || frame["message"]["truncated"] == true
        || frame["error"] == "max_output_tokens"
        || matches!(
            frame["message"]["stop_reason"].as_str(),
            Some("max_tokens" | "model_context_window_exceeded")
        )
}

pub(super) fn assistant_text(frame: &Value) -> Option<TextPrefix> {
    let mut text = output_text(&frame["message"]["content"], false)?;
    text.truncated |= provider_truncated(frame);
    Some(text)
}

fn output_text(value: &Value, mark_omitted: bool) -> Option<TextPrefix> {
    let mut output = TextPrefix::default();
    if let Some(text) = value.as_str() {
        output.append(text);
        return Some(output);
    }
    let mut seen = false;
    let mut omitted = false;
    for block in value.as_array()? {
        if block["type"] == "text"
            && let Some(text) = block["text"].as_str()
        {
            output.append(text);
            seen = true;
        } else {
            omitted = true;
        }
    }
    output.truncated |= mark_omitted && omitted;
    (seen || output.truncated).then_some(output)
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
    let (mut old_ended, mut new_ended) = (false, false);
    for hunk in value.as_array()? {
        let (old_start, old_lines) = (hunk["oldStart"].as_u64()?, hunk["oldLines"].as_u64()?);
        let (new_start, new_lines) = (hunk["newStart"].as_u64()?, hunk["newLines"].as_u64()?);
        output.append(&format!(
            "@@ -{old_start},{old_lines} +{new_start},{new_lines} @@\n"
        ));
        let (mut old, mut new) = (0, 0);
        let mut previous = None;
        for line in hunk["lines"].as_array()? {
            let line = line.as_str()?;
            if line
                .strip_suffix('\r')
                .unwrap_or(line)
                .contains(['\r', '\n'])
            {
                return None;
            }
            if line == r"\ No newline at end of file" {
                let (old_side, new_side) = previous.take()?;
                old_ended |= old_side;
                new_ended |= new_side;
            } else {
                let (old_side, new_side) = match line.as_bytes().first()? {
                    b' ' => (true, true),
                    b'-' => (true, false),
                    b'+' => (false, true),
                    _ => return None,
                };
                if (old_side && old_ended) || (new_side && new_ended) {
                    return None;
                }
                old += u64::from(old_side);
                new += u64::from(new_side);
                previous = Some((old_side, new_side));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ends_of_a_reset_say_when_calls_went_untracked() {
        let (events, mut received) = ProviderEvents::for_test();
        let mut output = Events::default();
        for number in 0..=CALLS {
            let block = json!({"id":format!("c{number}"), "name":"Read"});
            let id = format!("c{number}");
            output.start_call(&events, 1, None, &id, &block).await.unwrap();
            received.try_recv().unwrap();
        }
        output.end_calls(&events).await.unwrap();
        let Ok(ProviderEvent::Late(1, "tool_call", data)) = received.try_recv() else {
            panic!("an end of the first turn")
        };
        assert_eq!(data["truncated"], true);
    }

    #[tokio::test]
    async fn a_call_of_an_earlier_turn_ends_in_its_own_turn_and_only_once() {
        let (events, mut received) = ProviderEvents::for_test();
        let mut output = Events::default();
        let block = json!({"id":"old", "name":"Read"});
        output.start_call(&events, 1, None, "old", &block).await.unwrap();
        received.try_recv().unwrap();
        output.start_turn();
        let done = json!({"tool_use_id":"old", "content":"read"});
        output.complete_call(&events, 2.into(), None, "old", &done, &Value::Null).await.unwrap();
        let Ok(ProviderEvent::Late(1, "tool_call", data)) = received.try_recv() else {
            panic!("the end of the first turn's call")
        };
        assert_eq!(data["status"], "completed");
        output.end_calls(&events).await.unwrap();
        assert!(received.try_recv().is_err());
    }

}
