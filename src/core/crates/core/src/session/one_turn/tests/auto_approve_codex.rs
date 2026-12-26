//! A refused Codex policy request must fail before an adapter or CLI can start.
use super::*;

#[tokio::test]
async fn codex_auto_approve_refused_raw_wire_never_loads_adapter() {
    let os = crate::system::platform::current().unwrap().name();
    let open = crate::rules::run_rules::CODEX_AUTO_APPROVE_OS.contains(&os);
    for trusted in [false, true] {
        let case = Case::new(success());
        let Inbound::Run(request) = crate::wire::protocol::parse_frame(
            json!({
                "type":"run", "run_id":"configured", "provider":"codex",
                "cwd":case.cwd, "prompt":"Synthetic", "permissions":"user_cli",
                "workspace_trusted":trusted, "approval_policy":"auto_approve",
                "deadline_seconds":FIXTURE_BUDGET.as_secs_f64()
            })
            .to_string()
            .as_bytes(),
            true,
        ) else {
            panic!("run frame");
        };
        assert_eq!(request.selector_failure.is_none(), trusted && open);
        if trusted && open {
            continue;
        }
        let mut fixture = case.fixture();
        fixture.adapter = case.home.join("missing-adapter");
        let (result, events) = case.run(request, fixture).await;
        let code = if trusted { "unsupported_setting" } else { "invalid_request" };
        assert_eq!(result["result"]["error"]["code"], code);
        assert!(events.is_empty());
        assert!(!case.root.path().join("cleanup-started").exists());
        assert!(!case.root.path().join("native-observed.jsonl").exists());
    }
}
