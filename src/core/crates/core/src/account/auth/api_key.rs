//! The API key a run may use instead of the signed-in plan. It arrives in the
//! run frame and leaves the core only in the environment of the status check and
//! of the one inference process.

use crate::base::failure::Failure;
use serde_json::{Map, Value};
use std::ffi::OsString;

/// Longer than any key in use, far below what an environment takes.
const MAX_KEY_BYTES: usize = 4096;
/// The variable Claude Code reads a key from, and the name it reports for it.
const VARIABLE: &str = "ANTHROPIC_API_KEY";
/// Set beside the key: Claude Code takes no provider setting from a settings
/// file. `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB` stays unset: it forces the default
/// permission mode, and a run with a key starts nothing that could read it.
/// https://code.claude.com/docs/en/env-vars
const GUARD: &str = "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST";

/// A key. It has no text form: `Debug` names only the type and nothing
/// serializes it.
pub(crate) struct ApiKey(String);

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ApiKey")
    }
}

impl ApiKey {
    /// One line of printable ASCII, as every provider issues it.
    fn read(text: &str) -> Option<Self> {
        ((1..=MAX_KEY_BYTES).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_graphic()))
            .then(|| Self(text.to_owned()))
    }

    /// The environment of a process that may hold the key.
    pub(crate) fn environment(&self, mut env: Vec<(OsString, OsString)>) -> Vec<(OsString, OsString)> {
        env.retain(|(name, _)| {
            ![GUARD, VARIABLE].iter().any(|ours| name.eq_ignore_ascii_case(ours))
        });
        env.push((GUARD.into(), "1".into()));
        env.push((VARIABLE.into(), self.0.as_str().into()));
        env
    }
}

/// How a run signs in, as its frame says.
#[derive(Debug, Default)]
pub(crate) enum RunAuth {
    #[default]
    Subscription,
    ApiKey(ApiKey),
    /// The frame named a way that the core cannot read.
    Unreadable,
}

impl RunAuth {
    /// Read the `auth` member of a run frame.
    pub(crate) fn read(member: Option<&Value>) -> Self {
        let Some(member) = member else {
            return Self::Subscription;
        };
        member
            .as_object()
            .filter(|members| members.len() == 2 && members.get("type") == Some(&Value::from("api_key")))
            .and_then(|members| members.get("key")?.as_str())
            .and_then(ApiKey::read)
            .map_or(Self::Unreadable, Self::ApiKey)
    }

    pub(crate) fn is_subscription(&self) -> bool {
        matches!(self, Self::Subscription)
    }

    pub(crate) fn key(&self) -> Option<&ApiKey> {
        match self {
            Self::ApiKey(key) => Some(key),
            Self::Subscription | Self::Unreadable => None,
        }
    }
}

/// Whether an account status names the key and the first party provider, and
/// nothing that would be used beside or instead of it.
pub(crate) fn status_names_the_key(status: &Map<String, Value>) -> bool {
    let text = |name: &str| status.get(name).and_then(Value::as_str);
    status.get("loggedIn") == Some(&Value::Bool(true))
        && text("authMethod") == Some("api_key")
        && text("apiProvider") == Some("firstParty")
        && text("apiKeySource") == Some(VARIABLE)
}

/// Whether the `account` of an `initialize` answer names the key and the first
/// party provider, with no plan and no token beside it.
pub(crate) fn account_names_the_key(account: &Value) -> bool {
    account["apiKeySource"] == VARIABLE
        && account["apiProvider"] == "firstParty"
        && account.get("tokenSource").is_none_or(|token| token == "none")
        && account.get("subscriptionType").is_none()
}

/// Whether a `system/init` report names the key.
pub(crate) fn report_names_the_key(report: &Value) -> bool {
    report["apiKeySource"] == VARIABLE
}

/// Claude Code did not say that it would use the key.
pub(crate) fn mismatch() -> Failure {
    Failure::new(
        "auth_mismatch",
        "Claude Code did not report that it would use the API key and nothing else.",
    )
}

/// The provider did not accept the key.
pub(crate) fn credentials_refused() -> Failure {
    Failure::new("credentials_refused", "The provider refused the API key.")
}

/// The account of the key has too little credit.
pub(crate) fn credit_exhausted() -> Failure {
    Failure::new("credit_exhausted", "The account of the API key has too little credit.")
}

#[cfg(test)]
mod tests;
