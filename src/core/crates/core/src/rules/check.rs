//! Whether a run is allowed (`chat` answers the same for a chat). `check`
//! answers a `check` frame and every `run`, in the order an application sees the refusals:
//!
//! 1. the usage guard's thresholds,
//! 2. the rules of the settings (skipped for bad tags), raised as setting errors,
//! 3. the deadline, the tags and what the request frame can carry, as results,
//! 4. for a run with images, the rules the run applies before an image route.
//!
//! Checks that need the payload, the machine or a CLI stay with the run.

mod app_tools;
pub(crate) mod chat;
#[cfg(test)]
mod chat_tests;
mod configured;
mod frame;
mod images;
pub(crate) mod selection;
pub(crate) mod setting;
#[cfg(test)]
mod tests;

use crate::base::failure::Failure;
use crate::rules::api_key;
use crate::providers::Provider;
use crate::rules::evidence;
use crate::rules::refusal::{RaiseAs, Refusal};
use crate::rules::run_rules::{self, table};
use crate::rules::shape::Shape;
use crate::rules::turn_limit;
pub(crate) use chat::check_chat;
pub(crate) use selection::Selection;
use setting::Setting;

/// The `hello` feature of the `check` frame.
pub(crate) const FEATURE: &str = "settings_check";

type Checked<T = ()> = Result<T, Failure>;

/// The refusal of a run with these settings, or None.
pub(crate) fn check(run: &Selection) -> Option<Refusal> {
    refused(run).err()
}

/// Whether an allowed run uses the control lane for approvals and commands.
pub(crate) fn control_lane(run: &Selection) -> bool {
    run.get("permissions").eq_text("user_cli") && !guarded(run) && !has_images(run)
}

fn refused(run: &Selection) -> Result<(), Refusal> {
    let raise = |raise_as| move |failure| Refusal { raise_as, failure };
    let setting = raise(RaiseAs::Setting);
    let result = raise(RaiseAs::Result);
    thresholds(run).map_err(setting)?;
    let tags = !run.get("tags").is_null();
    if !tags {
        preflight(run).map_err(setting)?;
    }
    deadline(run.get("deadline_seconds")).map_err(result)?;
    if tags {
        return Err(result(Failure::invalid_request(table::CHECK_TAGS)));
    }
    frame::encodable(run).map_err(result)?;
    images::check(run).map_err(result)
}

fn invalid(message: &'static str) -> Failure {
    Failure::invalid_request(message)
}

fn guard_error() -> Failure {
    invalid(table::CHECK_GUARD_THRESHOLD)
}

/// Each window once, from 0 to 100.
fn thresholds(run: &Selection) -> Checked {
    if !matches!(run.get("on_unavailable").exact(), Some("refuse" | "allow")) {
        return Err(invalid(table::CHECK_ON_UNAVAILABLE));
    }
    let pairs = match run.get("max_used_percent") {
        Setting::Null => return Ok(()),
        Setting::Pairs(pairs) => pairs,
        _ => return Err(guard_error()),
    };
    let mut seen = Vec::new();
    for (key, value) in pairs {
        let key = key.exact().filter(|key| matches!(*key, "session" | "weekly"));
        let in_range = match *value {
            Setting::Integer(value) => (0..=100).contains(&value),
            Setting::Float(value) => (0.0..=100.0).contains(&value),
            _ => false,
        };
        match key {
            Some(key) if in_range && !seen.contains(&key) => seen.push(key),
            _ => return Err(guard_error()),
        }
    }
    Ok(())
}

fn guarded(run: &Selection) -> bool {
    run.get("max_used_percent").truthy()
}

pub(crate) fn has_images(run: &Selection) -> bool {
    matches!(
        run.get("prompt"),
        Setting::Present { images: true } | Setting::Invalid { images: true, .. }
    )
}

fn deadline(value: &Setting) -> Checked {
    value
        .seconds()
        .map(drop)
        .ok_or_else(|| run_rules::validation_failure("deadline"))
}

fn provider(run: &Selection) -> Option<Provider> {
    run.get("provider").text().and_then(Provider::parse)
}

/// The requested features of the run-mode table.
fn features(run: &Selection) -> Vec<&'static str> {
    [
        ("output_schema", !run.get("output_schema").is_null()),
        ("reports", !run.get("reports").is_null()),
        ("answer_deltas", *run.get("answer_deltas") == Setting::Bool(true)),
    ]
    .into_iter()
    .filter_map(|(name, asked)| asked.then_some(name))
    .collect()
}

