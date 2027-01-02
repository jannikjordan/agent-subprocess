//! Stops that arrive after the script: closing a session stops what still runs,
//! and a real CLI does not exit on that.

use serde_json::{Map, Value};

/// The script of a session that accepts late stops, and nothing otherwise.
#[derive(Default)]
pub(super) struct LateStops(Option<Value>);

impl LateStops {
    pub(super) fn of(spec: &Map<String, Value>) -> Self {
        let allowed = spec.get("allow_late_stops") == Some(&Value::Bool(true));
        Self(spec.get("script").filter(|_| allowed).cloned())
    }

    /// Whether `frame` is a well-formed stop: Claude's interrupt, or a Codex
    /// interrupt of a thread and a turn that the script names.
    pub(super) fn allow(&self, frame: &Value) -> bool {
        let Some(script) = &self.0 else {
            return false;
        };
        if frame["method"] != "turn/interrupt" {
            return frame["type"] == "control_request"
                && frame["request_id"].as_str().is_some_and(|id| !id.is_empty())
                && frame["request"] == serde_json::json!({ "subtype": "interrupt" });
        }
        let params = &frame["params"];
        let (Some(thread), Some(turn)) = (params["threadId"].as_str(), params["turnId"].as_str())
        else {
            return false;
        };
        !frame["id"].is_null()
            && params.as_object().is_some_and(|params| params.len() == 2)
            && names(script, &|object| object.get("threadId").is_some_and(|id| id == thread))
            && names(script, &|object| {
                object.get("turnId").is_some_and(|id| id == turn)
                    || object.get("turn").is_some_and(|of| of["id"] == turn)
            })
    }
}

/// Whether any object of the script matches.
fn names(value: &Value, matches: &dyn Fn(&Map<String, Value>) -> bool) -> bool {
    match value {
        Value::Object(object) => {
            matches(object) || object.values().any(|value| names(value, matches))
        }
        Value::Array(values) => values.iter().any(|value| names(value, matches)),
        _ => false,
    }
}
