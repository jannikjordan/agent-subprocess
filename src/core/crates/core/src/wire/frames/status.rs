//! The `feature_status` request and its `status` answer.

use super::Inbound;
use crate::base::failure::Failure;
use crate::providers::{Shape, parse_object};
use crate::rules::run_rules::{self, table};
use crate::rules::status::facts::Facts;
use crate::rules::evidence::RunOptIn;
use crate::rules::status::local::close;
use crate::rules::status::{LegacyQuery, Query, RunQuery, answer, profiles};
use crate::system::platform::{self, Platform};
use crate::system::policy::LocalOnly;
use crate::wire::fields::is_wire_id;
use serde_json::{Map, Value, json};

const MEMBERS: [&str; 8] = [
    "type", "id", "query", "facts", "core_features", "requested_operation",
    // Read by the stdin reader.
    "local_only", "require_local_only",
];
const LEGACY_QUERY: [&str; 5] = ["operation", "permissions", "session", "resume", "selected"];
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
    #[cfg(test)]
    pub(crate) fn answer(&self) -> Value {
        self.answer_under(&Ok(LocalOnly::Off))
    }

    /// As [`Self::answer`], for a question admitted under `local`.
    pub(crate) fn answer_under(&self, local: &Result<LocalOnly, Failure>) -> Value {
        let (refusal, features) = match answer(&self.query, &self.facts, self.platform) {
            Ok(mut features) => {
                close(&mut features, &self.query, self.facts.provider, local);
                (None, features)
            }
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
    match query.get("operation")? {
        Value::Null if known(&LEGACY_QUERY) => legacy_query(query).map(Query::Legacy),
        Value::String(operation) => match operation.as_str() {
            "auth" => known(&["operation"]).then_some(Query::Auth),
            "run" | "interactive" if known(&RUN_QUERY) => {
                run_query(query, operation == "interactive").map(Query::Run)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The text of a member where it is one of `allowed`.
fn one_of(value: &Value, allowed: &[&str]) -> Option<String> {
    value.as_str().filter(|value| allowed.contains(value)).map(str::to_owned)
}

/// The session as written, and whether it resumes.
fn retention(query: &Map<String, Value>) -> Option<(Option<String>, bool)> {
    let session = match query.get("session")? {
        Value::Null => None,
        value => Some(one_of(value, &["ephemeral", "persistent"])?),
    };
    Some((session, query.get("resume")?.as_bool()?))
}

/// The selected names, each one of `registry`. A repeat says nothing new; the
/// first place a name takes is kept.
fn selected(value: &Value, registry: &[&'static str]) -> Option<Vec<&'static str>> {
    let mut found = Vec::new();
    for name in value.as_array()? {
        let known = registry.iter().copied().find(|known| name == known)?;
        if !found.contains(&known) {
            found.push(known);
        }
    }
    Some(found)
}

fn legacy_query(query: &Map<String, Value>) -> Option<LegacyQuery> {
    let known: Vec<&str> = run_rules::permissions().collect();
    let permissions = one_of(query.get("permissions")?, &known)?;
    let (session, resume) = retention(query)?;
    let selected = selected(query.get("selected")?, &RunOptIn::ALL.map(RunOptIn::name))?;
    LegacyQuery::new(permissions, session.as_deref(), resume, selected)
}

fn run_query(query: &Map<String, Value>, chat: bool) -> Option<RunQuery> {
    let permissions = one_of(query.get("permissions")?, &profiles())?;
    let (session, resume) = retention(query)?;
    RunQuery::new(
        chat,
        permissions,
        session,
        resume,
        selected(query.get("selected")?, table::DISCOVERY_FEATURES)?,
        one_of(query.get("approval_mode")?, table::APPROVAL_MODES)?,
        query.get("native_tools")?.clone(),
    )
}
