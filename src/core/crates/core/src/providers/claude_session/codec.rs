use crate::base::failure::{Failure, Result};
use crate::wire::protocol::is_wire_id;
use crate::providers::{Shape, parse_object};
use crate::session::approval::Owner;
use crate::session::approval::{Key, Reply, Request, over_preview_cap};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) fn invalid() -> Failure {
    Failure::protocol("Claude returned an invalid session frame.")
}

/// Name only a fixed parser field, never native field contents.
pub(super) fn invalid_field(field: &'static str) -> Failure {
    Failure::protocol(&format!(
        "Claude returned an invalid session frame ({field})."
    ))
}

pub(super) fn id(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|id| is_wire_id(id))
        .ok_or_else(|| invalid().into())
}

/// Which of the commands the library sends the CLI advertises as its own.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Builtins {
    pub(super) rename: bool,
    pub(super) compact: bool,
}

impl Builtins {
    pub(super) fn of(commands: &Value) -> Self {
        Self {
            rename: supports_builtin(commands, "rename"),
            compact: supports_builtin(commands, "compact"),
        }
    }

    /// Only what both lists advertise stays.
    pub(super) fn and(self, other: Self) -> Self {
        Self {
            rename: self.rename && other.rename,
            compact: self.compact && other.compact,
        }
    }
}

/// What the inventories of `system/init` leave of the proof. Those name no
/// origin, so they can only take a command away.
#[derive(Clone, Copy, Default)]
pub(super) enum Listed {
    /// No init yet: the command list alone decides.
    #[default]
    Unseen,
    /// A session replaced another one and has not listed its commands yet.
    Replaced,
    Seen(Builtins),
}

impl Listed {
    pub(super) fn observe(&mut self, init: &Value) {
        let relisted = matches!(self, Self::Replaced);
        let free = |name: &str| {
            let named = |list: &str| {
                init[list].as_array().map(|names| names.iter().filter(|entry| *entry == name).count())
            };
            let listed = named("slash_commands");
            named("skills").is_none_or(|count| count == 0)
                // A replaced session proves a command again by naming it.
                && if relisted { listed == Some(1) } else { listed.is_none_or(|count| count <= 1) }
        };
        let found = Builtins { rename: free("rename"), compact: free("compact") };
        *self = match self {
            Self::Seen(before) => Self::Seen(before.and(found)),
            _ => Self::Seen(found),
        };
    }

    pub(super) fn allows(self) -> Builtins {
        match self {
            Self::Unseen => Builtins { rename: true, compact: true },
            Self::Replaced => Builtins::default(),
            Self::Seen(builtins) => builtins,
        }
    }
}

/// Exactly one command answers to the name, and it is the CLI's own.
fn supports_builtin(commands: &Value, name: &str) -> bool {
    let Some(commands) = commands.as_array() else {
        return false;
    };
    let mut candidates = commands.iter().filter(|command| {
        command["name"] == name
            || command["aliases"]
                .as_array()
                .is_some_and(|aliases| aliases.iter().any(|alias| alias == name))
    });
    candidates
        .next()
        .is_some_and(|command| command["name"] == name && command["builtin"] == true)
        && candidates.next().is_none()
}

impl crate::session::transport::DecodeFrame for Value {
    fn decode(line: &[u8]) -> Option<Self> {
        parse_object(std::str::from_utf8(line).ok()?, &Shape::Unique).map(Value::Object)
    }
}

pub(super) fn control(id: &str, subtype: &str) -> Value {
    json!({"type":"control_request", "request_id":id, "request":{"subtype":subtype}})
}

/// Stop one sub-agent.
pub(super) fn stop_task(id: &str, task: &str) -> Value {
    let mut request = control(id, "stop_task");
    request["request"]["task_id"] = json!(task);
    request
}

pub(super) fn user(text: String, session: Option<&str>, uuid: &str) -> Value {
    json!({
        "type":"user", "message":{"role":"user", "content":text},
        "parent_tool_use_id":null, "session_id":session.unwrap_or("default"), "uuid":uuid,
    })
}

/// Explicit attribution must identify the sole input submitted to this turn.
pub(super) fn prompt_match(frame: &Value, id: &str) -> Option<bool> {
    let single = frame.get("user_message_uuid");
    let all = frame.get("user_message_uuids");
    (single.is_some() || all.is_some()).then(|| {
        single.is_none_or(|value| value == id)
            && all.is_none_or(|value| {
                value
                    .as_array()
                    .is_some_and(|ids| matches!(ids.as_slice(), [value] if value == id))
            })
    })
}

pub(super) fn response(id: &str, payload: Value) -> Value {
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
    closed_request: bool,
    blocked_paths: Vec<Value>,
    pub(super) input: Option<Arc<Value>>,
    pub(super) request: Request,
}

impl Approval {
    /// Attach observations only to the retained original input of a closed native request.
    pub(super) fn qualify(&mut self, context: &super::file_scope::Context<'_>) {
        if !self.closed_request {
            return;
        }
        let Some(input) = self.input.as_deref() else {
            return;
        };
        let Some(tool) = self.request.preview["action"]["tool"].as_str() else {
            return;
        };
        let Some(proof) = super::file_scope::qualify(tool, input, context, &self.blocked_paths)
        else {
            return;
        };
        if let Some(evidence) = self.request.evidence.take() {
            self.request.evidence = Some(evidence.with_qualification(proof));
        }
    }

