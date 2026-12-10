use super::rpc::{Message, RequestId};
use crate::session::approval;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::Path;

const COMMAND: &str = "item/commandExecution/requestApproval";
const FILE: &str = "item/fileChange/requestApproval";
const PERMISSIONS: &str = "item/permissions/requestApproval";
const QUESTION: &str = "item/tool/requestUserInput";
pub(super) const ELICITATION: &str = "mcpServer/elicitation/request";
pub(super) const DYNAMIC: &str = "item/tool/call";

/// Keep oversized permission requests correlatable without buffering their action.
pub(super) fn cap_permission_request(message: &mut Message) {
    if let Message::Request {
        method,
        params: Some(params),
        ..
    } = message
        && method == PERMISSIONS
        && approval::over_preview_cap(params)
    {
        let id = |field: &str| {
            params[field]
                .as_str()
                .filter(|id| crate::protocol::is_wire_id(id))
        };
        *params = json!({"threadId":id("threadId"),"turnId":id("turnId"),
            "itemId":id("itemId"),"truncated":true});
    }
}

const DECISIONS: &[(&str, &str)] = &[
    ("accept", "accept"),
    ("acceptForSession", "accept_for_session"),
    ("decline", "decline"),
    ("cancel", "cancel"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Command,
    File,
    Permissions,
    Question,
}

#[derive(Clone)]
pub(super) struct Pending {
    pub id: RequestId,
    pub item: String,
    pub kind: Kind,
}

impl Kind {
    pub fn from_method(method: &str) -> Option<Self> {
        match method {
            COMMAND => Some(Self::Command),
            FILE => Some(Self::File),
            PERMISSIONS => Some(Self::Permissions),
            QUESTION => Some(Self::Question),
            _ => None,
        }
    }

    pub fn refusal(self) -> Value {
        match self {
            Self::Command | Self::File => json!({"decision":"decline"}),
            Self::Permissions => permission_reply(json!({})),
            Self::Question => json!({"answers":{}}),
        }
    }

    pub fn preview(
        self,
        params: &Value,
        patch: Option<&Value>,
        command_requirements_allow: bool,
    ) -> Value {
        let local = params["environmentId"].is_null() || params["environmentId"] == "local";
        let reason = &params["reason"];
        let (kind, action, decisions, complete) = match self {
            Self::Command => {
                let (action, decisions, complete) =
                    command_preview(params, local && command_requirements_allow);
                ("command", action, decisions, complete)
            }
            Self::File => {
                let root = &params["grantRoot"];
                (
                    "file_change",
                    json!({"changes":patch,"grant_root":root,"reason":reason}),
                    json!(["accept", "accept_for_session", "decline", "cancel"]),
                    patch.is_some()
                        && (root.is_null()
                            || root.as_str().is_some_and(|path| {
                                nonempty(root) && Path::new(path).is_absolute()
                            })),
                )
            }
            Self::Permissions => (
                "permissions",
                json!({"permissions":params["permissions"],"cwd":params["cwd"],"reason":reason}),
                json!(["grant", "deny"]),
                nonempty(&params["cwd"])
                    && params["permissions"].as_object().is_some_and(|fields| {
                        fields.iter().all(|(key, value)| {
                            matches!(key.as_str(), "fileSystem" | "network")
                                && (value.is_null() || value.is_object())
                        })
                    }),
            ),
            Self::Question => (
                "question",
                json!({"questions":questions(&params["questions"])}),
                json!(["answer", "deny"]),
                true,
            ),
        };
        json!({
            "kind":kind,"action":action,"decisions":decisions,
            "preview_complete":local && complete,
            "truncated":(self == Self::File && patch == Some(&Value::Null))
                || (self == Self::Permissions && params["truncated"] == true),
        })
    }
}

impl Pending {
    pub fn response(&self, reply: &approval::Reply) -> Value {
        match (self.kind, reply.decision.as_str()) {
            (Kind::Command | Kind::File, decision) => DECISIONS
                .iter()
                .find(|(_, wire)| *wire == decision)
                .map_or_else(
                    || self.kind.refusal(),
                    |(native, _)| json!({"decision":native}),
                ),
            (Kind::Permissions, "grant") => reply
                .fields
                .get("permissions")
                .filter(|permissions| permissions.is_object())
                .map_or_else(
                    || self.kind.refusal(),
                    |permissions| permission_reply(permissions.clone()),
                ),
            (Kind::Question, "answer") => {
                let answers = reply.fields["answers"]
                    .as_object()
                    .expect("validated answers")
                    .iter()
                    .map(|(id, answer)| (id.clone(), json!({"answers":[answer]})))
                    .collect::<serde_json::Map<_, _>>();
                json!({"answers":answers})
            }
            _ => self.kind.refusal(),
        }
    }
}

fn command_preview(params: &Value, scope_allowed: bool) -> (Value, Value, bool) {
    // The tagged server always includes availableDecisions, then strips it
    // along with additionalPermissions if the connection did not opt in.
    // Its presence on this request proves the scope survived that filter.
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/bespoke_event_handling.rs#L753-L773
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server-protocol/src/protocol/v2/item.rs#L1657-L1682
    let Some(offered) = params["availableDecisions"].as_array() else {
        return (json!({}), json!(["decline"]), false);
    };
    let complete = scope_allowed && plain_command(params);
    if !complete {
        let choices = if offered.iter().any(|choice| choice == "cancel") {
            json!(["decline", "cancel"])
        } else {
            json!(["decline"])
        };
        return (json!({}), choices, false);
    }

    let mut action =
        json!({"command":params["command"], "cwd":params["cwd"], "reason":params["reason"]});
    if !params["commandActions"].is_null() {
        action["command_actions"] = params["commandActions"].clone();
    }
    let decisions = offered
        .iter()
        .filter_map(|decision| {
            DECISIONS
                .iter()
                .find_map(|(native, wire)| (decision == *native).then_some(*wire))
        })
        .collect::<Vec<_>>();
    (action, json!(decisions), true)
}

fn plain_command(params: &Value) -> bool {
    // An unrecognized member may carry authority absent from the preview.
    params.as_object().is_some_and(|fields| {
        fields.iter().all(|(name, value)| match name.as_str() {
            "kind"
            | "threadId"
            | "turnId"
            | "itemId"
            | "environmentId"
            | "availableDecisions"
            | "startedAtMs"
            | "proposedExecpolicyAmendment" => true,
            "approvalId"
            | "additionalPermissions"
            | "networkApprovalContext"
            | "proposedNetworkPolicyAmendments" => value.is_null(),
            "command" => nonempty(value),
            "cwd" => {
                nonempty(value)
                    && value
                        .as_str()
                        .is_some_and(|cwd| Path::new(cwd).is_absolute())
            }
            "reason" => value.is_null() || value.is_string(),
            "commandActions" => value.is_null() || value.is_array(),
            _ => false,
        })
    }) && params["kind"] == "command"
        && params.get("command").is_some()
        && params.get("cwd").is_some()
}

fn permission_reply(permissions: Value) -> Value {
    json!({"permissions":permissions,"scope":"turn"})
}

fn nonempty(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| !text.is_empty() && !text.contains('\0'))
}

