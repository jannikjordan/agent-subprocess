//! The routes with their own live evidence: the usage guard, image input and
//! images as templates of an image generation.

use super::{ADMISSION, Ask, IMAGE_GENERATION, IMAGE_INPUT, Status, USAGE_HEADROOM, native};
use crate::providers::Provider;
use crate::rules::run_rules::table;
use crate::run::image_input::NO_ROUTE;

/// The receipt of both at once.
const COMBINED: &str = "usage_headroom_with_images";
const TEMPLATES: &str = "image_generation_with_images";

/// Keep the first of every check.
pub(super) fn unique(checks: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    checks.retain(|check| seen.insert(check.clone()));
}

pub(super) fn other_combination(name: &'static str) -> Status {
    Status {
        live_verified: Some(false),
        ..Status::closed(name, "unsupported_setting", table::STATUS_ADMISSION_COMBINATION)
    }
}

fn text(version: [u32; 3]) -> String {
    format!("{}.{}.{}", version[0], version[1], version[2])
}

/// The receipts of one route on this system, as (feature, window, minimum).
fn receipts<'a>(
    ask: &'a Ask,
) -> impl Iterator<Item = (&'static str, &'static str, Option<[u32; 3]>)> + 'a {
    let (provider, os) = (ask.facts.provider.name(), ask.platform.name());
    table::ADMISSION_ROUTES
        .iter()
        .filter(move |row| (row.1, row.2) == (provider, os))
        .map(|&(feature, _, _, _, _, window, minimum)| (feature, window, minimum))
}

/// The status of a refused route, before it says more.
fn pending(name: &'static str) -> Status {
    let (code, message) = if name == IMAGE_INPUT {
        ("unsupported_input", NO_ROUTE)
    } else {
        ("limit_unsupported", table::CHECK_GUARD_ROUTE)
    };
    Status {
        live_verified: Some(false),
        ..Status::closed(name, code, message)
    }
}

fn refused(name: &'static str, message: impl Into<String>) -> Status {
    Status {
        message: Some(message.into()),
        ..pending(name)
    }
}

/// Whether the query's shape takes an admission route at all.
fn shaped(ask: &Ask, names: &[&str], generating: bool) -> bool {
    ask.query.permissions == "prompt_only"
        && ask.retention() == "ephemeral"
        && (generating || ask.tools.is_empty())
        && names.iter().all(|name| *name == "text" || ADMISSION.contains(name))
}

pub(super) fn status(ask: &Ask, name: &'static str, generating: bool) -> Status {
    let names: Vec<&str> = ask.query.selected.iter().copied().chain([name]).collect();
    if !shaped(ask, &names, generating) {
        return pending(name);
    }
    let combined = ADMISSION.iter().all(|feature| names.contains(feature));
    match route(ask, name, combined) {
        Ok(status) | Err(status) => status,
    }
}

fn route(ask: &Ask, name: &'static str, combined: bool) -> Result<Status, Status> {
    reported(ask, name, combined)?;
    let evidence: &[&str] = if combined {
        &[COMBINED, ADMISSION[0], ADMISSION[1]]
    } else {
        std::slice::from_ref(&name)
    };
    let minimums: Vec<[u32; 3]> = receipts(ask)
        .filter(|(feature, ..)| evidence.contains(feature))
        .filter_map(|(.., minimum)| minimum)
        .collect();
    // One verified window opens the guard. The core treats the other as unavailable.
    let guard_only = name == USAGE_HEADROOM && !combined;
    let complete = if guard_only {
        !minimums.is_empty()
    } else {
        minimums.len() == if combined { 4 } else { 1 }
    };
    let highest = minimums.iter().max().copied();
    let verified = complete
        && ask.version().zip(highest).is_some_and(|(version, floor)| version >= floor);
    let minimum = highest.map(text);
    if !verified {
        return Err(unverified(ask, name, combined, minimum));
    }
    Ok(open(ask, name, guard_only, minimum))
}

