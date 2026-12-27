//! The configured manual route (`permissions="user_cli"`), distinct from the
//! evidence of clean features.

use super::{Checked, deadline, invalid, request_base, resumes, run_features, selectors};
use super::{Selection, provider};
use crate::base::failure::Failure;
use crate::rules::evidence;
use crate::rules::run_rules::table;
use serde_json::Value;

/// The longest approval bound a configured run takes: ten years.
const LONGEST_APPROVAL_SECONDS: f64 = 315_360_000.0;

/// The consent and bounds every configured run needs.
pub(super) fn inputs(run: &Selection) -> Checked {
    request_base(run)?;
    consent(run)
}

/// The workspace consent and the longest approval bound.
pub(super) fn consent(run: &Selection) -> Checked {
    if *run.get("workspace_trusted") != super::Setting::Bool(true) {
        return Err(invalid(table::CONFIGURED_CONSENT));
    }
    let timeout = run.get("approval_timeout_seconds");
    let bounded = timeout.seconds().is_some_and(|seconds| seconds <= LONGEST_APPROVAL_SECONDS);
    if !timeout.is_null() && !bounded {
        return Err(invalid(table::CONFIGURED_TIMEOUT));
    }
    Ok(())
}

/// The approval policy table, for a run of this retention.
pub(super) fn policy(run: &Selection, retention: &str) -> Checked {
    let value = run.get("approval_policy");
    if value.is_null() {
        return Ok(());
    }
    // A string subclass is no policy.
    let value = value.exact().map_or(Value::Null, Value::from);
    let provider = run.get("provider").text().unwrap_or_default();
    crate::session::approval::check_policy(Some(&value), "run", provider, "ask", retention)
        .map(drop)
}

pub(super) fn check(run: &Selection, features: &[&str]) -> Checked {
    inputs(run)?;
    deadline(run.get("deadline_seconds"))?;
    let session = run.get("session").text().unwrap_or_default();
    policy(run, session)?;
    selectors(run)?;
    run_features(run, "user_cli", features)?;
    if session != "ephemeral" || resumes(run) {
        return Err(Failure::unsupported(table::CONFIGURED_SHAPE));
    }
    let open = provider(run)
        .zip(run.platform)
        .is_some_and(|(provider, platform)| evidence::configured(provider, platform));
    if !open {
        return Err(Failure::unsupported(table::CONFIGURED_UNAVAILABLE));
    }
    Ok(())
}
