//! The default answers `list_providers` delivers with an inventory entry: every
//! question without selected features or native tools, answered from the facts
//! of the entry as the same fresh question would be.

use super::facts::Facts;
use super::{LegacyQuery, Query, RunQuery, answer};
use crate::rules::run_rules::table;
use crate::system::platform::Platform;
use serde_json::{Value, json};
use std::collections::HashMap;

const OPERATIONS: [&str; 2] = ["run", "interactive"];
const PERMISSIONS: [&str; 4] = ["prompt_only", "workspace_read", "user_cli", "app_tools"];
/// The profiles the form without an operation knows.
const LEGACY_PERMISSIONS: usize = 3;
/// (session, resume) a question may carry.
const RETENTIONS: [(Option<&str>, bool); 5] = [
    (None, false),
    (None, true),
    (Some("ephemeral"), false),
    (Some("persistent"), false),
    (Some("persistent"), true),
];

/// Add `status_answers` to each entry the core can read back. The entries of an
/// inventory are otherwise unchanged.
pub(crate) fn attach(
    entries: &mut [Value],
    core_features: &Value,
    requested: Option<&str>,
    platform: Platform,
) {
    let requested = requested.map(Value::from);
    for entry in entries {
        if let Some(facts) = Facts::read(entry, core_features, requested.as_ref()) {
            entry["status_answers"] = defaults(&facts, platform);
        }
    }
}

/// `queries` lists each `[key, answer numbers]`, `answers` each row once. A key
/// is `[operation, permissions, session, resume, approval_mode]`, null where
/// the question carries no such member.
fn defaults(facts: &Facts, platform: Platform) -> Value {
    let mut answers = Vec::new();
    let mut numbers = HashMap::new();
    let queries: Vec<Value> = questions()
        .map(|(key, query)| {
            // A question without native tools is never refused.
            let rows = answer(&query, facts, platform).unwrap_or_default();
            let rows: Vec<usize> = rows
                .iter()
                .map(|status| {
                    let row = status.to_json();
                    *numbers.entry(row.to_string()).or_insert_with(|| {
                        answers.push(row);
                        answers.len() - 1
                    })
                })
                .collect();
            json!([key, rows])
        })
        .collect();
    json!({"queries": queries, "answers": answers})
}

/// Every default question with its key.
fn questions() -> impl Iterator<Item = (Value, Query)> {
    let operations = OPERATIONS.into_iter().flat_map(|operation| {
        PERMISSIONS.into_iter().flat_map(move |permissions| {
            RETENTIONS.into_iter().flat_map(move |retention| {
                table::APPROVAL_MODES
                    .iter()
                    .filter_map(move |&mode| run(operation, permissions, retention, mode))
            })
        })
    });
    let legacy = PERMISSIONS
        .into_iter()
        .take(LEGACY_PERMISSIONS)
        .flat_map(|permissions| {
            RETENTIONS
                .into_iter()
                .filter_map(move |retention| legacy(permissions, retention))
        });
    let auth = (json!(["auth", null, null, null, null]), Query::Auth);
    operations.chain([auth]).chain(legacy)
}

fn run(
    operation: &str,
    permissions: &str,
    (session, resume): (Option<&str>, bool),
    mode: &str,
) -> Option<(Value, Query)> {
    let query = RunQuery::new(
        operation == "interactive",
        permissions.to_owned(),
        session.map(str::to_owned),
        resume,
        Vec::new(),
        mode.to_owned(),
        json!([]),
    )?;
    Some((json!([operation, permissions, session, resume, mode]), Query::Run(query)))
}

fn legacy(permissions: &str, (session, resume): (Option<&str>, bool)) -> Option<(Value, Query)> {
    let query = LegacyQuery::new(permissions.to_owned(), session, resume, Vec::new())?;
    Some((json!([null, permissions, session, resume, null]), Query::Legacy(query)))
}
