//! The report of a self test and its rows.

use super::verdict::Finding;
use super::{Feature, Request};
use crate::base::failure::Failure;
use crate::install::qualify::Check;
use crate::system::platform;
use crate::system::policy::LocalOnly;
use crate::wire::protocol::RunIdentity;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Serialize)]
struct Row {
    feature: Feature,
    #[serde(flatten)]
    finding: Finding,
}

/// What one self test found: a snapshot of this host and account.
#[derive(Debug, Serialize)]
pub(super) struct Report {
    operation_id: String,
    provider: &'static str,
    outcome: &'static str,
    local_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) check: Option<Check>,
    pub(super) planned_prompts: u32,
    pub(super) sent_prompts: u32,
    results: Vec<Row>,
    /// Chats the test started and could not remove again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) kept_chats: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

impl Report {
    pub(super) fn new(id: &RunIdentity, local_only: LocalOnly, request: Option<&Request>) -> Self {
        let features = request.map(Request::features).unwrap_or_default();
        let results = features
            .into_iter()
            .map(|feature| Row { feature, finding: Finding::not_available() })
            .collect();
        Self {
            operation_id: id.run_id.clone(),
            provider: id.provider.name(),
            outcome: "tested",
            local_only: local_only.is_on(),
            system: platform::current().map(platform::Platform::name),
            model: request.and_then(|request| request.model.clone()),
            version: None,
            check: None,
            planned_prompts: 0,
            sent_prompts: 0,
            results,
            kept_chats: Vec::new(),
            error: None,
        }
    }

    /// Record what was found about `feature`, where it was asked for.
    pub(super) fn set(&mut self, feature: Feature, finding: Finding) {
        if let Some(row) = self.results.iter_mut().find(|row| row.feature == feature) {
            row.finding = finding;
        }
    }

    /// What ran cannot be vouched for: no row stays `works`.
    pub(super) fn unverified(&mut self, failure: &Failure) {
        for row in &mut self.results {
            if row.finding.is_works() {
                row.finding = Finding::not_tested(failure.code, &failure.message);
            }
        }
    }

    /// The test as a whole did not run to its end. A row that has a finding keeps it.
    pub(super) fn fail(&mut self, failure: &Failure) {
        self.outcome = "error";
        self.error = Some(failure.to_json());
        for row in &mut self.results {
            if row.finding.is_not_available() && row.feature.testable() {
                row.finding = Finding::not_tested(failure.code, &failure.message);
            }
        }
    }

    pub(super) fn into_value(self) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }
}