/// The core bit and the launch switches of the candidate.
fn reported(ask: &Ask, name: &'static str, combined: bool) -> Result<(), Status> {
    if combined && ask.platform.name() == "win32" {
        return Err(refused(name, table::STATUS_IMAGE_WINDOWS));
    }
    if !ask.facts.has_core(name) {
        return Err(refused(name, table::STATUS_IMAGE_UPGRADE.replace("{name}", name)));
    }
    let key = format!("prompt_only/ephemeral/{name}");
    match ask.route(&key) {
        None => Err(refused(name, table::STATUS_IMAGE_INVENTORY)),
        Some(Some(problem)) => Err(refused(name, problem.clone())),
        Some(None) => Ok(()),
    }
}

fn unverified(ask: &Ask, name: &'static str, combined: bool, minimum: Option<String>) -> Status {
    let text = |template: &str| {
        template
            .replace("{label}", ask.label())
            .replace("{version}", minimum.as_deref().unwrap_or_default())
    };
    if name == USAGE_HEADROOM {
        let message = if minimum.is_some() {
            text(table::STATUS_GUARD_MINIMUM)
        } else {
            table::STATUS_GUARD_UNVERIFIED.to_owned()
        };
        return Status {
            minimum_version: minimum,
            ..refused(name, message)
        };
    }
    if combined || minimum.is_none() {
        return pending(name);
    }
    let message = text(table::STATUS_IMAGE_MINIMUM);
    Status {
        minimum_version: minimum,
        ..refused(name, message)
    }
}

fn open(ask: &Ask, name: &'static str, guard_only: bool, minimum: Option<String>) -> Status {
    let deferred: Vec<&str> = if name == IMAGE_INPUT {
        let account = (ask.facts.provider == Provider::Codex).then_some("account");
        account
            .into_iter()
            .chain(["model", "image_validation", "held_acceptance", "cleanup"])
            .collect()
    } else {
        vec!["account", "clock", "quota_probe", "thresholds"]
    };
    let windows: Vec<&str> = receipts(ask)
        .filter(|(feature, _, floor)| *feature == name && floor.is_some())
        .map(|(_, window, _)| window)
        .collect();
    let partial = guard_only && windows.len() < 2;
    Status {
        message: partial
            .then(|| windows.first().map(|window| table::STATUS_GUARD_PARTIAL.replace("{window}", window)))
            .flatten(),
        minimum_version: minimum,
        deferred_checks: deferred.into_iter().map(str::to_owned).collect(),
        live_verified: Some(true),
        ..Status::open(name)
    }
}

/// Both parts have to be open. A live receipt of the combination adds its floor.
pub(super) fn templated(ask: &Ask, name: &'static str) -> Status {
    let names: Vec<&str> = ask.query.selected.iter().copied().filter(|x| *x != IMAGE_INPUT).collect();
    let generation = native::status(ask, IMAGE_GENERATION, &names, ask.tools);
    let images = status(ask, IMAGE_INPUT, true);
    if let Some(closed) = [&generation, &images].into_iter().find(|part| !part.available) {
        return Status { name, ..closed.clone() };
    }
    let floor = receipts(ask)
        .find_map(|(feature, _, floor)| (feature == TEMPLATES).then_some(floor))
        .flatten();
    let release = |part: &Status| part.minimum_version.as_deref().and_then(crate::install::compat::banner_release);
    let minimum = [floor, release(&generation), release(&images)].into_iter().flatten().max().map(text);
    if let Some(floor) = floor
        && ask.version().is_none_or(|version| version < floor)
    {
        let message = table::STATUS_TEMPLATE_MINIMUM
            .replace("{label}", ask.label())
            .replace("{version}", minimum.as_deref().unwrap_or_default());
        return Status {
            name,
            available: false,
            code: Some("unsupported_input".to_owned()),
            live_verified: Some(false),
            minimum_version: minimum,
            message: Some(message),
            ..images
        };
    }
    let live = floor.is_some() && generation.live_verified == Some(true) && images.live_verified == Some(true);
    let mut deferred = generation.deferred_checks.clone();
    deferred.extend(images.deferred_checks);
    unique(&mut deferred);
    Status {
        name,
        live_verified: Some(live),
        minimum_version: minimum,
        message: (!live).then(|| table::STATUS_TEMPLATE_PENDING.to_owned()),
        deferred_checks: deferred,
        ..generation
    }
}
