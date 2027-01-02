//! What "local only" allows, and how a refusal reads. Messages name the
//! function and the rule, never anything of the request.

mod allowlist;
mod functions;
#[cfg(test)]
mod tests;

use crate::base::failure::Failure;
use crate::system::policy::LocalOnly;
pub(crate) use allowlist::{Operation, Profile, Route, check};
pub(crate) use functions::rows;

/// The plans whose accounts the mode admits, by their fixed names.
const PLANS: [&str; 2] = ["pro", "max"];

/// Only personal subscriptions run: an organization's settings can arrive
/// during startup.
pub(crate) fn check_plan(local_only: LocalOnly, plan: &str) -> std::result::Result<(), Failure> {
    if local_only == LocalOnly::Off || PLANS.contains(&plan) {
        return Ok(());
    }
    Err(refused_for_account("Claude", "only a Pro or Max subscription is offered"))
}

const NOT_OFFERED: &str = " is not available with local calls only: ";

/// A function that "local only" does not offer, and the rule that says so.
pub(crate) fn refused(function: &str, rule: &str) -> Failure {
    Failure::new("local_only_refused", format!("{function}{NOT_OFFERED}{rule}."))
}

/// A refusal of the mode's isolated thread as a run without the mode gets it,
/// which took that thread for `function`. Every other failure stays.
pub(crate) fn without_the_mode(mut failure: Failure, function: &str) -> Failure {
    let rule = failure.message.split_once(NOT_OFFERED).map(|(_, rule)| rule);
    if let Some(rule) = rule.filter(|_| failure.code == "local_only_refused") {
        failure.message = format!(
            "{function} was refused, because it runs on the isolated thread of local calls only: {rule}"
        );
        failure.code = "unsupported_setting";
    }
    failure
}

/// A refusal that no other CLI of this account can escape.
pub(crate) fn refused_for_account(function: &str, rule: &str) -> Failure {
    refused(function, rule).account_wide()
}

/// Whether `code` is a refusal that these rules worded, which a caller passes on.
pub(crate) fn is_refusal(code: &str) -> bool {
    matches!(code, "local_only_refused" | "local_only_required" | "policy_invalid")
}

/// A CLI that does not know a switch the mode relies on.
pub(crate) fn unknown_switch(function: &str, switch: &str) -> Failure {
    unknown_pin(function, &format!("features.{switch}"))
}

/// The same for any setting the mode pins.
pub(crate) fn unknown_pin(function: &str, setting: &str) -> Failure {
    refused(function, &format!("Codex does not know the switch {setting}"))
}

/// A CLI without an option that keeps the mode's probes closed. It contradicts
/// that this version can be used.
pub(crate) fn unknown_option(function: &str, option: &str) -> Failure {
    refused(function, &format!("this version does not know the option {option}")).contradicting()
}

/// The application requires the host's policy and the host has not set it.
pub(crate) fn required() -> Failure {
    Failure::new(
        "local_only_required",
        "Local calls only is required, and the host's policy file does not turn it on.",
    )
}

/// The policy file is there, or may be, and cannot be trusted or read.
#[cfg(any(unix, test))]
pub(crate) fn policy_invalid() -> Failure {
    Failure::new(
        "policy_invalid",
        "The local only policy of this host cannot be read or trusted, so every start is refused.",
    )
}

/// The policy's place is on a filesystem that cannot vouch for it.
#[cfg(unix)]
pub(crate) fn policy_filesystem() -> Failure {
    Failure::new(
        "policy_invalid",
        "The local only policy location of this host is on a filesystem that is not accepted, so this start is refused.",
    )
}
