//! The facts of the candidate that `list_providers` checked for runs or chats.

use super::{
    MAX_CHECKS, MAX_CHECK_NAME, MAX_ROUTES, list, object, optional_member, optional_problem, optional_text,
    problem, problems, text, texts,
};
use crate::install::compat::{
    banner_release, configured_minimum, ephemeral_version_failure, is_provider_banner, release_triplet,
};
use crate::providers::{Provider, context};
use crate::rules::evidence::{self, RunOptIn};
use crate::rules::{run_rules, turn_limit, usage_headroom};
use crate::run::image_input;
use crate::providers::claude_session::app_tools::{MULTI_SERVER, SYSTEM_PROMPT};
use crate::rules::run_rules::table;
use serde_json::{Map, Value};

/// What the facts must agree with.
pub(super) struct Entry<'a> {
    pub(super) provider: Provider,
    pub(super) version: Option<&'a str>,
    pub(super) compatible: Option<bool>,
}

/// What both operations report about their candidate.
pub(crate) struct Candidate {
    pub(crate) version: Option<String>,
    pub(crate) deferred: Vec<String>,
    pub(crate) route_checks: Vec<(String, Option<String>)>,
    pub(crate) probe_error: Option<(String, String)>,
    pub(crate) app: Vec<(&'static str, AppProfile)>,
}

pub(crate) struct RunFacts {
    pub(crate) candidate: Candidate,
    /// The (feature, permissions, retention) routes of this worker.
    pub(crate) evidence: Vec<[String; 3]>,
    pub(crate) session: bool,
}

pub(crate) struct ChatFacts {
    pub(crate) candidate: Candidate,
    /// The interactive cells of this worker.
    pub(crate) evidence: Vec<String>,
    pub(crate) compatible: bool,
    pub(crate) problem: Option<String>,
    pub(crate) minimum_version: String,
    pub(crate) ephemeral_error: Option<(String, String)>,
}

/// What one part of the app_tools profile found.
#[derive(Clone)]
pub(crate) struct AppProfile {
    pub(crate) problem: Option<String>,
    pub(crate) minimum_version: Option<String>,
}

pub(crate) const APP_PARTS: [&str; 3] = ["app_tools", MULTI_SERVER, SYSTEM_PROMPT];
const SHARED: [&str; 12] = [
    "source", "version", "compatible", "problem", "evidence", "deferred", "route_checks",
    "probe_error", "app_tools", MULTI_SERVER, SYSTEM_PROMPT, "session",
];

fn members<'a>(value: &'a Value, own: &[&str]) -> Option<&'a Map<String, Value>> {
    let allowed: Vec<&str> = SHARED.iter().chain(own).copied().collect();
    object(value, &allowed)
}

