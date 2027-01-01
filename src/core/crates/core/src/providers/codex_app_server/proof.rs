//! What a route with a held prompt has Codex report about an opened thread:
//! the pinned features and settings, the MCP servers and later setting changes.

use super::held::Call;
use crate::base::failure::Failure;
use crate::rules::local_only::refused;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

const MAX_STATUS_PAGES: usize = 20;

/// No requirement at all: any one could loosen or change what was proven.
/// `function` names what is refused.
pub(crate) fn no_requirements(reply: &Value, function: &str) -> Result<(), Failure> {
    let managed = "Codex reports managed requirements, which the mode does not accept";
    match reply.get("requirements") {
        Some(Value::Null) => Ok(()),
        Some(Value::Object(set)) if set.values().all(Value::is_null) => Ok(()),
        Some(Value::Object(_)) => Err(refused(function, managed).contradicting()),
        _ => Err(refused(function, "Codex did not report its managed requirements")),
    }
}

/// The pinned features, taken from the launch itself, so that both cannot
/// drift apart.
pub(super) fn pinned_features(settings: &[String]) -> BTreeMap<String, bool> {
    settings.iter()
        .filter_map(|setting| setting.strip_prefix("features.")?.split_once('='))
        .map(|(name, value)| (name.to_owned(), value == "true"))
        .collect()
}

/// Settings that `config/read` has to echo, taken from the launch like the
/// features. It does not report `log_dir`, and `projects` only holds the trust
/// of the private folder.
pub(super) fn expected_config(settings: &[String]) -> Vec<(String, Value)> {
    settings.iter()
        .filter_map(|setting| setting.split_once('='))
        .filter(|(key, _)| !key.starts_with("features.") && !matches!(*key, "log_dir" | "projects"))
        .map(|(key, value)| (key.to_owned(), toml_literal(value)))
        .collect()
}

/// Whether the effective configuration has every expected value.
pub(super) fn echoes(config: &Value, expected: &[(String, Value)]) -> bool {
    expected.iter().all(|(key, value)| setting(config, key) == Some(value))
}

/// Whether the effective configuration reports every expected setting at all.
pub(super) fn reported(config: &Value, expected: &[(String, Value)]) -> bool {
    expected.iter().all(|(key, _)| setting(config, key).is_some())
}

fn setting<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    key.split('.').try_fold(config, |table, part| table.get(part))
}

/// A value as the launch writes it: a literal string, or JSON.
fn toml_literal(value: &str) -> Value {
    match value.strip_prefix('\'').and_then(|rest| rest.strip_suffix('\'')) {
        Some(text) => json!(text),
        None => serde_json::from_str(value).unwrap_or_else(|_| json!(value)),
    }
}

/// The MCP servers of the configuration, or None if it is invalid.
pub(super) fn server_names(config: &Value) -> Option<Vec<String>> {
    match &config["mcp_servers"] {
        Value::Null => Some(Vec::new()),
        Value::Object(servers) => Some(servers.keys().cloned().collect()),
        _ => None,
    }
}

/// Switch the configured servers off in the thread's own configuration.
/// Nested objects, never dotted keys, and nothing that replaces a whole table
/// of the launch.
pub(super) fn switch_off_servers(params: &mut Value, names: &[String]) {
    if !names.is_empty() {
        params["config"]["mcp_servers"] = Value::Object(names.iter()
            .map(|name| (name.clone(), json!({"enabled":false})))
            .collect::<Map<_, _>>());
    }
}

/// The pages of `mcpServerStatus/list`, on which every server has to be
/// disabled.
#[derive(Default)]
pub(super) struct Servers {
    cursors: HashSet<String>,
    listed: HashSet<(String, Option<String>)>,
}

impl Servers {
    pub(super) fn call(thread: &str, cursor: Option<&str>) -> Call {
        Call("mcpServerStatus/list", json!({
            "threadId":thread, "detail":"toolsAndAuthOnly", "cursor":cursor,
        }))
    }

    /// One page: Some(next) while more follow, Some(None) after the last one,
    /// None if a server is not confirmed as disabled.
    pub(super) fn page(&mut self, result: &Value, names: &[String]) -> Option<Option<String>> {
        for row in result["data"].as_array()? {
            let environment = match row.get("environmentId") {
                None | Some(Value::Null) => None,
                Some(id) => Some(id.as_str()?.to_owned()),
            };
            let name = row["name"].as_str()?.to_owned();
            if row["runtimeStatus"] != "disabled" || !self.listed.insert((name, environment)) {
                return None;
            }
        }
        match result.get("nextCursor")? {
            Value::Null => {
                // A configured server that no page names was not confirmed.
                names.iter()
                    .all(|name| self.listed.iter().any(|(listed, _)| listed == name))
                    .then_some(None)
            }
            // Every page but the last one was counted when its cursor arrived.
            Value::String(next) => (self.cursors.len() + 1 < MAX_STATUS_PAGES
                && self.cursors.insert(next.clone()))
                .then(|| Some(next.clone())),
            _ => None,
        }
    }
}

/// A settings notice may only repeat what was asked for. Codex always sends
/// the approval policy, sandbox and model. It may omit the experimental
/// environments and the effort, and add other fields.
pub(super) fn same_settings(settings: &Value, asked: &Value) -> bool {
    let sandbox = &settings["sandboxPolicy"];
    let optional = [
        ("environments", json!([])),
        ("effort", asked["config"]["model_reasoning_effort"].clone()),
    ];
    settings["approvalPolicy"] == "never"
        // A thread that will get no prompt asks for no model and no effort.
        && (asked["model"].is_null() || settings["model"] == asked["model"])
        && settings["modelProvider"] == "openai"
        && sandbox["type"] == "readOnly"
        && matches!(sandbox.get("networkAccess"), None | Some(Value::Bool(false)))
        && optional.iter()
            .all(|(key, value)| value.is_null() || settings[*key].is_null() || &settings[*key] == value)
}
