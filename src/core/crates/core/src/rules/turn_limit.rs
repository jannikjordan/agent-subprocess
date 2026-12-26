use crate::rules::evidence::{Retention, RunRoute};
use crate::system::platform::Platform;
use crate::wire::protocol::RunFrame;
use crate::providers::{Launch, Permission, Provider};
use crate::base::failure::Failure;

pub(crate) const FEATURE: &str = "max_turns";
pub(crate) const FLAG: &str = "--max-turns";
pub(crate) const MINIMUM: [u32; 3] = [2, 1, 353];
pub(crate) const REMEDY: &str = "Omit max_turns or use a worker and Claude CLI with verified native turn limits for fresh ephemeral workspace_read runs on macOS.";

pub(crate) fn unsupported(message: impl Into<String>) -> Failure {
    Failure::new("limit_unsupported", message).with_remedy(REMEDY)
}

pub(crate) fn app_tools_conflict() -> Failure {
    unsupported("Claude app_tools cannot be combined with max_turns.")
}

/// Add the native cap to a Claude print launch.
pub(crate) fn add_to_launch(launch: &mut Launch, max_turns: i32) {
    launch.args.extend([FLAG.to_owned(), max_turns.to_string()]);
}

/// Check the request shape and packaged live evidence before probing a CLI.
pub(crate) fn check(request: &RunFrame, platform: Platform) -> Result<(), Failure> {
    if request.permissions == "app_tools" || request.app_tools.is_some() {
        return Err(app_tools_conflict());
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
        || request.uses_native_tools()
        || !crate::rules::evidence::supports_turn_limit(route, request.executable.as_deref())
    {
        return Err(unsupported("Native turn limits (max_turns) are unverified for this run."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::protocol::{Inbound, parse_frame};

    #[test]
    fn only_the_macos_receipt_opens_the_native_turn_limit() {
        let frame = serde_json::json!({
            "type": "run", "run_id": "turn-limit", "provider": "claude", "cwd": "synthetic",
            "prompt": "Synthetic.", "permissions": "workspace_read", "deadline_seconds": 1,
            "max_turns": 1,
        });
        let Inbound::Run(request) = parse_frame(frame.to_string().as_bytes(), true) else {
            panic!("expected a run frame");
        };
        let refused = |platform| {
            let failure = check(&request, platform).expect_err("the route stays closed");
            assert_eq!(failure.code, "limit_unsupported");
        };
        assert!(check(&request, Platform::Darwin).is_ok());
        refused(Platform::Linux);
        refused(Platform::Win32);
        crate::rules::evidence::TEST_RUN_ROUTES.sync_scope(Vec::new(), || refused(Platform::Darwin));
    }
}
