//! The routes with their own live evidence: the usage guard, image input and
//! images as templates of an image generation.

use super::{ADMISSION, Ask, IMAGE_GENERATION, IMAGE_INPUT, Status, USAGE_HEADROOM, native};
use crate::providers::Provider;
use crate::account::auth::LimitKind;
use crate::install::compat::release_triplet;
use crate::rules::run_rules::{admission_evidence, image_floor, table};
use crate::rules::shape::Shape;
use crate::rules::usage_headroom::window_floors;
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

fn receipt(ask: &Ask, feature: &str) -> Option<[u32; 3]> {
    admission_evidence(feature, ask.facts.provider.name(), ask.platform.name(), "")
}

fn windows(ask: &Ask) -> Vec<(LimitKind, [u32; 3])> {
    window_floors(ask.facts.provider, ask.platform)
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
    let shape = Shape {
        permissions: &ask.query.permissions,
        persistent: ask.retention() == "persistent",
        resume: ask.retention() == "resume",
        ..Shape::default()
    };
    shape.fresh_restricted()
        && (generating || ask.tools.is_empty())
        && names.iter().all(|name| *name == "text" || ADMISSION.contains(name))
}

pub(super) fn status(ask: &Ask, name: &'static str, generating: bool) -> Status {
    let names: Vec<&str> = ask.query.selected.iter().copied().chain([name]).collect();
    if !shaped(ask, &names, generating) {
        return pending(name);
    }
    let combined = ADMISSION.iter().all(|feature| names.contains(feature));
    reported(ask, name, combined).unwrap_or_else(|| route(ask, name, combined))
}

/// What the live receipts of a reported route say about the candidate.
fn route(ask: &Ask, name: &'static str, combined: bool) -> Status {
    let (provider, os) = (ask.facts.provider.name(), ask.platform.name());
    let guard = || windows(ask).into_iter().map(|(_, floor)| floor);
    // One verified window opens the guard. The core treats the other as unavailable.
    let guard_only = name == USAGE_HEADROOM && !combined;
    let floor = if combined {
        image_floor(provider, provider, os, &LimitKind::ALL)
    } else if guard_only {
        guard().max()
    } else {
        receipt(ask, name)
    };
    // An incomplete combination still says how new the receipts it has are.
    let highest = floor.or_else(|| {
        combined
            .then(|| guard().chain([receipt(ask, COMBINED), receipt(ask, IMAGE_INPUT)].into_iter().flatten()).max())
            .flatten()
    });
    let verified = floor.is_some() && ask.version().zip(floor).is_some_and(|(version, floor)| version >= floor);
    let minimum = highest.map(text);
    if !verified {
        return unverified(ask, name, combined, minimum);
    }
    open(ask, name, guard_only, minimum)
}

/// What the core bit or the launch switches of the candidate refuse.
fn reported(ask: &Ask, name: &'static str, combined: bool) -> Option<Status> {
    if combined && ask.platform.name() == "win32" {
        return Some(refused(name, table::STATUS_IMAGE_WINDOWS));
    }
    if !ask.facts.has_core(name) {
        return Some(refused(name, table::STATUS_IMAGE_UPGRADE.replace("{name}", name)));
    }
    match ask.route(&format!("prompt_only/ephemeral/{name}")) {
        None => Some(refused(name, table::STATUS_IMAGE_INVENTORY)),
        Some(problem) => problem.clone().map(|problem| refused(name, problem)),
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
    let windows: Vec<&str> = windows(ask).iter().map(|(window, _)| window.name()).collect();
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
    let floor = receipt(ask, TEMPLATES);
    let release = |part: &Status| part.minimum_version.as_deref().and_then(release_triplet);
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
