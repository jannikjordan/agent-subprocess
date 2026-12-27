//! The model catalog and the model families.

use super::{Ask, Status};
use crate::providers::Provider;
use crate::rules::model_catalog::{ALIASES, FEATURE as CATALOG};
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
    if facts.provider != Provider::Codex
        || ask.query.permissions != "user_cli"
        || ask.retention() != "ephemeral"
    {
        return Some(("unsupported_route", table::STATUS_ALIAS_SHAPE.to_owned()));
    }
    if facts.features.iter().any(|feature| feature == name) {
        return None;
    }
    Some(match ask.route("user_cli/ephemeral").and_then(Option::as_ref) {
        Some(problem) => ("unsupported_route", problem.clone()),
        None => ("missing_inventory", table::STATUS_ALIAS_INVENTORY.to_owned()),
    })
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
