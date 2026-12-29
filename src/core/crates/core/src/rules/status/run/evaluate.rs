//! Whether a selection of features is open: the selection rules `check` uses,
//! then what the worker and candidate reported.

use super::{Ask, RunFacts, chat, model};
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
pub(super) struct Selected<'a> {
    pub(super) names: &'a [&'a str],
    pub(super) profile: &'a str,
    pub(super) keep: &'a str,
    /// The run features among the names, in table order.
    pub(super) features: Vec<&'static str>,
    pub(super) usage: Vec<&'static str>,
    limit: bool,
}

impl<'a> Selected<'a> {
    pub(super) fn new(ask: &'a Ask, names: &'a [&'a str]) -> Self {
        let has = |name: &str| names.contains(&name);
        let (profile, keep) = ask.route_of(names);
        Self {
            names,
            // A configured query stays configured whatever else is selected.
            profile: if ask.query.permissions == "user_cli" { "user_cli" } else { profile },
            keep,
            features: RunOptIn::ALL.map(RunOptIn::name).into_iter().filter(|name| has(name)).collect(),
            usage: table::RUN_USAGE_FEATURES.iter().copied().filter(|name| has(name)).collect(),
            limit: has(turn_limit::FEATURE),
        }
    }

    pub(super) fn has(&self, name: &str) -> bool {
        self.names.contains(&name)
    }

    fn any(&self, names: &[&str]) -> bool {
        names.iter().any(|name| self.has(name))
    }

    /// The approval policies among the names, in the order written.
    pub(super) fn policies(&self) -> impl Iterator<Item = &'a str> {
        self.names.iter().copied().filter(|name| POLICIES.contains(name))
    }

    fn evidence(&self, facts: &RunFacts, feature: &str) -> bool {
        listed(facts, feature, self.profile, self.keep)
    }
}

fn listed(facts: &RunFacts, feature: &str, profile: &str, keep: &str) -> bool {
    facts.evidence.iter().any(|row| *row == [feature, profile, keep].map(str::to_owned))
}

pub(super) fn closed(code: &str, message: impl Into<String>) -> Closed {
    (code.to_owned(), message.into())
}

pub(super) fn unsupported(message: impl Into<String>) -> Closed {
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
    if ask.query.chat {
        chat::selection(ask, selected)?;
    } else {
        run_selection(ask, selected)?;
    }
    opt_ins(ask, selected)?;
    worker(ask, selected)?;
    candidate(ask, selected)
}

