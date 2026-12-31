//! The API key a run may use instead of the signed-in plan. It arrives in the
//! run frame and leaves the core only in the environment of the status check and
//! of the one inference process.

use crate::account::auth::guard::strict_record;
use crate::base::failure::Failure;
use crate::system::process::{CHILD_ENVIRONMENT, CHILD_SECRET, Secret};
use serde_json::Value;
use std::ffi::OsString;
use std::future::Future;

/// Longer than any key in use, far below what an environment takes.
const MAX_KEY_BYTES: usize = 4096;
/// The JSON text of `auth`, with every byte of the longest key escaped.
const MAX_MEMBER_BYTES: usize = 8 * MAX_KEY_BYTES;
/// Shorter text is no key in use, and taking it out of output could damage a
/// record that only happens to hold the same letters.
const MIN_MASKED_BYTES: usize = 16;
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

    /// Run `work` so that its processes get the key and their output loses it
    /// again before anything reads it. The environment is the one of the place
    /// that awaits this, with the account folder of the call.
    pub(crate) async fn holding<F: Future>(&self, work: F) -> F::Output {
        let env = self.environment(crate::system::process::restricted_environment());
        CHILD_SECRET.scope(self.secret(), CHILD_ENVIRONMENT.scope(env, work)).await
    }

    fn secret(&self) -> Secret {
        Secret::new(Some(self.0.as_str()).filter(|key| key.len() >= MIN_MASKED_BYTES))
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
    /// Read the `auth` member of a run frame, given as its JSON text so that a
    /// repeated member inside it is seen.
    pub(crate) fn read(member: Option<&Value>) -> Self {
        let Some(member) = member else {
            return Self::Subscription;
        };
        member
            .as_str()
            .and_then(|text| strict_record(text.as_bytes(), MAX_MEMBER_BYTES).ok())
            .as_ref()
            .and_then(Value::as_object)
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
pub(crate) fn status_names_the_key(status: &Value) -> bool {
    status["loggedIn"] == true
        && status["authMethod"] == "api_key"
        && account_names_the_key(status)
}

/// Whether a record of the CLI (the `account` of an `initialize` answer or an
/// account status) names the key and the first party provider, with no plan and
/// no other token beside it. A sign-in that is merely stored is not named once
/// the key is used.
pub(crate) fn account_names_the_key(account: &Value) -> bool {
    report_names_the_key(account) && account["apiProvider"] == "firstParty"
}

/// Whether a record, such as a `system/init` report, names the key and no plan,
/// other token, provider or way to sign in. Only the key's name has to be there.
pub(crate) fn report_names_the_key(report: &Value) -> bool {
    let absent_or = |field: &str, ours: &str| report.get(field).is_none_or(|value| value == ours);
    report["apiKeySource"] == VARIABLE
        && absent_or("tokenSource", "none")
        && absent_or("apiProvider", "firstParty")
        && absent_or("authMethod", "api_key")
        && ["subscriptionType", "planTier"].iter().all(|plan| report.get(plan).is_none())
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
