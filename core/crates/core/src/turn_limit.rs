use crate::evidence::{Retention, RunRoute};
use crate::platform::Platform;
use crate::protocol::RunFrame;
use crate::providers::{Launch, Permission, Provider};
use crate::failure::Failure;

pub(crate) const FEATURE: &str = "max_turns";
pub(crate) const FLAG: &str = "--max-turns";
pub(crate) const MINIMUM: [u32; 3] = [2, 1, 353];
pub(crate) const REMEDY: &str = "Omit max_turns or use a worker and Claude CLI with verified native turn limits for fresh ephemeral workspace_read runs on macOS.";

pub(crate) fn unsupported(message: impl Into<String>) -> Failure {
    Failure::new("limit_unsupported", message).with_remedy(REMEDY)
}

/// Add the native cap to a Claude print launch.
pub(crate) fn add_to_launch(launch: &mut Launch, max_turns: i32) {
    launch.args.extend([FLAG.to_owned(), max_turns.to_string()]);
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_NATIVE_BOUNDS: (i32, i32);
}

fn native_bounds() -> Option<(i32, i32)> {
    #[cfg(test)]
    if let Ok(bounds) = TEST_NATIVE_BOUNDS.try_with(|bounds| *bounds) {
        return Some(bounds);
    }
    crate::run_rules::NATIVE_TURN_BOUNDS
}

/// Check the request shape and packaged live evidence before probing a CLI.
pub(crate) fn check(request: &RunFrame, platform: Platform) -> Result<(), Failure> {
    if request.permissions == "app_tools" || request.app_tools.is_some() {
        return Err(unsupported("Claude app_tools cannot be combined with max_turns."));
    }
    let route = RunRoute {
        provider: request.provider,
        platform,
        permission: Permission::WorkspaceRead,
        retention: Retention::Ephemeral,
    };
    if route.provider != Provider::Claude
        || route.platform != Platform::Darwin
        || request.permissions != "workspace_read"
        || request.persistent
        || request.resume_session_id.is_some()
        || request.workspace_trusted
        || request.output_schema.is_some()
        || request.reports.is_some()
        || request.answer_deltas
        || request.approval_policy.is_some()
        || request.approval_timeout_seconds.is_some()
        || request.native_web_search
        || !crate::evidence::supports_turn_limit(route, request.executable.as_deref())
    {
        return Err(unsupported("Native turn limits (max_turns) are unverified for this run."));
    }
    let Some((low, high)) = native_bounds() else {
        return Err(unsupported("The accepted native max_turns range is unverified."));
    };
    if request.max_turns.is_none_or(|value| !(low..=high).contains(&value)) {
        return Err(unsupported(format!("This route supports max_turns from {low} to {high}.")));
    }
    Ok(())
}
