//! What only a chat's status asks: its profile and controls, its worker bits
//! and what the inventory found about its candidate.

use super::Ask;
use super::evaluate::{Closed, Selected, closed, needs, policy_route, unsupported};
use crate::providers::{Provider, compaction, context};
use crate::rules::check::chat::validate_mode;
use crate::rules::evidence;
use crate::rules::run_rules::table;
use crate::rules::sub_agents;

const EPHEMERAL: &str = "interactive_ephemeral";
const PERMISSION_MODES_BIT: &str = "interactive_permission_modes";

/// The profile, controls and approval policies of a chat.
pub(super) fn selection(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    if selected.profile != "user_cli" {
        return Err(unsupported(table::STATUS_CHAT_PROFILE));
    }
    let controls = |name: &&str| table::PERSISTENT_SESSION_COMMANDS.contains(name);
    if selected.keep == "ephemeral" && selected.names.iter().any(controls) {
        return Err(unsupported(table::STATUS_CHAT_PERSISTENT_CONTROL));
    }
    if !selected.features.is_empty() || !selected.usage.is_empty() || selected.has("workspace_read")
    {
        return Err(unsupported(table::STATUS_CHAT_RUN_ONLY));
    }
    for policy in selected.policies() {
        policy_route(ask, policy, &ask.query.approval_mode, selected.keep)?;
    }
    if selected.policies().next().is_some() && !ask.facts.has_core("approval_policy") {
        return Err(closed("core_error", table::STATUS_POLICY_UPGRADE));
    }
    Ok(())
}

/// The elevated modes a selection names or runs in.
fn elevated<'a>(ask: &'a Ask, selected: &'a Selected) -> impl Iterator<Item = &'static str> + 'a {
    // The modes that need a feature of their own.
    evidence::PERMISSION_MODES
        .iter()
        .map(|&(mode, _)| mode)
        .filter(|&mode| selected.has(mode) || ask.query.approval_mode == mode)
}

pub(super) fn worker_bits(ask: &Ask, selected: &Selected) -> Vec<&'static str> {
    let mut bits = vec![evidence::INTERACTIVE];
    bits.push(if selected.keep == "ephemeral" { EPHEMERAL } else { evidence::INTERACTIVE });
    if elevated(ask, selected).next().is_some() {
        bits.push(PERMISSION_MODES_BIT);
    }
    if selected.has(context::USAGE) {
        bits.push(context::FEATURE);
    }
    if [context::WINDOW, compaction::COMMAND].iter().any(|name| selected.has(name)) {
        bits.push(compaction::FEATURE);
    }
    // The view needs the fields and turns of both earlier features.
    if selected.has(sub_agents::FEATURE) {
        bits.extend([
            sub_agents::FEATURE,
            "agent_approvals",
            "provider_turns",
        ]);
    }
    bits
}

fn listed(ask: &Ask, name: &str) -> bool {
    ask.chat_facts()
        .is_some_and(|facts| facts.evidence.iter().any(|row| row == name))
}

pub(super) fn turn_usage_verified(ask: &Ask, profile: &str, keep: &str) -> bool {
    let mode = &ask.query.approval_mode;
    listed(ask, &format!("turn_usage/{profile}/{keep}/{mode}"))
}

/// The interactive cells the worker lists, for the chat and each elevated mode.
/// A mode the provider does not offer is refused as `check` refuses it.
pub(super) fn evidence(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    // Consent is the request's to give; the provider has to offer the mode.
    let offered = |mode| {
        validate_mode(ask.facts.provider, mode, true).is_ok()
            && evidence::permission_mode_feature(mode).is_some_and(|feature| listed(ask, feature))
    };
    if !listed(ask, evidence::INTERACTIVE) || !elevated(ask, selected).all(offered) {
        return Err(unsupported(table::STATUS_CHAT_MODE_UNVERIFIED));
    }
    Ok(())
}

pub(super) fn compatible(ask: &Ask) -> Result<(), Closed> {
    let Some(facts) = ask.chat_facts().filter(|facts| !facts.compatible) else {
        return Ok(());
    };
    let problem = facts.problem.clone().filter(|problem| !problem.is_empty());
    Err(unsupported(problem.unwrap_or_else(|| {
        table::STATUS_CHAT_INCOMPATIBLE.replace("{label}", ask.label())
    })))
}

/// What the CLI's help says about the window flag. Only Claude has a launch
/// flag for it.
pub(super) fn window(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    if ask.facts.provider != Provider::Claude || !selected.has(context::WINDOW) {
        return Ok(());
    }
    let key = format!("{}/{}/{}", selected.profile, selected.keep, context::WINDOW);
    let problem = ask.route(&key).ok_or_else(|| needs(ask, context::WINDOW, "feature_checks"))?;
    problem.clone().map_or(Ok(()), |problem| Err(unsupported(problem)))
}

/// What the session version facts refuse for a fresh ephemeral chat.
pub(super) fn ephemeral(ask: &Ask, selected: &Selected) -> Result<(), Closed> {
    let error = ask.chat_facts().and_then(|facts| facts.ephemeral_error.as_ref());
    match error {
        Some(error) if selected.keep == "ephemeral" => Err(error.clone()),
        _ => Ok(()),
    }
}
