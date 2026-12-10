use crate::failure::{Failure, Result};
use crate::process::ChildOutput;
use crate::protocol::{MAX_SDK_FRAME, is_wire_id};
use crate::session::approval::{Key, Reply, Request};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

pub(super) fn invalid() -> Failure {
    Failure::protocol("Claude returned an invalid session frame.")
}

pub(super) fn id(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|id| is_wire_id(id))
        .ok_or_else(|| invalid().into())
}

pub(super) struct Reader {
    input: BufReader<ChildOutput>,
    partial: Vec<u8>,
}

impl Reader {
    pub(super) fn new(output: ChildOutput) -> Self {
        Self {
            input: BufReader::new(output),
            partial: Vec::new(),
        }
    }

    pub(super) async fn next(&mut self) -> Result<Option<Value>> {
        // Keep partial bytes when select switches to control handling.
        (&mut self.input)
            .take((MAX_SDK_FRAME - self.partial.len()) as u64)
            .read_until(b'\n', &mut self.partial)
            .await?;
        match self.partial.last() {
            None => Ok(None),
            Some(b'\n') => {
                let frame = serde_json::from_slice::<Value>(&self.partial);
                self.partial.clear();
                frame
                    .ok()
                    .filter(Value::is_object)
                    .map(Some)
                    .ok_or_else(|| invalid().into())
            }
            _ => Err(invalid().into()),
        }
    }
}

pub(super) fn control(id: &str, subtype: &str) -> Value {
    json!({"type":"control_request", "request_id":id, "request":{"subtype":subtype}})
}

pub(super) fn user(text: String, session: Option<&str>) -> Value {
    json!({
        "type":"user", "message":{"role":"user", "content":text},
        "parent_tool_use_id":null, "session_id":session.unwrap_or("default"),
    })
}

fn response(id: &str, payload: Value) -> Value {
    json!({
        "type":"control_response",
        "response":{"subtype":"success", "request_id":id, "response":payload},
    })
}

pub(super) fn deny(id: &str, message: Option<&str>, interrupt: bool) -> Value {
    let mut payload = json!({
        "behavior":"deny",
        "message":message.unwrap_or("Tool use was denied by the host."),
    });
    if interrupt {
        payload["interrupt"] = json!(true);
    }
    response(id, payload)
}

pub(super) struct Approval {
    pub(super) input: Value,
    pub(super) request: Option<Request>,
}

impl Approval {
    /// Capture the input once, and use that copy for the native response.
    pub(super) fn new(
        generation: u64,
        turn: u64,
        request: &str,
        data: &Value,
    ) -> Result<Option<Self>> {
        let tool = data["tool_name"].as_str().filter(|tool| !tool.is_empty());
        let Some(tool) =
            tool.filter(|tool| *tool != "ExitPlanMode" && data["subtype"] == "can_use_tool")
        else {
            return Ok(None);
        };
        let item = id(&data["tool_use_id"])?;
        let input = data["input"].clone();
        let (kind, decisions, action) =
            if tool == "AskUserQuestion" {
                let questions =
                    input["questions"].as_array().map(|questions| {
                        questions.iter().map(|question| json!({
                    "id":question["question"], "question":question["question"],
                    "header":question["header"], "multi_select":question["multiSelect"],
                    "options":question["options"],
                })).collect::<Vec<_>>()
                    });
                (
                    "question",
                    json!(["answer", "deny"]),
                    json!({"questions":questions}),
                )
            } else {
                let paths: Vec<_> = ["file_path", "notebook_path", "path"]
                    .into_iter()
                    .filter_map(|field| input[field].as_str())
                    .collect();
                // The session-only addRules round trip is unverified (S1 C2b).
                (
                    "tool",
                    json!(["allow", "deny", "cancel"]),
                    json!({"tool":tool, "input":input, "paths":paths}),
                )
            };
        Ok(Some(Self {
            request: Some(Request {
                key: Key {
                    generation,
                    turn,
                    request: request.to_owned(),
                    item: Some(item.to_owned()),
                    instance: 0,
                },
                preview: json!({
                    "kind":kind, "decisions":decisions, "action":action,
                    "call_id":item, "preview_complete":input.is_object(),
                }),
                credit: None,
            }),
            input,
        }))
    }

    pub(super) fn reply(&self, reply: &Reply) -> Value {
        let id = &reply.key.request;
        match reply.decision.as_str() {
            "allow" => response(id, json!({"behavior":"allow", "updatedInput":self.input})),
            "answer"
                if self.input.is_object()
                    && reply.fields.get("answers").is_some_and(Value::is_object) =>
            {
                let mut input = self.input.clone();
                input["answers"] = reply.fields["answers"].clone();
                response(id, json!({"behavior":"allow", "updatedInput":input}))
            }
            "cancel" => deny(id, None, true),
            _ => deny(
                id,
                reply.fields.get("message").and_then(Value::as_str),
                false,
            ),
        }
    }
}
