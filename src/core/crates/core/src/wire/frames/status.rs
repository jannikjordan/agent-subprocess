//! The `feature_status` request and its `status` answer.

use super::Inbound;
use crate::providers::{Shape, parse_object};
use crate::rules::run_rules::table;
use crate::rules::status::facts::Facts;
use crate::rules::status::{Query, RunQuery, answer};
use crate::system::platform::{self, Platform};
use crate::wire::fields::is_wire_id;
use serde_json::{Map, Value, json};

const MEMBERS: [&str; 6] = ["type", "id", "query", "facts", "core_features", "requested_operation"];
const RUN_QUERY: [&str; 7] = [
    "operation", "permissions", "session", "resume", "selected", "approval_mode", "native_tools",
];

/// A validated `feature_status` frame.
#[derive(Debug)]
pub struct StatusFrame {
    id: String,
    query: Query,
    facts: Facts,
    /// The host's. Tests ask the other systems too.
    pub(crate) platform: Platform,
}

impl StatusFrame {
    /// The `status` frame that answers this one: the tuple, or the refusal of
    /// native tools no request can name.
    pub(crate) fn answer(&self) -> Value {
        let (refusal, features) = match answer(&self.query, &self.facts, self.platform) {
            Ok(features) => (None, features),
            Err(refusal) => (Some(refusal.to_json()), Vec::new()),
        };
        json!({
            "type": "status",
            "id": self.id,
            "refusal": refusal,
            "features": features.iter().map(|status| status.to_json()).collect::<Vec<_>>(),
        })
    }
}

/// Nothing is passed over: an unknown member or value, or a repeated key,
/// makes the whole frame invalid.
pub(super) fn parse_status_frame(text: &str) -> Inbound {
    read(text).map_or(Inbound::Invalid, Inbound::Status)
}

fn read(text: &str) -> Option<StatusFrame> {
    let frame = parse_object(text, &Shape::Unique)?;
    if !frame.keys().all(|name| MEMBERS.contains(&name.as_str())) {
        return None;
    }
    let id = frame.get("id")?.as_str().filter(|id| is_wire_id(id))?.to_owned();
    let facts = Facts::read(
        frame.get("facts")?,
        frame.get("core_features")?,
        frame.get("requested_operation"),
    )?;
    Some(StatusFrame {
        id,
        query: query(frame.get("query")?.as_object()?)?,
        facts,
        platform: platform::current()?,
    })
}

fn query(query: &Map<String, Value>) -> Option<Query> {
    let known = |allowed: &[&str]| query.keys().all(|name| allowed.contains(&name.as_str()));
    match query.get("operation")?.as_str()? {
        "auth" => known(&["operation"]).then_some(Query::Auth),
        "run" if known(&RUN_QUERY) => run_query(query).map(Query::Run),
        _ => None,
    }
}

/// The text of a member where it is one of `allowed`.
fn one_of(value: &Value, allowed: &[&str]) -> Option<String> {
    value.as_str().filter(|value| allowed.contains(value)).map(str::to_owned)
}

fn run_query(query: &Map<String, Value>) -> Option<RunQuery> {
    let permissions = one_of(
        query.get("permissions")?,
        &["prompt_only", "workspace_read", "user_cli", "app_tools"],
    )?;
    let session = match query.get("session")? {
        Value::Null => "ephemeral".to_owned(),
        value => one_of(value, &["ephemeral", "persistent"])?,
    };
    let resume = query.get("resume")?.as_bool()?;
    if resume && session != "persistent" {
        return None;
    }
    let selected = query
        .get("selected")?
        .as_array()
        .filter(|names| names.len() <= table::DISCOVERY_FEATURES.len())?
        .iter()
        .map(|name| table::DISCOVERY_FEATURES.iter().copied().find(|known| name == known))
        .collect::<Option<_>>()?;
    Some(RunQuery {
        permissions,
        session,
        resume,
        selected,
        approval_mode: one_of(query.get("approval_mode")?, table::APPROVAL_MODES)?,
        native_tools: query.get("native_tools")?.clone(),
    })
}
