//! A selection with native tools.

use super::{Ask, Status, evaluate};
use crate::rules::evidence::RunOptIn;
use crate::rules::run_rules::{self, NativeTool, table};
use crate::rules::turn_limit;

const CORE_BIT: &str = "native_tools";

pub(super) fn status(
    ask: &Ask,
    name: &'static str,
    names: &[&str],
    tools: &[NativeTool],
) -> Status {
    let refused = |status: Status| Status { live_verified: Some(false), ..status };
    if names.contains(&turn_limit::FEATURE) {
        return refused(Status {
            remedy: Some(turn_limit::REMEDY.to_owned()),
            ..Status::closed(name, "limit_unsupported", table::STATUS_NATIVE_MAX_TURNS)
        });
    }
    if names.iter().any(|feature| table::RUN_USAGE_FEATURES.contains(feature)) {
        let text = table::STATUS_USAGE_COMBINATION;
        return refused(Status::closed(name, "unsupported_setting", text));
    }
    let (profile, keep) = route(ask, names);
    let provider = ask.facts.provider.name();
    selection(ask, name, names, (profile, keep), tools)
        .or_else(|| worker(ask, name, names, tools))
        .or_else(|| routes_reported(ask, name, profile, keep, tools))
        .map_or_else(
            || by_version(ask, name, (provider, profile, keep), tools),
            refused,
        )
}

/// (profile, retention) of the route the names take.
fn route<'a>(ask: &'a Ask, names: &[&str]) -> (&'a str, &'a str) {
    let has = |name| names.contains(&name);
    let profile = if has("user_cli") {
        "user_cli"
    } else if has("workspace_read") {
        "workspace_read"
    } else {
        &ask.query.permissions
    };
    let keep = if has("resume") {
        "resume"
    } else if has("persistent") {
        "persistent"
    } else {
        ask.retention()
    };
    (profile, keep)
}

/// What the native tool rules of `check` refuse.
fn selection(
    ask: &Ask,
    name: &'static str,
    names: &[&str],
    (profile, keep): (&str, &str),
    tools: &[NativeTool],
) -> Option<Status> {
    let provider = ask.facts.provider.name();
    let composed = RunOptIn::ALL.iter().any(|feature| names.contains(&feature.name()));
    let failure =
        run_rules::tool_failure(tools, provider, profile, keep, composed, Some(ask.platform))?;
    Some(Status {
        reason: failure.reason().map(str::to_owned),
        remedy: failure.remedy().map(str::to_owned),
        ..Status::closed(name, failure.code, failure.message.clone())
    })
}

/// Open unless a route needs a newer candidate.
fn by_version(
    ask: &Ask,
    name: &'static str,
    (provider, profile, keep): (&str, &str, &str),
    tools: &[NativeTool],
) -> Status {
    let rows: Vec<_> = tools
        .iter()
        .filter_map(|(tool, _)| {
            run_rules::native_tool_facts(tool, provider, ask.platform.name(), profile, keep)
        })
        .collect();
    let minimum = rows.iter().filter_map(|(floor, _)| *floor).max();
    let text = minimum.map(|[major, minor, patch]| format!("{major}.{minor}.{patch}"));
    if let Some(minimum) = minimum
        && ask.version().is_none_or(|version| version < minimum)
    {
        let message = table::STATUS_NATIVE_MINIMUM
            .replace("{label}", ask.label())
            .replace("{version}", text.as_deref().unwrap_or_default());
        return Status {
            minimum_version: text,
            reason: Some("capability_missing".to_owned()),
            remedy: Some(table::NATIVE_REMEDY.to_owned()),
            live_verified: Some(false),
            ..Status::closed(name, "unsupported_setting", message)
        };
    }
    open(ask, name, tools, text, rows.iter().all(|(_, verified)| *verified))
}

/// The core bits and the rules of the other features.
fn worker(ask: &Ask, name: &'static str, names: &[&str], tools: &[NativeTool]) -> Option<Status> {
    let images = tools.iter().any(|(tool, _)| *tool == super::IMAGE_GENERATION);
    if !ask.facts.has_core(CORE_BIT) || images && !ask.facts.has_core(super::IMAGE_GENERATION) {
        return Some(Status {
            reason: Some("worker".to_owned()),
            remedy: Some(table::NATIVE_WORKER.to_owned()),
            ..Status::closed(name, "core_error", table::NATIVE_WORKER)
        });
    }
    let names = if names.is_empty() { &["text"] } else { names };
    evaluate::refusal(ask, names).map(|(code, message)| Status::closed(name, &code, message))
}

fn routes_reported(
    ask: &Ask,
    name: &'static str,
    profile: &str,
    keep: &str,
    tools: &[NativeTool],
) -> Option<Status> {
    tools.iter().find_map(|(tool, _)| match ask.route(&format!("{profile}/{keep}/{tool}")) {
        None => {
            let text = table::STATUS_NATIVE_ROUTE_MISSING;
            Some(Status::closed(name, "core_error", text))
        }
        Some(problem) => problem
            .clone()
            .map(|problem| Status::closed(name, "unsupported_setting", problem)),
    })
}

fn open(
    ask: &Ask,
    name: &'static str,
    tools: &[NativeTool],
    minimum: Option<String>,
    live: bool,
) -> Status {
    let images = tools.iter().any(|(tool, _)| *tool == super::IMAGE_GENERATION);
    let image: &[&str] = if images {
        &["account", "effective_settings", "model_catalog", "image_quota"]
    } else {
        &[]
    };
    let mut deferred = ask.run_facts().map_or_else(Vec::new, |facts| facts.deferred.clone());
    deferred.extend(["effective_tools", "permissions", "mcp"].iter().chain(image).map(|&check| check.to_owned()));
    super::admission::unique(&mut deferred);
    Status {
        message: (!live).then(|| table::STATUS_NATIVE_PENDING.to_owned()),
        minimum_version: minimum,
        deferred_checks: deferred,
        live_verified: Some(live),
        ..Status::open(name)
    }
}