fn resumes(run: &Selection) -> bool {
    !run.get("resume_session_id").is_null()
}

fn retention(run: &Selection) -> &str {
    if resumes(run) {
        "resume"
    } else {
        run.get("session").text().unwrap_or_default()
    }
}

fn shape(run: &Selection) -> Shape<'_> {
    let named = |name| !run.get(name).is_null();
    Shape {
        provider: provider(run),
        permissions: run.get("permissions").text().unwrap_or_default(),
        persistent: !run.get("session").eq_text("ephemeral"),
        resume: resumes(run),
        workspace_trusted: run.get("workspace_trusted").truthy(),
        app_tools: named("app_tools"),
        max_turns: named("max_turns"),
        output_schema: named("output_schema"),
        reports: named("reports"),
        answer_deltas: *run.get("answer_deltas") != Setting::Bool(false),
        approval_policy: named("approval_policy"),
        approval_timeout: named("approval_timeout_seconds"),
        native_tools: run.get("native_tools").truthy() || named("artifact_dir"),
        executable: run.executable.as_deref(),
    }
}

/// The rules of the settings, raised before a run exists.
fn preflight(run: &Selection) -> Checked {
    admission(run)?;
    auth(run)?;
    // The core checks the complete envelope before it refuses an image route.
    if has_images(run) || app_tools::check(run)? {
        return Ok(());
    }
    let features = features(run);
    let tools = tools(run)?;
    if !run.get("max_turns").is_null() {
        turn_limit(run, &tools)?;
    }
    if !tools.is_empty() || !run.get("artifact_dir").is_null() {
        native_route(run, &tools, !features.is_empty())?;
    }
    if run.get("permissions").eq_text("user_cli") {
        return configured::check(run, &features);
    }
    let approvals = !run.get("approval_policy").is_null()
        || !run.get("approval_timeout_seconds").is_null();
    if features.is_empty() && *run.get("answer_deltas") == Setting::Bool(false) && !approvals {
        return Ok(());
    }
    request_base(run)?;
    selectors(run)?;
    if approvals {
        return Err(run_approvals(run));
    }
    run_features(run, run.get("permissions").text().unwrap_or_default(), &features)
}

/// A run with an API key takes one narrow route.
fn auth(run: &Selection) -> Checked {
    match run.get("auth").text() {
        Some("subscription") => Ok(()),
        Some("api_key") => api_key::check(api_key::Route {
            provider: provider(run),
            chat: false,
            permissions: run.get("permissions").text().unwrap_or_default(),
            app_tools: !run.get("app_tools").is_null(),
            images: has_images(run),
            usage_guard: guarded(run),
            native_tools: run.get("native_tools").truthy() || !run.get("artifact_dir").is_null(),
        }),
        _ => Err(invalid(table::CHECK_AUTH)),
    }
}

/// Images need a prompt, and the usage guard one narrow route.
fn admission(run: &Selection) -> Checked {
    if matches!(run.get("prompt"), Setting::Invalid { images: true, .. }) {
        return Err(invalid(table::CHECK_IMAGE_PROMPT));
    }
    let shape = shape(run);
    if guarded(run)
        && !has_images(run)
        && (shape.provider.is_none()
            || !Shape { answer_deltas: run.get("answer_deltas").truthy(), ..shape }.fresh_restricted()
            || run.get("native_tools").truthy())
    {
        return Err(Failure::new("limit_unsupported", table::CHECK_GUARD_ROUTE)
            .with_remedy(table::CHECK_GUARD_REMEDY));
    }
    Ok(())
}

fn tools(run: &Selection) -> Checked<Vec<run_rules::NativeTool>> {
    let items = match run.get("native_tools") {
        Setting::List(items) | Setting::Tuple(items) => Some(items),
        _ => None,
    };
    match items {
        Some(items) => run_rules::tool_selection(items.iter().map(Setting::exact)),
        None => run_rules::tool_selection([None]),
    }
}

fn artifact_dir(run: &Selection, tools: &[run_rules::NativeTool]) -> Checked {
    let value = run.get("artifact_dir");
    let path = value.path();
    run_rules::artifact_dir_failure(tools, !value.is_null(), path.as_deref()).map_or(Ok(()), Err)
}