fn turn_limit(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    if !selected.limit {
        return Ok(());
    }
    if ask.query.chat {
        return Err(closed("limit_unsupported", turn_limit::REMEDY));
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
    let open = || {
        model::alias_shape(ask, selected)
            && if ask.query.chat {
                ask.facts.has_core(crate::rules::model_catalog::CHAT_NAMES)
            } else {
                ask.facts.has_core(name)
                    && ask.facts.features.iter().any(|feature| feature == name)
            }
    };
    if !selected.has(name) || open() {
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
    for policy in selected.policies() {
        policy_route(ask, policy, "ask", selected.keep)?;
        if selected.profile != "user_cli" {
            return Err(unsupported(table::CONFIGURED_POLICY_ROUTE));
        }
    }
    run_mode(ask, selected)?;
    profile(ask, selected)
}

/// What the approval policy rules refuse on the route of the operation.
pub(super) fn policy_route(ask: &Ask, policy: &str, mode: &str, keep: &str) -> Result<(), Closed> {
    check_policy(
        Some(ask.platform),
        Some(&serde_json::Value::from(policy)),
        ask.operation(),
        ask.facts.provider.name(),
        mode,
        keep,
    )
    .map(drop)
    .map_err(|failure| (failure.code.to_owned(), failure.message))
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
    workspace_read_os(ask, selected.profile)?;
    if selected.profile != "user_cli"
        && (selected.any(&INTERACTIVE_FEATURES) || selected.any(&POLICIES))
    {
        return Err(unsupported(table::STATUS_CHAT_FEATURE));
    }
    Ok(())
}

pub(super) fn workspace_read_os(ask: &Ask, profile: &str) -> Result<(), Closed> {
    if profile == "workspace_read" && ask.platform.name() != "darwin" {
        return Err(unsupported(table::STATUS_WORKSPACE_READ_OS));
    }
    Ok(())
}

/// Opt-ins an operation has no route for, or whose core bit is missing.
fn opt_ins(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    if selected.has(TURN_USAGE) {
        if !ask.facts.has_core(TURN_USAGE) {
            return Err(closed("core_error", table::STATUS_TURN_USAGE_UPGRADE));
        }
        // No run has live evidence for turn usage.
        let verified = ask.query.chat
            && ask.tools.is_empty()
            && selected.policies().next().is_none()
            && chat::turn_usage_verified(ask, selected.profile, selected.keep);
        if !verified {
            return Err(unsupported(table::STATUS_TURN_USAGE_UNVERIFIED));
        }
    }
    if !ask.query.chat && selected.any(&POLICIES) && !ask.facts.has_core("approval_policy") {
        return Err(closed("core_error", table::STATUS_POLICY_UPGRADE));
    }
    Ok(())
}

/// The message naming the worker bit a selection needs.
pub(super) fn needs(ask: &Ask, feature: &str, bit: &str) -> Closed {
    let text = table::STATUS_WORKER_BIT
        .replace("{label}", ask.label())
        .replace("{feature}", feature)
        .replace("{bit}", bit);
    closed("core_error", text)
}

/// The feature bits the core must have listed.
fn worker(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    let bits = if ask.query.chat {
        chat::worker_bits(ask, selected)
    } else {
        run_bits(selected)
    };
    let last = selected.names.last().copied().unwrap_or_default();
    match bits.iter().find(|bit| !ask.facts.has_core(bit)) {
        Some(bit) => Err(needs(ask, last, bit)),
        None => Ok(()),
    }
}

fn run_bits(selected: &Selected) -> Vec<&'static str> {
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
    bits
}

/// What the inventory found about the candidate.
fn candidate(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    let Some(facts) = ask.candidate() else {
        return Err(not_probed(ask));
    };
    if let Some(error) = &facts.probe_error {
        return Err(error.clone());
    }
    match ask.run_facts() {
        _ if ask.query.chat => chat::evidence(ask, selected)?,
        Some(facts) => run_receipts(ask, selected, facts)?,
        None => return Err(not_probed(ask)),
    }
    if !ask.facts.executable {
        let text = table::STATUS_CLI_MISSING.replace("{label}", ask.label());
        return Err(closed("cli_missing", text));
    }
    if ask.query.chat {
        chat::compatible(ask)?;
    }
    routes(ask, selected)
}

/// The routes of a run the worker has live receipts for.
fn run_receipts(ask: &Ask, selected: &Selected, facts: &RunFacts) -> Result<(), Closed> {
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
    Ok(())
}

fn not_probed(ask: &Ask) -> Closed {
    let operation = ask.operation();
    if ask.facts.requested.as_deref() == Some(operation) {
        return needs(ask, operation, "feature_checks");
    }
    let text = table::STATUS_NOT_PROBED
        .replace("{label}", ask.label())
        .replace("{operation}", operation);
    unsupported(text)
}

/// The launch switches the candidate declares for the route, and for each
/// option of a run.
fn routes(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    let key = format!("{}/{}", selected.profile, selected.keep);
    let last = selected.names.last().copied().unwrap_or_default();
    let unreported = || needs(ask, last, "feature_checks");
    let problem = ask.route(&key).ok_or_else(unreported)?;
    if let Some(problem) = problem {
        return Err(unsupported(problem.clone()));
    }
    if ask.query.chat {
        chat::window(ask, selected)?;
        return chat::ephemeral(ask, selected);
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
