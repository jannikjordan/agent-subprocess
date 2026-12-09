//! Approval identities and reply validation shared by all session adapters.

use super::{Result, identifier, invalid};
use crate::failure::Failure;
use crate::protocol::is_wire_id;
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Key {
    pub generation: u64,
    pub turn: u64,
    pub request: String,
    pub item: Option<String>,
}

#[cfg_attr(not(debug_assertions), allow(dead_code))]
pub(super) struct Request {
    pub key: Key,
    // The adapter provides structured action data and marks missing evidence.
    pub preview: Value,
}

pub(super) struct Reply {
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    pub key: Key,
    pub decision: String,
    pub fields: Map<String, Value>,
}

pub(super) struct Pending {
    pub id: String,
    pub request: Request,
    pub deadline: Option<tokio::time::Instant>,
}

fn policy(
    kind: &Value,
) -> (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
) {
    match kind.as_str() {
        Some("tool") => (
            "deny",
            &["allow", "allow_for_session", "deny", "cancel"],
            &["tool", "input", "paths"],
        ),
        Some("question") => ("deny", &["answer", "deny"], &["questions"]),
        Some("plan_exit") => ("deny", &["accept", "deny"], &["plan", "next_modes"]),
        Some("command") => (
            "decline",
            &["accept", "accept_for_session", "decline", "cancel"],
            &["command", "cwd"],
        ),
        Some("file_change") => (
            "decline",
            &["accept", "accept_for_session", "decline", "cancel"],
            &["changes", "grant_root"],
        ),
        Some("permissions") => ("deny", &["grant", "deny"], &["permissions"]),
        _ => ("deny", &[], &[]),
    }
}

fn capped(value: &Value) -> bool {
    match value {
        Value::String(text) => text.len() > 256 * 1024,
        Value::Array(values) => values.iter().any(capped),
        Value::Object(values) => values
            .iter()
            .any(|(key, value)| key.len() > 256 * 1024 || capped(value)),
        _ => false,
    }
}

impl Request {
    pub fn normalize(&mut self) -> Result<()> {
        let (deny, allowed, required) = policy(&self.preview["kind"]);
        let action = &self.preview["action"];
        let malformed = || Failure::protocol("The provider sent an invalid approval.");
        let offered = self.preview["decisions"].as_array().ok_or_else(malformed)?;
        if allowed.is_empty() || !action.is_object() {
            return Err(malformed());
        }
        let truncated = self.preview["truncated"] == true
            || capped(action)
            || action.to_string().len() > 1024 * 1024;
        let has_patch = self.preview["kind"] != "file_change"
            || action["changes"].as_array().is_some_and(|changes| {
                !changes.is_empty()
                    && changes.iter().all(|change| {
                        change["diff"].as_str().is_some_and(|diff| {
                            !diff.is_empty()
                                || change["kind"] == "add"
                                || change["kind"] == "delete"
                        }) && (change["kind"] != "move"
                            || change["move_path"]
                                .as_str()
                                .is_some_and(|path| !path.is_empty()))
                    })
            });
        let complete = !truncated
            && self.preview["preview_complete"] == true
            && has_patch
            && required.iter().all(|field| match *field {
                "input" => action.get(field).is_some(),
                "paths" => action[field]
                    .as_array()
                    .is_some_and(|paths| paths.iter().all(Value::is_string)),
                "questions" | "next_modes" | "changes" => action[field]
                    .as_array()
                    .is_some_and(|entries| !entries.is_empty()),
                "permissions" => action[field].is_object(),
                "grant_root" => action
                    .get(field)
                    .is_some_and(|root| root.is_null() || root.is_string()),
                _ => action[field].is_string(),
            });
        let mut decisions = Vec::new();
        for decision in offered.iter().filter_map(Value::as_str) {
            if allowed.contains(&decision)
                && (complete || decision == deny || decision == "cancel")
                && (decision != "accept_for_session" || !action["grant_root"].is_string())
                && (decision != "allow_for_session"
                    || (action["rule"]["scope"] == "session" && action["rule"]["text"].is_string()))
                && !decisions.contains(&decision)
            {
                decisions.push(decision);
            }
        }
        if decisions.is_empty() {
            decisions.push(deny);
        }
        let decisions = serde_json::json!(decisions);
        if truncated {
            self.preview["truncated"] = Value::Bool(true);
        }
        if truncated || (!complete && self.preview["preview_complete"] == true) {
            self.preview["action"] = serde_json::json!({});
        }
        self.preview["decisions"] = decisions;
        self.preview["preview_complete"] = Value::Bool(complete);
        Ok(())
    }

