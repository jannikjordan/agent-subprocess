use crate::providers::Launch;
use crate::rules::shape::Shape;
use crate::system::platform::Platform;
use crate::base::failure::Failure;

pub(crate) const FEATURE: &str = "max_turns";
pub(crate) const FLAG: &str = "--max-turns";
pub(crate) const MINIMUM: [u32; 3] = [2, 1, 353];
pub(crate) use crate::rules::run_rules::table::{CHECK_TURN_APP_TOOLS as APP_TOOLS, CHECK_TURN_REMEDY as REMEDY};

pub(crate) fn unsupported(message: impl Into<String>) -> Failure {
    Failure::new("limit_unsupported", message).with_remedy(REMEDY)
}

pub(crate) fn app_tools_conflict() -> Failure {
    unsupported(APP_TOOLS)
}

/// Add the native cap to a Claude print launch.
pub(crate) fn add_to_launch(launch: &mut Launch, max_turns: i32) {
    launch.args.extend([FLAG.to_owned(), max_turns.to_string()]);
}

/// Check the request shape and packaged live evidence before probing a CLI.
pub(crate) fn check(shape: &Shape<'_>, platform: Platform) -> Result<(), Failure> {
    if shape.permissions == "app_tools" || shape.app_tools {
        return Err(app_tools_conflict());
    }
    if !shape.turn_limit_open(platform) {
        return Err(unsupported(crate::rules::run_rules::table::CHECK_TURN_UNVERIFIED));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::shape::Shape;
    use crate::system::platform::Platform;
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
            let failure = check(&Shape::from(&request), platform).expect_err("the route stays closed");
            assert_eq!(failure.code, "limit_unsupported");
        };
        assert!(check(&Shape::from(&request), Platform::Darwin).is_ok());
        refused(Platform::Linux);
        refused(Platform::Win32);
        crate::rules::evidence::TEST_RUN_ROUTES.sync_scope(Vec::new(), || refused(Platform::Darwin));
    }
}
