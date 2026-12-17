//! Disabled production cells never load the adapter or launch a CLI.
use super::*;

#[tokio::test]
async fn claude_auto_approve_disabled_raw_wire_never_loads_adapter() {
    let case = Case::new(success());
    let Inbound::Run(request) = crate::protocol::parse_frame(
        json!({
            "type":"run", "run_id":"configured", "provider":"claude",
            "cwd":case.cwd, "prompt":"Synthetic", "permissions":"user_cli",
            "workspace_trusted":true, "approval_policy":"auto_approve", "deadline_seconds":10
        })
        .to_string()
        .as_bytes(),
        true,
    ) else {
        panic!("run frame");
    };
    assert!(request.selector_failure.is_some());
    let mut fixture = case.fixture();
    fixture.adapter = case.home.join("missing-adapter");
    let (result, events) = case.run(request, fixture).await;
    assert_eq!(result["result"]["error"]["code"], "unsupported_setting");
    assert!(events.is_empty());
    assert!(!case.root.path().join("cleanup-started").exists());
    assert!(!case.root.path().join("native-observed.jsonl").exists());
}
