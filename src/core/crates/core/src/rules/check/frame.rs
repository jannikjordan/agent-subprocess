//! What the request frame of a run can carry: the checks an SDK made while it
//! wrote one.

use super::setting::Setting;
use super::{Checked, Selection, app_tools, artifact_dir, deadline, invalid, provider, tools, turn_range};
use crate::base::failure::Failure;
use crate::rules::run_rules::{self, table};

/// What stops the request frame from being written, in the order an SDK
/// builds it.
pub(super) fn encodable(run: &Selection) -> Checked {
    if !matches!(run.get("prompt"), Setting::Present { .. }) {
        return Err(invalid(table::CHECK_PROMPT));
    }
    let permissions = run.get("permissions");
    let spelled = permissions.is_text() || matches!(permissions, Setting::Invalid { unencodable: true, .. });
    if !spelled {
        let message = table::CHECK_PERMISSION_PROFILE;
        return Err(if run.get("output_schema").is_null() {
            Failure::unsupported(message)
        } else {
            invalid(message)
        });
    }
    if !app_tools::check(run)? {
        opt_ins(run)?;
    }
    let optional_text = |name, message| {
        let value = run.get(name);
        let text = value.is_null() || value.path().is_some() && !matches!(value, Setting::Path(_));
        if text { Ok(()) } else { Err(invalid(message)) }
    };
    optional_text("model", table::CHECK_MODEL_TEXT)?;
    optional_text("effort", table::CHECK_EFFORT_TEXT)?;
    if !matches!(run.get("model_literal"), Setting::Bool(_)) {
        return Err(invalid(table::CHECK_MODEL_LITERAL));
    }
    if provider(run).is_none() {
        return Err(Failure::unsupported(table::CHECK_PROVIDER_LAUNCH));
    }
    if run.get("cwd").path().is_none() {
        return Err(invalid(table::CHECK_WORKING_DIRECTORY));
    }
    let unencodable = ["cwd", "model", "effort", "resume_session_id", "artifact_dir"]
        .iter()
        .any(|name| matches!(run.get(name), Setting::Invalid { unencodable: true, .. }));
    if unencodable {
        return Err(invalid(table::CHECK_UNENCODABLE));
    }
    if matches!(run.get("output_schema"), Setting::Invalid { .. }) {
        return Err(invalid(table::CHECK_SCHEMA_PAYLOAD));
    }
    if matches!(run.get("reports"), Setting::Invalid { .. }) {
        return Err(invalid(table::CHECK_REPORT_SPEC));
    }
    Ok(())
}

/// The opt-in settings of a run frame outside the app_tools profile.
fn opt_ins(run: &Selection) -> Checked {
    let tools = tools(run)?;
    artifact_dir(run, &tools)?;
    if !run.get("max_turns").is_null() {
        turn_range(run.get("max_turns"))?;
    }
    let policy = run.get("approval_policy");
    if !policy.is_null() && !policy.text().is_some_and(|value| table::POLICY_VALUES.contains(&value)) {
        return Err(invalid(table::POLICY_INVALID));
    }
    if !run.get("approval_timeout_seconds").is_null() {
        deadline(run.get("approval_timeout_seconds"))?;
    }
    if !matches!(run.get("answer_deltas"), Setting::Bool(_)) {
        return Err(run_rules::invalid_selector("answer_deltas"));
    }
    let session = run.get("session");
    if !session.eq_text("ephemeral") && !session.eq_text("persistent") {
        return Err(invalid(table::CHECK_SESSION));
    }
    let resume = run.get("resume_session_id");
    if !resume.is_null() && !resume.is_text() {
        return Err(invalid(table::CHECK_SESSION_ID));
    }
    Ok(())
}