    pub fn refusal(&self) -> Reply {
        self.reply(policy(&self.preview["kind"]).0, Map::new())
    }

    fn reply(&self, decision: &str, fields: Map<String, Value>) -> Reply {
        Reply {
            key: self.key.clone(),
            decision: decision.to_owned(),
            fields,
        }
    }
}

pub(super) fn reply_id(frame: &Map<String, Value>) -> Result<&str> {
    frame
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|id| is_wire_id(id))
        .ok_or_else(invalid)
}

pub(super) fn rejected(reason: &'static str) -> Failure {
    Failure::new("invalid_request", "The approval reply cannot be applied.").with_reason(reason)
}

impl Pending {
    pub fn validate_reply(&self, frame: &Map<String, Value>) -> Result<Reply> {
        let preview = &self.request.preview;
        let decision = identifier(frame.get("decision").ok_or_else(invalid)?)?;
        if !policy(&preview["kind"]).1.contains(&decision) {
            return Err(rejected("wrong_kind"));
        }
        if !preview["decisions"]
            .as_array()
            .is_some_and(|values| values.iter().any(|value| value == decision))
        {
            return Err(rejected("decision_not_offered"));
        }
        let plan_exit = preview["kind"] == "plan_exit" && decision == "accept";
        let permitted = match decision {
            "deny" | "decline" => Some("message"),
            "answer" => Some("answers"),
            _ if plan_exit => Some("next_mode"),
            _ => None,
        };
        let mut fields = Map::new();
        for field in ["message", "answers", "next_mode"] {
            if let Some(value) = frame.get(field) {
                if permitted != Some(field) {
                    return Err(rejected("field_not_allowed"));
                }
                fields.insert(field.to_owned(), value.clone());
            }
        }
        match permitted {
            Some("message")
                if fields
                    .get("message")
                    .is_some_and(|message| !message.is_string()) =>
            {
                return Err(invalid());
            }
            Some("answers")
                if !fields
                    .get("answers")
                    .and_then(Value::as_object)
                    .is_some_and(|answers| answers.values().all(Value::is_string)) =>
            {
                return Err(invalid());
            }
            Some("next_mode") => {
                let mode = fields
                    .get("next_mode")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                if !matches!(mode, "ask" | "accept_edits")
                    || !preview["action"]["next_modes"]
                        .as_array()
                        .is_some_and(|modes| modes.iter().any(|value| value == mode))
                {
                    return Err(rejected("decision_not_offered"));
                }
            }
            _ => {}
        }
        Ok(self.request.reply(decision, fields))
    }
}

#[test]
fn incomplete_previews_strip_approval_decisions() {
    use serde_json::json;
    for (action, truncated) in [
        (
            json!({"changes":[{"path":"notes.txt","kind":"update"}],"grant_root":null}),
            false,
        ),
        (
            json!({"changes":[{"path":"notes.txt","kind":"move","diff":"A patch"}],"grant_root":null}),
            false,
        ),
        (
            json!({"changes":[{"path":"notes.txt","kind":"update","diff":"x".repeat(256 * 1024 + 1)}],"grant_root":null}),
            true,
        ),
    ] {
        let mut request = Request {
            key: Key {
                generation: 1,
                turn: 1,
                request: "native".into(),
                item: Some("item".into()),
            },
            preview: json!({"kind":"file_change","preview_complete":true,
                "decisions":["accept","accept_for_session","decline","cancel"],"action":action}),
        };
        request.normalize().unwrap();
        assert_eq!(request.preview["preview_complete"], false);
        assert_eq!(request.preview["decisions"], json!(["decline", "cancel"]));
        assert_eq!(request.preview["truncated"] == true, truncated);
    }
}