/// Provider, working directory and deadline of a run with an opt-in.
fn request_base(run: &Selection) -> Checked {
    if provider(run).is_none() {
        return Err(invalid(table::CHECK_PROVIDER));
    }
    if run.get("cwd").path().is_none() {
        return Err(invalid(table::CHECK_WORKING_DIRECTORY));
    }
    deadline(run.get("deadline_seconds"))
}

fn known_permission(run: &Selection) -> Checked<&str> {
    run.get("permissions")
        .exact()
        .filter(|value| matches!(*value, "prompt_only" | "workspace_read" | "user_cli"))
        .ok_or_else(|| run_rules::invalid_selector("permissions"))
}

/// The selectors, without looking at the payload.
fn selectors(run: &Selection) -> Checked {
    let invalid = |name| Err(run_rules::invalid_selector(name));
    known_permission(run)?;
    let session = run.get("session").exact();
    if !matches!(session, Some("ephemeral" | "persistent")) {
        return invalid("session");
    }
    let resume = run.get("resume_session_id");
    if !resume.is_null() && !resume.exact().is_some_and(crate::providers::is_session_id) {
        return invalid("resume_session_id");
    }
    if !matches!(run.get("answer_deltas"), Setting::Bool(_)) {
        return invalid("answer_deltas");
    }
    if !resume.is_null() && session != Some("persistent") {
        return Err(run_rules::validation_failure("retention_pair"));
    }
    Ok(())
}

/// The turn limit and, ahead of the later rules, what it depends on.
fn turn_limit(run: &Selection, tools: &[run_rules::NativeTool]) -> Checked {
    turn_range(run.get("max_turns"))?;
    if run.get("permissions").eq_text("user_cli") {
        configured::inputs(run)?;
    }
    selectors(run)?;
    if !matches!(run.get("workspace_trusted"), Setting::Bool(_)) {
        return Err(invalid(table::CHECK_WORKSPACE_TRUSTED));
    }
    artifact_dir(run, tools)?;
    deadline(run.get("deadline_seconds"))?;
    if !run.get("approval_timeout_seconds").is_null() {
        deadline(run.get("approval_timeout_seconds"))?;
    }
    let policy = run.get("approval_policy");
    if !policy.is_null() && !policy.exact().is_some_and(|value| table::POLICY_VALUES.contains(&value)) {
        return Err(invalid(table::POLICY_INVALID));
    }
    match run.platform {
        Some(platform) => turn_limit::check(&shape(run), platform),
        None => Ok(()),
    }
}

fn turn_range(value: &Setting) -> Checked {
    match value {
        Setting::Integer(turns) if (1..=i64::from(i32::MAX)).contains(turns) => Ok(()),
        _ => Err(invalid(table::CHECK_MAX_TURNS)),
    }
}

fn native_route(run: &Selection, tools: &[run_rules::NativeTool], composed: bool) -> Checked {
    request_base(run)?;
    let permissions = known_permission(run)?;
    let configured = permissions == "user_cli";
    if tools.is_empty() || !(configured || resumes(run)) {
        artifact_dir(run, tools)?;
    }
    run_rules::tool_failure(
        tools,
        run.get("provider").text().unwrap_or_default(),
        permissions,
        retention(run),
        composed,
        run.platform,
    )
    .map_or(Ok(()), Err)
}

/// Approval settings on a run without a configured manual route.
fn run_approvals(run: &Selection) -> Failure {
    let timeout = run.get("approval_timeout_seconds");
    if !timeout.is_null() && timeout.seconds().is_none() {
        return invalid(table::CHECK_APPROVAL_TIMEOUT);
    }
    match configured::policy(run, retention(run)) {
        Err(failure) => failure,
        Ok(()) if !run.get("approval_policy").is_null() => {
            Failure::unsupported(table::CONFIGURED_POLICY_ROUTE)
        }
        Ok(()) => Failure::unsupported(table::CHECK_APPROVAL_BOUNDS),
    }
}

/// The run-mode table, for a selection that passed `selectors`.
fn run_features(run: &Selection, permissions: &str, features: &[&str]) -> Checked {
    let Some(provider) = provider(run) else {
        return Ok(());
    };
    let Some(platform) = run.platform else {
        return Ok(());
    };
    let mode = run_rules::RunMode {
        provider: provider.name(),
        os: platform.name(),
        permissions,
        retention: retention(run),
        features,
    };
    evidence::run_feature_refusal(mode, provider, platform, run.executable.as_deref())
        .map_or(Ok(()), Err)
}