fn questions(value: &Value) -> Option<Vec<Value>> {
    value
        .as_array()?
        .iter()
        .map(|question| {
            // The shared question event cannot mark a response as secret.
            if !matches!(&question["isSecret"], Value::Null | Value::Bool(false))
                || !nonempty(&question["id"])
            {
                return None;
            }
            let options = if question["options"].is_null() {
                json!([])
            } else {
                question["options"].clone()
            };
            Some(json!({
                "id":question["id"], "header":question["header"], "question":question["question"],
                "options":options, "multi_select":false,
            }))
        })
        .collect()
}

/// Translate the authoritative patch without accepting or guessing missing fields.
pub(super) fn changes(value: &Value) -> Option<Vec<Value>> {
    value
        .as_array()?
        .iter()
        .map(|entry| {
            let path = entry["path"]
                .as_str()
                .filter(|_| nonempty(&entry["path"]))?;
            let diff = entry["diff"].as_str()?;
            let kind = &entry["kind"];
            match kind["type"].as_str()? {
                "add" | "delete" => Some(json!({"path":path,"diff":diff,"kind":kind["type"]})),
                "update" if kind["move_path"].is_null() => {
                    Some(json!({"path":path,"diff":diff,"kind":"update"}))
                }
                "update" if nonempty(&kind["move_path"]) => Some(
                    json!({"path":path,"diff":diff,"kind":"move","move_path":kind["move_path"]}),
                ),
                _ => None,
            }
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Patches(VecDeque<(String, Value)>);

impl Patches {
    pub fn get(&self, item: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(id, _)| id == item)
            .map(|(_, patch)| patch)
    }

    pub fn update(&mut self, item: &str, changes: Option<&Value>) {
        self.0.retain(|(id, _)| id != item);
        let Some(patch) = changes.and_then(self::changes).map(Value::Array) else {
            return;
        };
        // Tool items without an approval can accumulate throughout a turn.
        // Eviction makes a later approval incomplete.
        if self.0.len() == 16 {
            self.0.pop_front();
        }
        let patch = if approval::over_preview_cap(&patch) {
            Value::Null
        } else {
            patch
        };
        self.0.push_back((item.to_owned(), patch));
    }
}
