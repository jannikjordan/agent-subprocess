//! The status of the sign-in routes. It reads the auth facts and no selector.

use super::Status;
use super::facts::Facts;
use crate::account::host_auth;
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::rules::run_rules::table;

const GUI: &str = "gui_sign_in";

/// The auth features by name, then the sign-in through a browser window.
pub(super) fn statuses(facts: &Facts) -> Vec<Status> {
    let mut routes: Vec<(&'static str, Option<&str>)> = table::AUTH_FEATURES
        .iter()
        .filter_map(|&name| {
            let (_, problem) = facts.auth.iter().find(|(known, _)| known == name)?;
            Some((name, problem.as_deref()))
        })
        .collect();
    if routes.is_empty() {
        routes = table::AUTH_FEATURES
            .iter()
            .map(|&name| (name, Some(table::AUTH_STATUS_REQUEST)))
            .collect();
    }
    routes.sort_unstable_by_key(|(name, _)| *name);
    let shared = routes
        .iter()
        .find_map(|&(name, problem)| (name == "auth_status").then_some(problem))
        .flatten();
    let mut statuses: Vec<Status> = routes
        .iter()
        .map(|&(name, problem)| route(facts, name, problem, shared))
        .collect();
    statuses.push(gui(facts));
    statuses
}

/// A route can refuse the caller on its own, even with a failed CLI probe.
/// Only the routes that need that probe take its reason.
fn route(facts: &Facts, name: &'static str, problem: Option<&str>, shared: Option<&str>) -> Status {
    let dependent = match facts.provider {
        Provider::Codex => "device_sign_in",
        Provider::Claude => "terminal_sign_in",
    };
    let dependent = ["auth_status", "sign_out", dependent].contains(&name);
    let reason = facts
        .detection
        .as_ref()
        .and_then(|detection| detection.reason.as_deref())
        .filter(|_| dependent && (problem.is_none() || problem == shared));
    let problem = problem.or_else(|| {
        reason.and(facts.error_message.as_deref())
    });
    let code = problem
        .filter(|problem| !problem.is_empty())
        .map(|_| reason.unwrap_or("unsupported_setting"));
    Status {
        name,
        available: problem.is_none(),
        code: code.map(str::to_owned),
        message: problem.map(str::to_owned),
        minimum_version: Some(minimum(facts)),
        reason: reason.map(str::to_owned),
        remedy: reason.and_then(remedy),
        ..Status::default()
    }
}

fn minimum(facts: &Facts) -> String {
    facts.detection.as_ref().map_or_else(
        || {
            let [major, minor, patch] = host_auth::minimum(facts.provider);
            format!("{major}.{minor}.{patch}")
        },
        |detection| detection.minimum_version.clone(),
    )
}

/// What to do about a reason of the CLI detection or of the GUI route.
fn remedy(reason: &str) -> Option<String> {
    let text = match reason {
        "cli_missing" => return Some(Failure::cli_missing().message),
        "cli_too_old" => table::AUTH_STATUS_CLI_TOO_OLD,
        "auth_check_failed" => table::AUTH_STATUS_CHECK_FAILED,
        "unsupported_setting" => table::AUTH_STATUS_UNSUPPORTED,
        "unqualified_platform" | "desktop_unavailable" => table::AUTH_STATUS_TERMINAL_REMEDY,
        _ => return None,
    };
    Some(text.to_owned())
}

fn gui(facts: &Facts) -> Status {
    let claude = facts.provider == Provider::Claude;
    let Some(reason) = &facts.gui else {
        let reason = if claude { "core_unavailable" } else { "unsupported_provider" };
        return Status {
            reason: Some(reason.to_owned()),
            remedy: claude.then(|| table::AUTH_STATUS_TERMINAL_REMEDY.to_owned()),
            ..Status::closed(GUI, "unsupported_setting", table::AUTH_STATUS_GUI_UNAVAILABLE)
        };
    };
    let reason = reason.as_deref();
    let code = reason.map(|reason| match reason {
        "desktop_unavailable" => "auth_terminal_required",
        "unsupported_provider" => "unsupported_setting",
        other => other,
    });
    Status {
        name: GUI,
        available: reason.is_none(),
        code: code.map(str::to_owned),
        message: reason.map(|_| table::AUTH_STATUS_GUI_UNAVAILABLE.to_owned()),
        minimum_version: claude.then(|| minimum(facts)),
        deferred_checks: if reason.is_none() {
            vec!["browser".to_owned(), "callback".to_owned()]
        } else {
            Vec::new()
        },
        reason: reason.map(str::to_owned),
        remedy: reason.and_then(remedy),
        ..Status::default()
    }
}
