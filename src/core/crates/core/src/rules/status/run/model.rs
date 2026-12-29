//! The model catalog and the model families.

use super::evaluate::{Selected, workspace_read_os};
use super::{Ask, Status};
use crate::providers::Provider;
use crate::rules::model_catalog::{ALIASES, CHAT_NAMES, FEATURE as CATALOG};
use crate::rules::run_rules::table;

pub(super) fn is_model_feature(name: &str) -> bool {
    name == CATALOG || name == ALIASES
}

/// The reason and message that close `name`, if any.
fn refusal(ask: &Ask, name: &str) -> Option<(&'static str, String)> {
    let facts = ask.facts;
    if !facts.has_core(name) {
        return Some(("worker", table::STATUS_MODEL_UPGRADE.to_owned()));
    }
    if name == CATALOG {
        if facts.models_listed {
            return None;
        }
        return Some(match &facts.model_catalog_error {
            Some(message) => ("model_catalog_unavailable", message.clone()),
            None => ("missing_inventory", table::STATUS_MODEL_INCLUDE.to_owned()),
        });
    }
    alias_refusal(ask, name)
}

/// Short names are Codex's, and a configured run that takes them is ephemeral.
/// `check` and the status answer share this, so that both judge the same run.
pub(super) fn alias_shape(ask: &Ask, selected: &Selected) -> bool {
    ask.facts.provider == Provider::Codex
        && (ask.query.chat || selected.profile != "user_cli" || selected.keep == "ephemeral")
}

/// Short names work in chats and restricted runs, and in ephemeral configured ones.
fn alias_refusal(ask: &Ask, name: &str) -> Option<(&'static str, String)> {
    let facts = ask.facts;
    let selected = Selected::new(ask, &ask.query.selected);
    let (profile, keep) = match ask.query.chat {
        true => (ask.query.permissions.as_str(), ask.retention()),
        false => (selected.profile, selected.keep),
    };
    if !alias_shape(ask, &selected) || (ask.query.chat && profile != "user_cli") {
        return Some(("unsupported_route", table::STATUS_ALIAS_SHAPE.to_owned()));
    }
    if ask.query.chat && !facts.has_core(CHAT_NAMES) {
        return Some(("worker", table::STATUS_MODEL_UPGRADE.to_owned()));
    }
    if let Err((_, message)) = workspace_read_os(ask, profile) {
        return Some(("unsupported_route", message));
    }
    let route = ask.route(&format!("{profile}/{keep}"));
    if let Some(Some(problem)) = route {
        return Some(("unsupported_route", problem.clone()));
    }
    // A chat's inventory says which routes are open; a run's lists the feature.
    let known = match ask.query.chat {
        true => route.is_some(),
        false => facts.features.iter().any(|feature| feature == name),
    };
    (!known).then(|| ("missing_inventory", table::STATUS_ALIAS_INVENTORY.to_owned()))
}

pub(super) fn status(ask: &Ask, name: &'static str) -> Status {
    let refused = refusal(ask, name);
    let mut status = match &refused {
        Some((_, message)) => Status::closed(name, "model_catalog_unavailable", message.clone()),
        None => Status::open(name),
    };
    status.reason = refused.map(|(reason, _)| reason.to_owned());
    status.live_verified = Some(false);
    if name == ALIASES && status.available {
        status.deferred_checks = vec![CATALOG.to_owned()];
    }
    status
}
