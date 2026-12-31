//! What `feature_status` answers, from the facts `list_providers` sent: which
//! features a request may use. It shares the selection rules of `check`, but
//! describes a possible request, so consent, payload and account stay deferred.

mod auth;
pub(crate) mod delivery;
pub(crate) mod facts;
mod legacy;
pub(crate) mod local;
mod run;
#[cfg(test)]
mod tests;

use crate::rules::refusal::{RaiseAs, Refusal};
use crate::rules::run_rules;
use crate::system::platform::Platform;
use facts::Facts;
use serde_json::{Value, json};

/// The `hello` feature of the `feature_status` frame.
pub(crate) const FEATURE: &str = "feature_status";

/// One feature's answer, with the fields an SDK's `FeatureStatus` carries.
#[derive(Clone, Default)]
pub(crate) struct Status {
    pub(crate) name: &'static str,
    pub(crate) available: bool,
    pub(crate) code: Option<String>,
    pub(crate) message: Option<String>,
    pub(crate) minimum_version: Option<String>,
    pub(crate) deferred_checks: Vec<String>,
    pub(crate) reason: Option<String>,
    pub(crate) remedy: Option<String>,
    pub(crate) live_verified: Option<bool>,
    pub(crate) eligible_native_tools: &'static [&'static str],
}

impl Status {
    fn open(name: &'static str) -> Self {
        Self {
            name,
            available: true,
            ..Self::default()
        }
    }

    fn closed(name: &'static str, code: &str, message: impl Into<String>) -> Self {
        Self {
            name,
            code: Some(code.to_owned()),
            message: Some(message.into()),
            ..Self::default()
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "available": self.available,
            "code": self.code,
            "message": self.message,
            "minimum_version": self.minimum_version,
            "deferred_checks": self.deferred_checks,
            "reason": self.reason,
            "remedy": self.remedy,
            "live_verified": self.live_verified,
            "eligible_native_tools": self.eligible_native_tools,
        })
    }
}

/// The profiles a `run` or `interactive` question may name: those of the run
/// rules, then the app profile.
pub(crate) fn profiles() -> Vec<&'static str> {
    run_rules::permissions().chain([run::APP_PROFILE]).collect()
}

/// The question of one `feature_status` frame. The frame reader has checked
/// every value against its closed set.
#[derive(Debug)]
pub(crate) enum Query {
    Auth,
    /// A run or a chat.
    Run(RunQuery),
    /// The form without an operation.
    Legacy(LegacyQuery),
}

pub(crate) use legacy::LegacyQuery;
pub(crate) use run::RunQuery;

/// The complete tuple, in the order an application shows it. Native tools no
/// request can name are refused as a setting.
pub(crate) fn answer(
    query: &Query,
    facts: &Facts,
    platform: Platform,
) -> Result<Vec<Status>, Refusal> {
    match query {
        Query::Auth => Ok(auth::statuses(facts)),
        Query::Legacy(query) => Ok(legacy::statuses(query, facts.provider, platform)),
        Query::Run(query) => {
            // The app profile takes no native tools and answers before their names are read.
            let tools = if query.permissions == run::APP_PROFILE {
                Vec::new()
            } else {
                run_rules::tool_selection(query.native_tools()).map_err(|failure| Refusal {
                    raise_as: RaiseAs::Setting,
                    failure,
                })?
            };
            Ok(run::statuses(query, &tools, facts, platform))
        }
    }
}