    /// Normalize before retaining native input so a refusal-only request holds no action.
    pub(super) fn new(
        generation: u64,
        turn: u64,
        request: &str,
        owner: Option<Owner>,
        ticket: Option<u64>,
        data: &mut Value,
        tool: &str,
    ) -> Result<Self> {
        let closed_request = data.as_object().is_some_and(|object| {
            object.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "subtype"
                        | "tool_name"
                        | "input"
                        | "tool_use_id"
                        | "description"
                        | "display_name"
                        | "permission_suggestions"
                        | "decision_reason"
                        | "decision_reason_type"
                        | "suggestions"
                        | "blockedPath"
                        | "blocked_path"
                        | "decisionReason"
                        | "toolUseID"
                        | "agentID"
                        | "agent_id"
                )
            }) && data["subtype"] == "can_use_tool"
                && data["tool_name"] == tool
                && !tool.is_empty()
                && data["input"].is_object()
        });
        let item = id(&data["tool_use_id"])?.to_owned();
        let native = (!over_preview_cap(data)).then(|| data.clone());
        // Metadata is never forwarded. Only bounded blocked targets supply scope constraints.
        let blocked_paths = if native.is_some() {
            ["blocked_path", "blockedPath"]
                .into_iter()
                .filter_map(|key| data.get(key).cloned())
                .collect()
        } else {
            Vec::new()
        };
        let input = data["input"].take();
        let truncated = over_preview_cap(&input);
        let (kind, decisions) = if tool == "AskUserQuestion" {
            ("question", json!(["answer", "deny"]))
        } else if tool == "ExitPlanMode" {
            ("plan_exit", json!(["accept", "deny"]))
        } else {
            // The session-only addRules round trip is unverified (S1 C2b).
            ("tool", json!(["allow", "deny", "cancel"]))
        };
        let action = if truncated {
            json!({})
        } else {
            action(kind, tool, &input)
        };
        let mut request = Request {
            evidence: None,
            key: Key {
                generation,
                turn,
                request: request.to_owned(),
                item: Some(item.clone()),
                instance: 0,
                owner,
                ticket,
            },
            preview: json!({
                "kind":kind, "decisions":decisions, "action":action,
                "call_id":item, "preview_complete":input.is_object(), "truncated":truncated,
            }),
            credit: None,
        };
        request.evidence = native.map(|native| {
            crate::session::approval::Evidence::decode(
                "claude",
                &request.key,
                native,
                &request.preview,
            )
        });
        request.normalize()?;
        let input = (kind != "plan_exit" && request.preview["preview_complete"] == true)
            .then(|| Arc::new(input));
        Ok(Self {
            request,
            input,
            closed_request,
            blocked_paths,
        })
    }
}

fn action(kind: &str, tool: &str, input: &Value) -> Value {
    if kind == "question" {
        let questions = input["questions"].as_array().map(|questions| {
            questions
                .iter()
                .map(|question| {
                    json!({
                        "id":question["question"], "question":question["question"],
                        "header":question["header"], "multi_select":question["multiSelect"],
                        "options":question["options"],
                    })
                })
                .collect::<Vec<_>>()
        });
        return json!({"questions":questions});
    }
    if kind == "plan_exit" {
        return json!({"plan":input["plan"], "next_modes":["ask","accept_edits"]});
    }
    json!({"tool":tool, "input":input, "paths":paths(input).collect::<Vec<_>>()})
}

pub(super) fn paths(input: &Value) -> impl Iterator<Item = &str> {
    ["file_path", "notebook_path", "path"]
        .into_iter()
        .filter_map(|field| input[field].as_str())
}

pub(super) fn reply(input: Option<&Value>, reply: &Reply) -> Value {
    let id = &reply.key.request;
    if let Some(mode) = reply.plan_exit_mode() {
        return deny(
            id,
            Some(&format!(
                "The user approved the plan. This turn ends; work continues in a new turn in {mode}."
            )),
            true,
        );
    }
    match (reply.decision.as_str(), input) {
        ("allow", Some(input)) => response(id, json!({"behavior":"allow", "updatedInput":input})),
        ("answer", Some(input)) if reply.fields.get("answers").is_some_and(Value::is_object) => {
            let mut input = input.clone();
            input["answers"] = reply.fields["answers"].clone();
            response(id, json!({"behavior":"allow", "updatedInput":input}))
        }
        ("cancel", _) => deny(id, None, true),
        _ => deny(
            id,
            reply.fields.get("message").and_then(Value::as_str),
            false,
        ),
    }
}

#[test]
fn refusal_only_requests_retain_no_oversized_input() {
    for id in 0..crate::session::CONTROL_QUEUE {
        let mut data = json!({
            "tool_use_id":"tool", "input":{"content":"x".repeat(300 * 1024)},
        });
        let approval = Approval::new(1, 1, &id.to_string(), None, None, &mut data, "Write").unwrap();
        assert!(approval.input.is_none());
        assert_eq!(approval.request.preview["action"], json!({}));
        assert_eq!(approval.request.preview["truncated"], true);
        assert!(approval.request.preview.to_string().len() < 200);
    }
}

#[test]
fn oversized_metadata_retains_no_blocked_targets_or_evidence() {
    let mut data = json!({"subtype":"can_use_tool", "tool_name":"Write", "tool_use_id":"item",
        "input":{"file_path":"/synthetic", "content":"data"}, "blocked_path":"x".repeat(300 * 1024)});
    let approval = Approval::new(1, 1, "request", None, None, &mut data, "Write").unwrap();
    assert!(approval.blocked_paths.is_empty());
    assert!(approval.request.evidence.is_none());
}

/// Control replies and records that show or start model work. The CLI also
/// sends informational records before and between them, and adds new kinds
/// often, so an ordered exchange looks only at these.
pub(crate) fn is_activity(value: &Value) -> bool {
    match value["type"].as_str() {
        Some("system") => value["subtype"] == "init" || value["status"] == "requesting",
        Some(
            "assistant" | "user" | "stream_event" | "result" | "tool_progress" | "control_request"
            | "control_response",
        ) => true,
        _ => false,
    }
}
