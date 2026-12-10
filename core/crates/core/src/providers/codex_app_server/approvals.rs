use super::rpc::RequestId;
use crate::session::approval;
use serde_json::{Value, json};
use std::collections::VecDeque;

const COMMAND: &str = "item/commandExecution/requestApproval";
const FILE: &str = "item/fileChange/requestApproval";
const PERMISSIONS: &str = "item/permissions/requestApproval";
const QUESTION: &str = "item/tool/requestUserInput";
pub(super) const ELICITATION: &str = "mcpServer/elicitation/request";
pub(super) const DYNAMIC: &str = "item/tool/call";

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
        command_scope_known: bool,
    ) -> Value {
        let local = params["environmentId"].is_null() || params["environmentId"] == "local";
        let reason = &params["reason"];
        let (kind, action, decisions, complete) = match self {
            Self::Command => {
                let network = &params["networkApprovalContext"];
                let (command, cwd) = if network.is_null() {
                    (params["command"].clone(), params["cwd"].clone())
                } else {
                    // The shared command shape has two required shell fields.
                    // Codex omits them for network-only requests.
                    (json!(""), json!(""))
                };
                let mut action =
                    json!({"command":command,"cwd":cwd,"reason":reason,"network":network});
                if !params["commandActions"].is_null() {
                    action["command_actions"] = params["commandActions"].clone();
                }
                let complete = command_scope_known
                    && params["additionalPermissions"].is_null()
                    && if network.is_null() {
                        nonempty(&command) && nonempty(&cwd)
                    } else {
                        nonempty(&network["host"])
                            && nonempty(&network["protocol"])
                            && network.as_object().is_some_and(|fields| fields.len() == 2)
                            && params["command"].is_null()
                            && params["cwd"].is_null()
                            && params["commandActions"].is_null()
                    };
                let offered = &params["availableDecisions"];
                let choices: Vec<&str> = match offered {
                    Value::Null if network.is_null() => vec!["accept", "cancel"],
                    Value::Null => vec!["accept", "accept_for_session", "cancel"],
                    Value::Array(choices) => choices
                        .iter()
                        .filter_map(|choice| {
                            DECISIONS
                                .iter()
                                .find(|(native, _)| choice == native)
                                .map(|(_, decision)| *decision)
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                ("command", action, json!(choices), complete)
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
                                nonempty(root) && std::path::Path::new(path).is_absolute()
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
            "truncated":self == Self::File && patch == Some(&Value::Null),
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
