//! The facts of the candidate that `list_providers` checked for runs or chats.

use super::{MAX_ITEMS, list, object, optional_member, optional_text, problems, text, texts};
use crate::install::compat::is_release_triplet;
use crate::providers::claude_session::app_tools::{MULTI_SERVER, SYSTEM_PROMPT};
use crate::rules::run_rules::table;
use serde_json::{Map, Value};

/// What the facts must agree with.
pub(super) struct Entry<'a> {
    pub(super) version: Option<&'a str>,
    pub(super) compatible: Option<bool>,
}

pub(crate) struct RunFacts {
    pub(crate) version: Option<String>,
    /// The (feature, permissions, retention) routes of this worker.
    pub(crate) evidence: Vec<[String; 3]>,
    pub(crate) deferred: Vec<String>,
    pub(crate) session: bool,
    pub(crate) route_checks: Vec<(String, Option<String>)>,
    pub(crate) probe_error: Option<(String, String)>,
    pub(crate) app: Vec<(&'static str, AppProfile)>,
}

/// What one part of the app_tools profile found.
#[derive(Clone)]
pub(crate) struct AppProfile {
    pub(crate) problem: Option<String>,
    pub(crate) minimum_version: Option<String>,
}

const APP_PARTS: [&str; 3] = ["app_tools", MULTI_SERVER, SYSTEM_PROMPT];
const SHARED: [&str; 12] = [
    "source", "version", "compatible", "problem", "evidence", "deferred", "route_checks",
    "probe_error", "app_tools", MULTI_SERVER, SYSTEM_PROMPT, "session",
];

/// The members both operations carry.
struct Common {
    version: Option<String>,
    deferred: Vec<String>,
    route_checks: Vec<(String, Option<String>)>,
    probe_error: Option<(String, String)>,
    app: Vec<(&'static str, AppProfile)>,
}

fn members<'a>(value: &'a Value, own: &[&str]) -> Option<&'a Map<String, Value>> {
    let allowed: Vec<&str> = SHARED.iter().chain(own).copied().collect();
    object(value, &allowed)
}

fn common(facts: &Map<String, Value>) -> Option<Common> {
    for name in ["source", "version", "compatible", "problem", "evidence", "deferred"] {
        facts.get(name)?;
    }
    facts.get("compatible")?.as_bool()?;
    optional_text(facts.get("problem")?)?;
    Some(Common {
        version: optional_text(facts.get("version")?)?,
        deferred: texts(facts.get("deferred")?)?,
        route_checks: facts.get("route_checks").map_or(Some(Vec::new()), problems)?,
        probe_error: match facts.get("probe_error") {
            None | Some(Value::Null) => None,
            Some(error) => Some(coded(error, table::ERROR_CODES)?),
        },
        app: app(facts)?,
    })
}

/// An error with a code of `codes`.
fn coded(value: &Value, codes: &[&str]) -> Option<(String, String)> {
    let error = object(value, &["code", "message", "reason", "tool", "remedy"])?;
    let code = text(error.get("code")?)?;
    for name in ["reason", "tool", "remedy"] {
        optional_member(error, name)?;
    }
    codes
        .contains(&code.as_str())
        .then_some((code, text(error.get("message")?)?))
}

fn app(facts: &Map<String, Value>) -> Option<Vec<(&'static str, AppProfile)>> {
    let mut found = Vec::new();
    for name in APP_PARTS {
        let Some(part) = facts.get(name).filter(|part| !part.is_null()) else {
            continue;
        };
        let part = object(part, &["problem", "minimum_version"])?;
        let problem = optional_text(part.get("problem")?)?;
        let minimum_version = optional_text(part.get("minimum_version")?)?;
        let versioned = minimum_version.as_deref().map(is_release_triplet);
        if versioned == Some(false) || versioned.is_none() && problem.is_none() {
            return None;
        }
        found.push((name, AppProfile { problem, minimum_version }));
    }
    Some(found)
}

pub(super) fn run(value: &Value, entry: &Entry) -> Option<RunFacts> {
    let facts = members(value, &["capabilities"])?;
    let shared = common(facts)?;
    if facts.get("source")?.as_str()? != "base"
        || shared.version.as_deref() != entry.version
        || Some(facts.get("compatible")?.as_bool()?) != entry.compatible
    {
        return None;
    }
    let evidence = list(facts.get("evidence")?, MAX_ITEMS)?
        .iter()
        .map(|row| <[String; 3]>::try_from(texts(row)?).ok())
        .collect::<Option<_>>()?;
    problems(facts.get("capabilities")?)?;
    Some(RunFacts {
        version: shared.version,
        evidence,
        deferred: shared.deferred,
        session: facts.get("session")?.as_bool()?,
        route_checks: shared.route_checks,
        probe_error: shared.probe_error,
        app: shared.app,
    })
}

/// Checked only: the status of chats is not answered yet.
pub(super) fn interactive(value: &Value, entry: &Entry) -> Option<()> {
    let facts = members(value, &["minimum_version", "ephemeral_error"])?;
    let shared = common(facts)?;
    let source = facts.get("source")?.as_str()?;
    if !matches!(source, "base" | "fallback")
        || source == "base" && shared.version.as_deref() != entry.version
        || !is_release_triplet(facts.get("minimum_version")?.as_str()?)
    {
        return None;
    }
    texts(facts.get("evidence")?)?;
    let error = facts.get("ephemeral_error")?;
    if !error.is_null() {
        coded(error, &["unsupported_setting"])?;
    }
    Some(())
}
