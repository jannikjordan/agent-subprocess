use super::path_uri::names_local_path;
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

pub(super) fn mcp_tool_approval(method: &str, params: &Value) -> bool {
    method == ELICITATION
        && params["mode"] == "form"
        && params["_meta"]["codex_approval_kind"] == "mcp_tool_call"
}

pub(super) fn valid_permissions(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.iter().all(|(key, value)| {
            matches!(key.as_str(), "fileSystem" | "network")
                && (value.is_null() || value.is_object())
        })
    })
}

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
                .filter(|id| crate::wire::protocol::is_wire_id(id))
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
    /// The thread of the sub-agent that asked.
    pub thread: Option<String>,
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

    pub fn method(self) -> &'static str {
        match self {
            Self::Command => COMMAND,
            Self::File => FILE,
            Self::Permissions => PERMISSIONS,
            Self::Question => QUESTION,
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
        command_scope_visible: bool,
    ) -> Value {
        let local = params["environmentId"].is_null() || params["environmentId"] == "local";
        let reason = &params["reason"];
        let (kind, action, decisions, complete) = match self {
            Self::Command => {
                let (action, decisions, complete) =
                    command_preview(params, local && command_scope_visible);
                ("command", action, decisions, complete)
            }
            Self::File => {
                let root = &params["grantRoot"];
                (
                    "file_change",
                    json!({"changes":patch,"grant_root":root,"reason":reason}),
                    json!(["accept", "accept_for_session", "decline", "cancel"]),
                    patch.is_some() && file_request_is_complete(params),
                )
            }
            Self::Permissions => (
                "permissions",
                json!({"permissions":params["permissions"],"cwd":params["cwd"],"reason":reason}),
                json!(["grant", "deny"]),
                nonempty(&params["cwd"]) && valid_permissions(&params["permissions"]),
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

fn command_preview(params: &Value, scope_visible: bool) -> (Value, Value, bool) {
    let action = scope_visible.then(|| command_action(params)).flatten();
    let offered = params.get("availableDecisions");
    if let Some(action) = action {
        let decisions = match offered {
            // Remove persistent amendments. Ordinary commands can also be declined
            // through the native response when no explicit choices are supplied.
            // Checked with the generated 0.178.0 App Server response schema.
            None | Some(Value::Null) if action["network"].is_object() => {
                Some(json!(["accept", "accept_for_session", "cancel"]))
            }
            None | Some(Value::Null) => Some(json!(["accept", "decline", "cancel"])),
            Some(Value::Array(choices)) if choices.iter().all(valid_command_decision) => {
                Some(json!(
                    choices
                        .iter()
                        .filter_map(|decision| {
                            DECISIONS
                                .iter()
                                .find_map(|(native, wire)| (decision == *native).then_some(*wire))
                        })
                        .collect::<Vec<_>>()
                ))
            }
            _ => None,
        };
        if let Some(decisions) = decisions {
            return (action, decisions, true);
        }
    }

    let choices = if offered
        .and_then(Value::as_array)
        .is_some_and(|choices| choices.iter().any(|choice| choice == "cancel"))
    {
        json!(["decline", "cancel"])
    } else {
        json!(["decline"])
    };
    (json!({}), choices, false)
}

fn valid_command_decision(decision: &Value) -> bool {
    if let Some(decision) = decision.as_str() {
        return DECISIONS.iter().any(|(native, _)| *native == decision);
    }
    // Validate the tagged variants before filtering unsupported choices.
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server-protocol/src/protocol/v2/item.rs#L66-L87
    decision.as_object().is_some_and(|fields| {
        fields.len() == 1
            && fields
                .iter()
                .all(|(variant, payload)| match variant.as_str() {
                    "acceptWithExecpolicyAmendment" => {
                        approval::array(&payload["execpolicy_amendment"], Value::is_string)
                    }
                    "applyNetworkPolicyAmendment" => {
                        valid_network_amendment(&payload["network_policy_amendment"])
                    }
                    _ => false,
                })
    })
}

fn valid_network_amendment(value: &Value) -> bool {
    value["host"].is_string() && matches!(value["action"].as_str(), Some("allow" | "deny"))
}

fn nullable_string(value: &Value) -> bool {
    value.is_null() || value.is_string()
}

pub(super) fn members(value: &Value, mut valid: impl FnMut(&str, &Value) -> bool) -> bool {
    value
        .as_object()
        .is_some_and(|fields| fields.iter().all(|(name, value)| valid(name, value)))
}

/// An unknown member can widen what accepting grants, as `grantRoot` does, and the
/// preview would not show it. The patch alone cannot make such a request complete.
pub(super) fn file_request_is_complete(params: &Value) -> bool {
    members(params, |key, value| match key {
        "threadId" | "turnId" | "itemId" => nonempty(value),
        "environmentId" => value == "local",
        "startedAtMs" => value.is_i64(),
        "reason" => nullable_string(value),
        "grantRoot" => {
            value.is_null()
                || value
                    .as_str()
                    .is_some_and(|path| !path.contains('\0') && Path::new(path).is_absolute())
        }
        _ => false,
    })
}

/// Keep an approval patch only when it is the pending one of the local environment.
/// Unknown members do not change the path, kind and diff the preview shows.
pub(super) fn patch_frame<'a>(
    method: &str,
    params: &'a Value,
) -> Option<(&'a Value, Option<&'a Value>)> {
    let item = &params["item"];
    match method {
        "item/started" if item["type"] == "fileChange" => {
            let complete =
                item["status"] == "inProgress" && valid_members(params) && valid_members(item);
            Some((&item["id"], complete.then_some(&item["changes"])))
        }
        "item/fileChange/patchUpdated" => Some((
            &params["itemId"],
            valid_members(params).then_some(&params["changes"]),
        )),
        "item/completed" if item["type"] == "fileChange" => Some((&item["id"], None)),
        _ => None,
    }
}

/// Check the location and timestamps any part of a file change frame can state.
fn valid_members(value: &Value) -> bool {
    members(value, |key, value| match key {
        "environmentId" => value.is_null() || value == "local",
        "startedAtMs" | "completedAtMs" => value.is_null() || value.is_i64(),
        _ => true,
    })
}

fn valid_parsed_command_action(value: &Value) -> bool {
    if !value["command"].is_string() {
        return false;
    }
    match value["type"].as_str() {
        Some("read") => value["name"].is_string() && value["path"].is_string(),
        Some("listFiles") => nullable_string(&value["path"]),
        Some("search") => nullable_string(&value["path"]) && nullable_string(&value["query"]),
        Some("unknown") => true,
        _ => false,
    }
}

fn command_action(params: &Value) -> Option<Value> {
    // An unrecognized member may carry authority absent from the preview.
    let known_members = params
        .as_object()?
        .iter()
        .all(|(name, value)| match name.as_str() {
            "kind"
            | "threadId"
            | "turnId"
            | "itemId"
            | "environmentId"
            | "availableDecisions"
            | "networkApprovalContext"
            | "command"
            | "cwd" => true,
            "startedAtMs" => value.is_i64(),
            "approvalId" => {
                value.is_null() || value.as_str().is_some_and(crate::wire::protocol::is_wire_id)
            }
            "additionalPermissions" => value.is_null(),
            "reason" => nullable_string(value),
            "commandActions" => {
                value.is_null() || approval::array(value, valid_parsed_command_action)
            }
            "proposedExecpolicyAmendment" => {
                value.is_null() || approval::array(value, Value::is_string)
            }
            "proposedNetworkPolicyAmendments" => {
                value.is_null() || approval::array(value, valid_network_amendment)
            }
            _ => false,
        });
    if !known_members {
        return None;
    }

    let network = &params["networkApprovalContext"];
    if !network.is_null() {
        // Codex omits the command fields when a running command requests network access.
        // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/bespoke_event_handling.rs#L737-L773
        return (network.as_object().is_some_and(|fields| fields.len() == 2)
            && approval::valid_network_action(network)
            && [
                "command",
                "cwd",
                "commandActions",
                "proposedExecpolicyAmendment",
            ]
            .iter()
            .all(|field| params[field].is_null()))
        .then(|| json!({"network":network,"reason":params["reason"]}));
    }

    let cwd = &params["cwd"];
    if !nonempty(&params["command"])
        || !nonempty(cwd)
        || !cwd.as_str().is_some_and(|cwd| Path::new(cwd).is_absolute())
        || !params["proposedNetworkPolicyAmendments"].is_null()
    {
        return None;
    }
    let mut action = json!({"command":params["command"], "cwd":cwd, "reason":params["reason"]});
    if !params["commandActions"].is_null() {
        action["command_actions"] = params["commandActions"].clone();
    }
    Some(action)
}

fn permission_reply(permissions: Value) -> Value {
    json!({"permissions":permissions,"scope":"turn"})
}

pub(super) fn nonempty(value: &Value) -> bool {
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

/// Translate the authoritative patch for display without guessing missing fields.
/// Other members of a change are ignored. The kind has to be known in full, because
/// it says what happens to which file: an unknown member could be another target.
/// The result is no proof of a closed schema, which an automatic grant would need.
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
            let valid = members(kind, |key, _| {
                key == "type"
                    || (matches!(key, "move_path" | "movePathUri") && kind["type"] == "update")
            });
            if !valid {
                return None;
            }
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

/// Translate a patch for an approval. A stated location has to be the displayed one.
/// Codex reports null when it does not know the environment.
fn approvable_changes(value: &Value) -> Option<Vec<Value>> {
    let located = |uri: &Value, path: &Value| {
        uri.is_null()
            || matches!((uri.as_str(), path.as_str()),
                (Some(uri), Some(path)) if names_local_path(uri, path))
    };
    approval::array(value, |entry| {
        let kind = &entry["kind"];
        valid_members(entry)
            && located(&entry["pathUri"], &entry["path"])
            && located(&kind["movePathUri"], &kind["move_path"])
    })
    .then(|| changes(value))?
}

struct Patch {
    item: String,
    preview: Option<Value>,
    /// Whether the frame that started the item passed the check for automatic grants.
    closed: bool,
    /// The length of the preview as JSON.
    bytes: usize,
}

fn size(preview: &Option<Value>) -> usize {
    preview
        .as_ref()
        .map_or(0, |preview| preview.to_string().len())
}

#[derive(Default)]
pub(super) struct Patches(VecDeque<Patch>);

impl Patches {
    fn find(&self, item: &str) -> Option<&Patch> {
        self.0.iter().find(|patch| patch.item == item)
    }

    pub fn get(&self, item: &str) -> Option<&Value> {
        self.find(item)?.preview.as_ref()
    }

    /// What the kept previews take.
    pub fn bytes(&self) -> usize {
        self.0.iter().map(|patch| patch.bytes).sum()
    }

    /// The patch as Codex stored it when the item started, if a grant may cover it.
    pub fn closed(&self, item: &str) -> Option<&Value> {
        self.find(item)
            .filter(|patch| patch.closed)?
            .preview
            .as_ref()
    }

    /// Codex runs the patch of `item/started`, whatever it reports for the item later.
    pub fn start(&mut self, item: &str, changes: Option<&Value>, closed: bool) {
        self.update(item, "item/started", changes);
        if let Some(patch) = self.0.iter_mut().find(|patch| patch.item == item) {
            patch.closed = closed;
        }
    }

    pub fn update(&mut self, item: &str, method: &str, changes: Option<&Value>) {
        let preview = changes
            .and_then(approvable_changes)
            .map(Value::Array)
            .map(|patch| {
                if approval::over_preview_cap(&patch) {
                    Value::Null
                } else {
                    patch
                }
            });
        if method == "item/fileChange/patchUpdated" {
            // Only changes are replaced. A refused started envelope cannot be repaired.
            if let Some(patch) = self.0.iter_mut().find(|patch| patch.item == item) {
                patch.bytes = size(&preview);
                patch.preview = preview;
                patch.closed = false;
            }
            return;
        }
        self.0.retain(|patch| patch.item != item);
        if changes.is_none() {
            return;
        }
        // Tool items without an approval can accumulate throughout a turn.
        // Eviction makes a later approval incomplete.
        if self.0.len() == 16 {
            self.0.pop_front();
        }
        self.0.push_back(Patch {
            item: item.to_owned(),
            bytes: size(&preview),
            preview,
            closed: false,
        });
    }
}

#[test]
fn policy_inspects_native_scope_before_projection() {
    let base = json!({"environmentId":"local", "threadId":"t", "turnId":"u", "itemId":"i", "command":"echo test", "cwd":std::env::temp_dir(), "availableDecisions":["accept","decline"]});
    for (field, value) in [
        (
            "networkApprovalContext",
            json!({"host":"example.invalid","protocol":"https"}),
        ),
        ("additionalPermissions", json!({"network":{}})),
        ("proposedExecpolicyAmendment", json!(["echo"])),
        (
            "proposedNetworkPolicyAmendments",
            json!([{"host":"example.invalid","action":"allow"}]),
        ),
        (
            "availableDecisions",
            json!(["accept", "decline", {"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["echo"]}}]),
        ),
        ("unknown", json!(true)),
    ] {
        let mut params = base.clone();
        params[field] = value;
        let mut request = approval::Request {
            evidence: None,
            key: approval::Key {
                instance: 1,
                generation: 1,
                turn: 1,
                request: "r".into(),
                item: None,
                owner: None,
                ticket: None,
            },
            preview: Kind::Command.preview(&params, None, true),
            credit: None,
        };
        request.restrict_policy("auto_approve");
        request.normalize().unwrap();
        assert!(
            !request.preview["decisions"]
                .as_array()
                .unwrap()
                .contains(&json!("accept")),
            "{field}"
        );
    }
    let patch = json!([{"path":"a","kind":"update","diff":"patch"}]);
    for root in [None, Some(Value::Null), Some(json!("/tmp"))] {
        let mut params = json!({"environmentId":"local"});
        if let Some(root) = &root {
            params["grantRoot"] = root.clone();
        }
        let preview = Kind::File.preview(&params, Some(&patch), true);
        assert_eq!(
            approval::policy_decision(
                "auto_approve",
                &approval::Request {
                    evidence: None,
                    key: approval::Key {
                        instance: 1,
                        generation: 1,
                        turn: 1,
                        request: "r".into(),
                        item: None,
                        owner: None,
                        ticket: None,
                    },
                    preview,
                    credit: None
                }
            ),
            Some("decline")
        );
    }
    assert_eq!(
        approval::policy_decision(
            "auto_approve",
            &approval::Request {
                evidence: None,
                key: approval::Key {
                    instance: 1,
                    generation: 1,
                    turn: 1,
                    request: "r".into(),
                    item: None,
                    owner: None,
                    ticket: None,
                },
                preview: Kind::Command.preview(&base, None, true),
                credit: None
            }
        ),
        Some("decline")
    );
}

#[cfg(test)]
#[path = "auto_approve_tests.rs"]
mod auto_approve_tests;
