//! Whether a selection of features is open: the selection rules `check` uses,
//! then what the worker and candidate reported.

use super::{Ask, RunFacts};
use crate::providers::Provider;
use crate::rules::evidence::{self, RunOptIn};
use crate::rules::run_rules::{self, table};
use crate::rules::shape::Shape;
use crate::rules::turn_limit;
use crate::run::run_usage::{RUN_USAGE, TURN_USAGE};
use crate::session::approval::check_policy;

/// (code, message)
pub(super) type Closed = (String, String);

/// Features only a chat has. The last one does not shape a configured run.
const INTERACTIVE_FEATURES: [&str; 11] = [
    "interactive", "ask", "accept_edits", "plan", "auto_review", "full_access", "interrupt",
    "set_mode", "set_title", "usage", "approval_forwarding",
];
const POLICIES: [&str; 2] = ["auto_approve", "auto_deny"];

/// What the selected names make of the query.
struct Selected<'a> {
    names: &'a [&'a str],
    profile: &'a str,
    keep: &'a str,
    /// The run features among the names, in table order.
    features: Vec<&'static str>,
    usage: Vec<&'static str>,
    limit: bool,
}

impl<'a> Selected<'a> {
    fn new(ask: &'a Ask, names: &'a [&'a str]) -> Self {
        let has = |name: &str| names.contains(&name);
        let permissions = ask.query.permissions.as_str();
        Self {
            names,
            profile: if permissions == "user_cli" || has("user_cli") {
                "user_cli"
            } else if has("workspace_read") {
                "workspace_read"
            } else {
                permissions
            },
            keep: if has("resume") {
                "resume"
            } else if has("persistent") {
                "persistent"
            } else {
                ask.retention()
            },
            features: RunOptIn::ALL.map(RunOptIn::name).into_iter().filter(|name| has(name)).collect(),
            usage: table::RUN_USAGE_FEATURES.iter().copied().filter(|name| has(name)).collect(),
            limit: has(turn_limit::FEATURE),
        }
    }

    fn has(&self, name: &str) -> bool {
        self.names.contains(&name)
    }

    fn any(&self, names: &[&str]) -> bool {
        names.iter().any(|name| self.has(name))
    }

    fn evidence(&self, facts: &RunFacts, feature: &str) -> bool {
        listed(facts, feature, self.profile, self.keep)
    }
}

fn listed(facts: &RunFacts, feature: &str, profile: &str, keep: &str) -> bool {
    facts.evidence.iter().any(|row| *row == [feature, profile, keep].map(str::to_owned))
}

fn closed(code: &str, message: impl Into<String>) -> Closed {
    (code.to_owned(), message.into())
}

fn unsupported(message: impl Into<String>) -> Closed {
    closed("unsupported_setting", message)
}

/// The first rule that closes these names.
pub(super) fn refusal(ask: &Ask, names: &[&str]) -> Option<Closed> {
    let selected = Selected::new(ask, names);
    closed_by(ask, &selected).err()
}

fn closed_by(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    turn_limit(ask, selected)?;
    model_families(ask, selected)?;
    run_selection(ask, selected)?;
    opt_ins(ask, selected)?;
    worker(ask, selected)?;
    candidate(ask, selected)
}

fn turn_limit(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    if !selected.limit {
        return Ok(());
    }
    let shape = Shape {
        provider: Some(ask.facts.provider),
        permissions: selected.profile,
        persistent: selected.keep == "persistent",
        resume: selected.keep == "resume",
        output_schema: selected.features.contains(&evidence::OUTPUT_SCHEMA),
        reports: selected.features.contains(&evidence::REPORTS),
        answer_deltas: selected.features.contains(&evidence::ANSWER_DELTAS),
        approval_policy: selected.any(&POLICIES),
        native_tools: !ask.tools.is_empty(),
        ..Shape::default()
    };
    let listed = ask.run_facts().is_some_and(|facts| selected.evidence(facts, turn_limit::FEATURE));
    if !shape.turn_limit_open(ask.platform) || !listed {
        return Err(closed("limit_unsupported", turn_limit::REMEDY));
    }
    if !ask.facts.has_core(turn_limit::FEATURE) {
        return Err(closed("limit_unsupported", table::STATUS_TURN_UPGRADE));
    }
    Ok(())
}

fn model_families(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    let name = crate::rules::model_catalog::ALIASES;
    if !selected.has(name)
        || ask.facts.provider == Provider::Codex
            && selected.profile == "user_cli"
            && selected.keep == "ephemeral"
            && ask.facts.has_core(name)
            && ask.facts.features.iter().any(|feature| feature == name)
    {
        return Ok(());
    }
    Err(closed("model_catalog_unavailable", table::STATUS_ALIAS_ROUTE))
}

/// The rules of a run's shape: usage, approval policies, the run-mode table and
/// the configured route.
fn run_selection(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    if !selected.usage.is_empty()
        && (!selected.features.is_empty()
            || selected.limit
            || !ask.tools.is_empty()
            || ask.query.approval_mode != "ask"
            || selected.any(&POLICIES))
    {
        return Err(unsupported(table::STATUS_USAGE_COMBINATION));
    }
    for policy in selected.names.iter().filter(|name| POLICIES.contains(name)) {
        check_policy(
            Some(ask.platform),
            Some(&serde_json::Value::from(*policy)),
            "run",
            ask.facts.provider.name(),
            "ask",
            selected.keep,
        )
        .map_err(|failure| (failure.code.to_owned(), failure.message))?;
        if selected.profile != "user_cli" {
            return Err(unsupported(table::CONFIGURED_POLICY_ROUTE));
        }
    }
    run_mode(ask, selected)?;
    profile(ask, selected)
}

fn run_mode(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    if selected.features.is_empty() {
        return Ok(());
    }
    let mode = run_rules::RunMode {
        provider: ask.facts.provider.name(),
        os: ask.platform.name(),
        permissions: selected.profile,
        retention: selected.keep,
        features: &selected.features,
    };
    match evidence::run_feature_refusal(mode, ask.facts.provider, ask.platform, None) {
        Some(failure) => Err((failure.code.to_owned(), failure.message)),
        None => Ok(()),
    }
}

fn profile(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    if selected.profile == "user_cli" {
        if selected.keep != "ephemeral"
            || selected.has("workspace_read")
            || selected.any(&INTERACTIVE_FEATURES[..10])
        {
            return Err(unsupported(table::CONFIGURED_SHAPE));
        }
        if !evidence::configured(ask.facts.provider, ask.platform) {
            return Err(unsupported(table::CONFIGURED_UNAVAILABLE));
        }
    }
    if selected.profile == "workspace_read" && ask.platform.name() != "darwin" {
        return Err(unsupported(table::STATUS_WORKSPACE_READ_OS));
    }
    if selected.profile != "user_cli"
        && (selected.any(&INTERACTIVE_FEATURES) || selected.any(&POLICIES))
    {
        return Err(unsupported(table::STATUS_CHAT_FEATURE));
    }
    Ok(())
}

/// Opt-ins a run has no route for, or whose core bit is missing.
fn opt_ins(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    if selected.has(TURN_USAGE) {
        return Err(if ask.facts.has_core(TURN_USAGE) {
            unsupported(table::STATUS_TURN_USAGE_UNVERIFIED)
        } else {
            closed("core_error", table::STATUS_TURN_USAGE_UPGRADE)
        });
    }
    if selected.any(&POLICIES) && !ask.facts.has_core("approval_policy") {
        return Err(closed("core_error", table::STATUS_POLICY_UPGRADE));
    }
    Ok(())
}

/// The message naming the worker bit a selection needs.
fn needs(ask: &Ask, feature: &str, bit: &str) -> Closed {
    let text = table::STATUS_WORKER_BIT
        .replace("{label}", ask.label())
        .replace("{feature}", feature)
        .replace("{bit}", bit);
    closed("core_error", text)
}

/// The feature bits the core must have listed.
fn worker(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    let mut bits = selected.features.clone();
    if !selected.usage.is_empty() {
        bits.push(RUN_USAGE);
    }
    if selected.profile == "user_cli" {
        bits.push("run_user_cli");
    }
    if selected.keep != "ephemeral" {
        bits.push(evidence::SESSION);
    }
    let last = selected.names.last().copied().unwrap_or_default();
    match bits.iter().find(|bit| !ask.facts.has_core(bit)) {
        Some(bit) => Err(needs(ask, last, bit)),
        None => Ok(()),
    }
}

/// What the inventory found about the candidate.
fn candidate(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    let Some(facts) = ask.run_facts() else {
        return Err(not_probed(ask));
    };
    if let Some(error) = &facts.probe_error {
        return Err(error.clone());
    }
    if selected.profile == "user_cli" && !listed(facts, "run_user_cli", "user_cli", "ephemeral") {
        return Err(unsupported(table::CONFIGURED_UNAVAILABLE));
    }
    let missing: Vec<&str> = selected
        .features
        .iter()
        .chain(&selected.usage)
        .copied()
        .filter(|feature| !selected.evidence(facts, feature))
        .collect();
    if !missing.is_empty() {
        let text = table::STATUS_MISSING_EVIDENCE
            .replace("{features}", &missing.join(" and "))
            .replace("{label}", ask.label())
            .replace("{profile}", selected.profile)
            .replace("{keep}", selected.keep);
        return Err(unsupported(text));
    }
    if selected.keep != "ephemeral" && !facts.session {
        return Err(unsupported(table::STATUS_SESSION_UNVERIFIED));
    }
    if !ask.facts.executable {
        let text = table::STATUS_CLI_MISSING.replace("{label}", ask.label());
        return Err(closed("cli_missing", text));
    }
    routes(ask, selected)
}

fn not_probed(ask: &Ask) -> Closed {
    if ask.facts.requested.as_deref() == Some("run") {
        return needs(ask, "run", "feature_checks");
    }
    let text = table::STATUS_NOT_PROBED
        .replace("{label}", ask.label())
        .replace("{operation}", "run");
    unsupported(text)
}

/// The launch switches the candidate declares for the route and each option.
fn routes(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    let key = format!("{}/{}", selected.profile, selected.keep);
    let last = selected.names.last().copied().unwrap_or_default();
    let unreported = || needs(ask, last, "feature_checks");
    let problem = ask.route(&key).ok_or_else(unreported)?;
    if let Some(problem) = problem {
        return Err(unsupported(problem.clone()));
    }
    let limit = selected.limit.then_some(turn_limit::FEATURE);
    for option in selected.features.iter().copied().chain(limit) {
        let problem = ask.route(&format!("{key}/{option}")).ok_or_else(unreported)?;
        if let Some(problem) = problem {
            let limit = option == turn_limit::FEATURE;
            let code = if limit { "limit_unsupported" } else { "unsupported_setting" };
            return Err(closed(code, problem.clone()));
        }
    }
    Ok(())
}
