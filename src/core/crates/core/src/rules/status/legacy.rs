//! The status without an operation: the static rules of schema, reports and
//! answer deltas for a provider. It reads no fact beyond the provider.

use super::Status;
use crate::providers::Provider;
use crate::rules::evidence::{self, RunOptIn};
use crate::rules::run_rules::{RunMode, table};
use crate::system::platform::Platform;

/// What a launch still has to check for an open feature.
const DEFERRED: [&str; 5] = ["installation", "capabilities", "account", "workspace", "runtime"];

/// The selectors of the form without an operation, each one of its closed
/// values. `retention` is `ephemeral`, `persistent` or `resume`.
#[derive(Debug)]
pub(crate) struct LegacyQuery {
    pub(crate) permissions: String,
    pub(crate) retention: &'static str,
    pub(crate) selected: Vec<&'static str>,
}

impl LegacyQuery {
    /// The session is ephemeral unless the question says otherwise. None for a
    /// resume that is not persistent.
    pub(crate) fn new(
        permissions: String,
        session: Option<&str>,
        resume: bool,
        selected: Vec<&'static str>,
    ) -> Option<Self> {
        let persistent = session == Some("persistent");
        let retention = match (resume, persistent) {
            (true, true) => "resume",
            (true, false) => return None,
            (false, true) => "persistent",
            (false, false) => "ephemeral",
        };
        Some(Self { permissions, retention, selected })
    }
}

/// Every run feature, each together with the selected ones.
pub(super) fn statuses(query: &LegacyQuery, provider: Provider, platform: Platform) -> Vec<Status> {
    RunOptIn::ALL
        .map(RunOptIn::name)
        .into_iter()
        .map(|name| status(query, provider, platform, name))
        .collect()
}

fn status(query: &LegacyQuery, provider: Provider, platform: Platform, name: &'static str) -> Status {
    let features: Vec<&str> = query.selected.iter().copied().chain([name]).collect();
    let mode = RunMode {
        provider: provider.name(),
        os: platform.name(),
        permissions: &query.permissions,
        retention: query.retention,
        features: &features,
    };
    if let Some(failure) = evidence::run_feature_refusal(mode, provider, platform, None) {
        return Status::closed(name, failure.code, failure.message);
    }
    let mut status = Status::open(name);
    status.deferred_checks = DEFERRED.map(str::to_owned).to_vec();
    if provider == Provider::Codex && name == "reports" {
        status.deferred_checks.push("developer_instructions".to_owned());
        status.message = Some(table::STATUS_REPORTS_CODEX.to_owned());
    }
    status
}
