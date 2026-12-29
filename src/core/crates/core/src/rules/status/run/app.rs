//! The app_tools profile: one entry, and a part only where a query selects it.

use super::{Ask, Status, chat};
use crate::base::failure::Failure;
use crate::install::compat::release_triplet;
use crate::providers::{Provider, compaction, context};
use crate::providers::claude_session::app_tools::{MULTI_SERVER, Needs, Route, SYSTEM_PROMPT, minimum};
use crate::rules::run_rules::table;
use crate::run::run_usage::TURN_USAGE;

pub(crate) const PROFILE: &str = "app_tools";
const CHAT_PROFILE: &str = "interactive_app_tools";
/// Parts of the profile with live evidence of their own.
const PARTS: [(&str, &str); 2] = [
    (MULTI_SERVER, table::STATUS_APP_MULTI_SERVER),
    (SYSTEM_PROMPT, table::STATUS_APP_SYSTEM_PROMPT),
];

/// A part asked for outside the profile; None for any other feature.
pub(super) fn part_refusal(name: &str) -> Option<Status> {
    PARTS.iter().find(|(part, _)| *part == name).map(|&(part, message)| Status {
        reason: Some("unsupported_route".to_owned()),
        live_verified: Some(false),
        ..Status::closed(part, "unsupported_setting", message)
    })
}

/// What a chat of the profile reports on top; they ride on the profile.
const CHAT_PARTS: [&str; 4] = [TURN_USAGE, context::USAGE, context::WINDOW, compaction::COMMAND];

/// What a query of the profile can ask beside it.
fn parts(ask: &Ask) -> impl Iterator<Item = &'static str> {
    let chat = ask.query.chat.then_some(CHAT_PARTS);
    PARTS.iter().map(|&(part, _)| part).chain(chat.into_iter().flatten())
}

pub(super) fn statuses(ask: &Ask) -> Vec<Status> {
    let parts = parts(ask);
    std::iter::once(PROFILE)
        .chain(parts.filter(|part| ask.query.selected.contains(part)))
        .map(|name| status(ask, name))
        .collect()
}

/// The problem, reason and minimum version of one part, before a chat's turn
/// usage is judged.
type Found = (Option<String>, Option<String>, bool);

/// The part the inventory reports for `name`, and whether it reports one.
fn reported(ask: &Ask, name: &'static str) -> Found {
    let source = if CHAT_PARTS.contains(&name) { PROFILE } else { name };
    let part = ask.candidate().and_then(|facts| {
        facts.app.iter().find_map(|(part, found)| (*part == source).then_some(found))
    });
    let problem = part.and_then(|found| found.problem.clone());
    let minimum = part.and_then(|found| found.minimum_version.clone());
    if name == TURN_USAGE
        && problem.is_none()
        && !chat::turn_usage_verified(ask, &ask.query.permissions, ask.retention())
    {
        let unverified = table::STATUS_TURN_USAGE_UNVERIFIED.to_owned();
        return (Some(unverified), None, part.is_some());
    }
    if name == context::WINDOW && problem.is_none() {
        // The app launch takes the flag from the same CLI as a chat does.
        let key = format!("user_cli/ephemeral/{}", context::WINDOW);
        let known = ask.route(&key);
        return (known.cloned().flatten(), minimum, part.is_some() && known.is_some());
    }
    (problem, minimum, part.is_some())
}

/// The worker bits a part needs.
fn bits(ask: &Ask, name: &'static str) -> Vec<&'static str> {
    let base = if ask.query.chat { CHAT_PROFILE } else { PROFILE };
    let bit = match name {
        PROFILE => base,
        context::USAGE => context::FEATURE,
        context::WINDOW | compaction::COMMAND => compaction::FEATURE,
        _ => name,
    };
    let session = ["interactive", "interactive_ephemeral", base];
    let mut bits = if ask.query.chat { session.to_vec() } else { vec![base] };
    bits.push(bit);
    bits
}

/// Why this query cannot take the profile, with the reason.
fn problem(ask: &Ask, name: &'static str) -> (Option<String>, &'static str, Option<String>) {
    let (problem, minimum, known) = reported(ask, name);
    let route = if ask.query.chat { "session" } else { "run" };
    let foreign = ask.query.selected.iter().any(|name| parts(ask).all(|part| part != *name));
    let missing = bits(ask, name).into_iter().find(|bit| !ask.facts.has_core(bit));
    let inventory = || table::STATUS_APP_INVENTORY.replace("{operation}", ask.operation());
    if ask.facts.provider != Provider::Claude {
        let text = table::STATUS_APP_PROVIDER.replace("{route}", route);
        (Some(text), "unsupported_route", minimum)
    } else if ask.retention() != "ephemeral"
        || foreign
        || ask.query.names_native_tools()
        || ask.query.approval_mode != "ask"
    {
        let text = table::STATUS_APP_SHAPE.replace("{route}", route);
        (Some(text), "unsupported_combination", minimum)
    } else if missing.is_some() {
        let bit = bits(ask, name).pop().unwrap_or(name);
        (Some(table::STATUS_APP_WORKER.replace("{bit}", bit)), "worker", minimum)
    } else if !known {
        (Some(inventory()), "missing_inventory", minimum)
    } else {
        match (floor(ask, name), minimum) {
            (Ok(floor), Some(claimed)) if release_triplet(&claimed) >= Some(floor) => {
                (problem, "candidate", Some(claimed))
            }
            // The facts claim what a request of this platform would refuse.
            (Err(failure), Some(_)) => (Some(failure.message), "unqualified_platform", None),
            (Ok(_), Some(_)) => (Some(inventory()), "missing_inventory", None),
            (_, None) => (problem, "unqualified_platform", None),
        }
    }
}

/// The lowest version a request accepts for one part, over the machines of
/// this system.
fn floor(ask: &Ask, name: &str) -> Result<[u32; 3], Failure> {
    let needs = Needs {
        route: if ask.query.chat { Route::Session } else { Route::Run },
        named: name == MULTI_SERVER,
        system_prompt: name == SYSTEM_PROMPT,
    };
    let os = ask.platform.name();
    let run = |machine| minimum(ask.facts.provider, ask.platform, machine, needs);
    let routes = if ask.query.chat { table::APP_TOOLS_SESSION_ROUTES } else { table::APP_TOOLS_ROUTES };
    let mut found = run("");
    for &(_, machine, _) in routes.iter().filter(|row| row.0 == os) {
        let next = run(machine);
        found = match (found, next) {
            (Ok(one), Ok(other)) => Ok(one.min(other)),
            (Err(_), next) => next,
            (found, Err(_)) => found,
        };
    }
    found
}

fn status(ask: &Ask, name: &'static str) -> Status {
    let (problem, reason, minimum) = problem(ask, name);
    if problem.is_none() && name == compaction::COMMAND {
        return Status {
            live_verified: Some(false),
            ..Status::closed(name, "unsupported_operation", compaction::APP_ONLY)
        };
    }
    let qualified = minimum.is_some();
    let open = problem.is_none();
    let native: &[&str] = if qualified && !ask.query.chat { table::APP_TOOLS_NATIVE } else { &[] };
    Status {
        name,
        available: open,
        code: (!open).then(|| "unsupported_setting".to_owned()),
        reason: (!open).then(|| reason.to_owned()),
        message: problem,
        deferred_checks: if open {
            ["account", "mcp_status", "system_init"].map(str::to_owned).to_vec()
        } else {
            Vec::new()
        },
        minimum_version: minimum,
        remedy: None,
        live_verified: Some(qualified),
        eligible_native_tools: native,
    }
}