fn common(facts: &Map<String, Value>) -> Option<Candidate> {
    for name in ["source", "version", "compatible", "problem", "evidence", "deferred"] {
        facts.get(name)?;
    }
    facts.get("compatible")?.as_bool()?;
    optional_problem(facts.get("problem")?)?;
    Some(Candidate {
        version: optional_text(facts.get("version")?)?,
        deferred: deferred(facts.get("deferred")?)?,
        route_checks: facts.get("route_checks").map_or(Some(Vec::new()), |routes| problems(routes, known_route))?,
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
        .then_some((code, problem(error.get("message")?)?))
}

fn app(facts: &Map<String, Value>) -> Option<Vec<(&'static str, AppProfile)>> {
    let mut found = Vec::new();
    for name in APP_PARTS {
        let Some(part) = facts.get(name).filter(|part| !part.is_null()) else {
            continue;
        };
        let part = object(part, &["problem", "minimum_version"])?;
        let problem = optional_problem(part.get("problem")?)?;
        let minimum_version = optional_text(part.get("minimum_version")?)?;
        let versioned = minimum_version.as_deref().map(|version| release_triplet(version).is_some());
        if versioned == Some(false) || versioned.is_none() && problem.is_none() {
            return None;
        }
        found.push((name, AppProfile { problem, minimum_version }));
    }
    Some(found)
}

/// What a core cannot send: the other provider's banner, or a configured route
/// that is fine below the version a configured run requires. A compatible CLI
/// can go without a version, which then contradicts nothing.
fn real_candidate(entry: &Entry, shared: &Candidate) -> Option<()> {
    let provider = entry.provider;
    let Some(version) = entry.version else {
        return Some(());
    };
    is_provider_banner(provider, version).then_some(())?;
    let configured = shared
        .route_checks
        .iter()
        .any(|(route, problem)| route.starts_with("user_cli/") && problem.is_none());
    (!configured || banner_release(provider, version) >= Some(configured_minimum(provider)))
        .then_some(())
}

/// Deferred checks are not registered anywhere; only their shape is closed.
fn deferred(value: &Value) -> Option<Vec<String>> {
    let names = texts(value)?;
    let shaped = |name: &String| {
        name.len() <= MAX_CHECK_NAME
            && name.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    };
    (names.len() <= MAX_CHECKS && names.iter().all(shaped)).then_some(names)
}

const RETENTIONS: [&str; 3] = ["ephemeral", "persistent", "resume"];

/// `permissions/retention`, alone or with one addition a core checks.
fn known_route(key: &str) -> bool {
    let mut parts = key.split('/');
    let known = |part: Option<&str>, names: &[&str]| part.is_some_and(|part| names.contains(&part));
    parts.next().is_some_and(|part| run_rules::permissions().any(|name| name == part))
        && known(parts.next(), &RETENTIONS)
        && parts.next().is_none_or(|option| {
            [turn_limit::FEATURE, usage_headroom::FEATURE, image_input::FEATURE, context::WINDOW].contains(&option)
                || table::NATIVE_TOOLS.iter().any(|(tool, _)| *tool == option)
                || RunOptIn::ALL.iter().any(|opt_in| opt_in.name() == option)
        })
        && parts.next().is_none()
}

/// (feature, permissions, retention) of registered names.
fn known_row([feature, permissions, retention]: &[String; 3]) -> bool {
    (feature == "run_user_cli" || table::DISCOVERY_FEATURES.contains(&feature.as_str()))
        && run_rules::permissions().any(|name| name == permissions)
        && RETENTIONS.contains(&retention.as_str())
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
    let evidence = list(facts.get("evidence")?, MAX_ROUTES)?
        .iter()
        .map(|row| <[String; 3]>::try_from(texts(row)?).ok().filter(known_row))
        .collect::<Option<_>>()?;
    problems(facts.get("capabilities")?, |name| table::DISCOVERY_FEATURES.contains(&name))?;
    real_candidate(entry, &shared)?;
    Some(RunFacts {
        candidate: shared,
        evidence,
        session: facts.get("session")?.as_bool()?,
    })
}

pub(super) fn interactive(value: &Value, entry: &Entry) -> Option<ChatFacts> {
    let facts = members(value, &["minimum_version", "ephemeral_error"])?;
    let shared = common(facts)?;
    let source = facts.get("source")?.as_str()?;
    if !matches!(source, "base" | "fallback")
        || source == "base" && shared.version.as_deref() != entry.version
    {
        return None;
    }
    // A chat's candidate can be another one, but never another provider's.
    let banner = |version: &str| is_provider_banner(entry.provider, version);
    if !shared.version.as_deref().is_none_or(banner) {
        return None;
    }
    let minimum_version = text(facts.get("minimum_version")?)?;
    release_triplet(&minimum_version)?;
    let evidence = texts(facts.get("evidence")?)?;
    if !evidence.iter().all(|name| evidence::known_interactive_evidence(name)) {
        return None;
    }
    let error = facts.get("ephemeral_error")?;
    let ephemeral_error = if error.is_null() {
        None
    } else {
        Some(coded(error, &["unsupported_setting"])?)
    };
    // A core writes the route checks together with the refusal of an old version.
    let opened = shared
        .route_checks
        .iter()
        .any(|(route, problem)| route == "user_cli/ephemeral" && problem.is_none());
    let below = |version: &str| ephemeral_version_failure(entry.provider, version.as_bytes()).is_some();
    if opened && ephemeral_error.is_none() && shared.version.as_deref().is_some_and(below) {
        return None;
    }
    Some(ChatFacts {
        evidence,
        compatible: facts.get("compatible")?.as_bool()?,
        problem: optional_problem(facts.get("problem")?)?,
        minimum_version,
        ephemeral_error,
        candidate: shared,
    })
}
