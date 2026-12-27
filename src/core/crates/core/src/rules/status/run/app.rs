//! The app_tools profile: one entry, and a part only where a query selects it.

use super::{Ask, Status};
use crate::base::failure::Failure;
use crate::install::compat::release_triplet;
use crate::providers::Provider;
use crate::providers::claude_session::app_tools::{MULTI_SERVER, Needs, Route, SYSTEM_PROMPT, minimum};
use crate::rules::run_rules::table;

const PROFILE: &str = "app_tools";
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

pub(super) fn statuses(ask: &Ask) -> Vec<Status> {
    let parts = PARTS.iter().map(|&(part, _)| part);
    std::iter::once(PROFILE)
        .chain(parts.filter(|part| ask.query.selected.contains(part)))
        .map(|name| status(ask, name))
        .collect()
}

/// Why this query cannot take the profile, with the reason.
fn problem(ask: &Ask, name: &'static str) -> (Option<String>, &'static str, Option<String>) {
    let profile = ask.run_facts().and_then(|facts| {
        facts.app.iter().find_map(|(part, found)| (*part == name).then_some(found))
    });
    let problem = profile.and_then(|found| found.problem.clone());
    let minimum = profile.and_then(|found| found.minimum_version.clone());
    let foreign = ask.query.selected.iter().any(|name| PARTS.iter().all(|(part, _)| part != name));
    if ask.facts.provider != Provider::Claude {
        let text = table::STATUS_APP_PROVIDER.replace("{route}", "run");
        (Some(text), "unsupported_route", minimum)
    } else if ask.retention() != "ephemeral"
        || foreign
        || !ask.tools.is_empty()
        || ask.query.approval_mode != "ask"
    {
        let text = table::STATUS_APP_SHAPE.replace("{route}", "run");
        (Some(text), "unsupported_combination", minimum)
    } else if !ask.facts.has_core(PROFILE) || !ask.facts.has_core(name) {
        (Some(table::STATUS_APP_WORKER.replace("{bit}", name)), "worker", minimum)
    } else if profile.is_none() {
        let text = table::STATUS_APP_INVENTORY.replace("{operation}", "run");
        (Some(text), "missing_inventory", minimum)
    } else {
        match (floor(ask, name), minimum) {
            (Ok(floor), Some(claimed)) if release_triplet(&claimed) >= Some(floor) => {
                (problem, "candidate", Some(claimed))
            }
            // The facts claim what a run of this platform would refuse.
            (Err(failure), Some(_)) => (Some(failure.message), "unqualified_platform", None),
            (Ok(_), Some(_)) => (Some(table::STATUS_APP_INVENTORY.replace("{operation}", "run")), "missing_inventory", None),
            (_, None) => (problem, "unqualified_platform", None),
        }
    }
}

/// The lowest version the run accepts for one part, over the machines of this system.
fn floor(ask: &Ask, name: &str) -> Result<[u32; 3], Failure> {
    let needs = Needs {
        route: Route::Run,
        named: name == MULTI_SERVER,
        system_prompt: name == SYSTEM_PROMPT,
    };
    let os = ask.platform.name();
    let run = |machine| minimum(ask.facts.provider, ask.platform, machine, needs);
    let mut found = run("");
    for &(_, machine, _) in table::APP_TOOLS_ROUTES.iter().filter(|row| row.0 == os) {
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
    let qualified = minimum.is_some();
    let open = problem.is_none();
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
        eligible_native_tools: if qualified { table::APP_TOOLS_NATIVE } else { &[] },
    }
}
