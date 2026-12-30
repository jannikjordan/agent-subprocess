//! The sentence an app reads for a failed sign-in, status check or logout.
//! Provider and CLI text never passes: every message comes from the tables of
//! `auth.schema.json`, so an SDK shows it as it arrives.

use super::{Action, Method, Status, table};
use crate::base::failure::Failure;
use crate::providers::Provider;

/// What of the request decides the wording.
pub(super) struct Route {
    pub(super) provider: Provider,
    pub(super) action: Action,
    pub(super) method: Option<Method>,
    pub(super) gui_started: bool,
}

/// The public form of `error`: its code with the sentence of this route.
pub(super) fn failure(route: &Route, status: &Status, error: Failure) -> Failure {
    let gui = route.provider == Provider::Claude && route.method == Some(Method::Gui);
    let message = match error.code {
        _ if kept(route, &error) => error.message,
        "unsupported_setting" if route.method == Some(Method::Browser) => match route.provider {
            Provider::Claude => table::AUTH_MESSAGE_CLAUDE_BROWSER_SIGN_IN.into(),
            Provider::Codex => table::AUTH_MESSAGE_BROWSER_SIGN_IN.into(),
        },
        "protocol_error" if gui => table::AUTH_MESSAGE_BAD_FRAME.into(),
        "permission_denied" if gui => Failure::permission_denied().message,
        code => by_code(code),
    };
    let message = match hint(route, status, error.code) {
        Some(hint) => format!("{message} {hint}"),
        None => message,
    };
    Failure::new(error.code, message)
}

/// The few failures whose own sentence says more than the one of their code.
fn kept(route: &Route, error: &Failure) -> bool {
    // The "local only" rules word their own refusals, with the function and rule.
    if matches!(
        error.code,
        "local_only_refused" | "local_only_required" | "policy_invalid"
    ) {
        return true;
    }
    if error.code != "auth_flow_failed" {
        return false;
    }
    let message = error.message.as_str();
    let terminal = route.method == Some(Method::Terminal)
        && [
            table::AUTH_MESSAGE_TERMINAL_RESTORE,
            table::AUTH_MESSAGE_AUTH_CLEANUP_UNSAFE,
        ]
        .contains(&message);
    let logout = route.provider == Provider::Codex
        && route.action == Action::SignOut
        && table::AUTH_LOGOUT_MESSAGES.contains(&message);
    terminal || logout
}

/// The sentence of a code. A code without its own reads as a core error.
fn by_code(code: &str) -> String {
    let text = match code {
        "auth_busy" => table::AUTH_MESSAGE_AUTH_BUSY,
        "auth_check_failed" => table::AUTH_MESSAGE_AUTH_CHECK_FAILED,
        "auth_cleanup_unsafe" => table::AUTH_MESSAGE_AUTH_CLEANUP_UNSAFE,
        "auth_code_rejected" => table::AUTH_MESSAGE_AUTH_CODE_REJECTED,
        "auth_device_disabled" => table::AUTH_MESSAGE_AUTH_DEVICE_DISABLED,
        "auth_flow_failed" => table::AUTH_MESSAGE_AUTH_FLOW_FAILED,
        "auth_port_conflict" => table::AUTH_MESSAGE_AUTH_PORT_CONFLICT,
        "auth_superseded" => table::AUTH_MESSAGE_AUTH_SUPERSEDED,
        "auth_terminal_required" | "unqualified_platform" => table::AUTH_STATUS_TERMINAL_REMEDY,
        "cancelled" => table::AUTH_MESSAGE_CANCELLED,
        "cli_missing" => return Failure::cli_missing().message,
        "cli_too_old" => table::AUTH_MESSAGE_CLI_TOO_OLD,
        "invalid_request" => table::AUTH_MESSAGE_INVALID_REQUEST,
        "provider_error" => return Failure::provider_unrunnable().message,
        "subscription_required" => table::AUTH_MESSAGE_SUBSCRIPTION_REQUIRED,
        "timeout" => table::AUTH_MESSAGE_TIMEOUT,
        "unsupported_setting" => table::AUTH_MESSAGE_UNSUPPORTED_SETTING,
        _ => table::AUTH_MESSAGE_CORE_ERROR,
    };
    text.into()
}

/// What to try after a sign-in ran out of time.
fn hint(route: &Route, status: &Status, code: &str) -> Option<&'static str> {
    if !table::AUTH_TIMEOUT_CODES.contains(&code) {
        return None;
    }
    let (provider, method) = (route.provider.name(), route.method?);
    let listed = table::AUTH_TIMEOUT_HINTS
        .iter()
        .find(|row| row.0 == provider && row.1 == method.name())?;
    if !listed.3 {
        return Some(listed.2);
    }
    // The GUI sign-in says what the account looks like once the CLI has started.
    match status {
        _ if !route.gui_started => None,
        Status::Out | Status::Unknown => Some(listed.2),
        Status::Ineligible => Some(table::AUTH_MESSAGE_SUBSCRIPTION_REQUIRED),
        Status::Eligible => None,
    }
}

/// A challenge the writer could no longer show because its time was up.
pub(super) fn timeout(device: bool) -> Failure {
    let route = Route {
        provider: Provider::Codex,
        action: Action::SignIn,
        method: device.then_some(Method::Device),
        gui_started: false,
    };
    failure(&route, &Status::Unknown, Failure::timeout())
}

/// A challenge the writer dropped because the caller stopped the operation.
pub(crate) fn stopped(error: Failure) -> Failure {
    Failure::new(error.code, by_code(error.code))
}

#[cfg(test)]
mod tests;
