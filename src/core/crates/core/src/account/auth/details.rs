//! What an account status says about a verified plan sign-in beyond its plan.

use crate::base::time;
use serde_json::{Map, Value};

/// Longest address a status reports, the limit of an SMTP forward path.
const MAX_ADDRESS_CHARS: usize = 254;

/// Not `Debug`: the address must never reach a log, a trace or an error.
#[derive(Default)]
pub(crate) struct SignInDetails {
    /// RFC 3339 UTC. A time of the status call, which can lie in the past.
    pub(crate) ends_at: Option<String>,
    pub(crate) email: Option<String>,
}

impl SignInDetails {
    /// From the status of an account already verified as a plan account. An
    /// unusable value is dropped and leaves the status usable.
    pub(crate) fn claude(data: &Map<String, Value>, include_identity: bool) -> Self {
        Self {
            ends_at: data.get("loginExpiresAt").and_then(time::from_iso),
            email: address(data.get("email"), include_identity),
        }
    }

    /// From the account of a verified ChatGPT plan. Codex reports no end.
    pub(crate) fn codex(account: &Value, include_identity: bool) -> Self {
        Self {
            ends_at: None,
            email: address(account.get("email"), include_identity),
        }
    }
}

/// The one place an address is read from a status.
fn address(value: Option<&Value>, include_identity: bool) -> Option<String> {
    if !include_identity {
        return None;
    }
    let text = value?.as_str()?;
    let usable = (1..=MAX_ADDRESS_CHARS).contains(&text.chars().count())
        && !text.chars().any(char::is_control);
    usable.then(|| text.to_owned())
}

#[cfg(test)]
mod tests;
