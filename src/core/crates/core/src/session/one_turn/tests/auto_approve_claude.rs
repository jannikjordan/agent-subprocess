//! Live-qualified configured cells preserve explicit workspace consent.
use super::*;

#[test]
fn claude_auto_approve_raw_wire_requires_workspace_consent() {
    let case = Case::new(success());
    for trusted in [false, true] {
        let Inbound::Run(request) = crate::wire::protocol::parse_frame(
            json!({
                "type":"run", "run_id":"configured", "provider":"claude",
                "cwd":case.cwd, "prompt":"Synthetic", "permissions":"user_cli",
                "workspace_trusted":trusted, "approval_policy":"auto_approve", "deadline_seconds":FIXTURE_BUDGET.as_secs_f64()
            })
            .to_string()
            .as_bytes(),
            true,
        ) else {
            panic!("run frame");
        };
        assert_eq!(request.selector_failure.is_none(), trusted);
        assert_eq!(request.approval_policy.as_deref(), Some("auto_approve"));
    }
}
