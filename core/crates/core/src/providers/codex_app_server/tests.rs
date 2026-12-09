use super::*;

const TEST_THREAD: &str = "00000000-0000-0000-0000-000000000001";

fn workspace() -> &'static Path {
    Path::new(if cfg!(windows) {
        r"C:\workspace"
    } else {
        "/workspace"
    })
}

fn thread_result(sandbox: Value) -> Value {
    let cwd = workspace();
    json!({
        "approvalPolicy": "on-request",
        "approvalsReviewer": "user",
        "cwd": cwd,
        "sandbox": sandbox,
        "model": "model",
        "modelProvider": "openai",
        "thread": {
            "id": TEST_THREAD,
            "sessionId": TEST_THREAD,
            "projectId": null,
            "preview": "",
            "modelProvider": "openai",
            "createdAt": 0,
            "updatedAt": 0,
            "cwd": cwd,
            "cliVersion": "0.175.0",
            "source": "vscode",
            "status": {"type": "idle"},
            "ephemeral": false,
            "turns": [],
        },
    })
}

#[test]
fn app_server_argv_uses_stdio_and_only_the_five_shared_telemetry_overrides() {
    let launch = launch();
    let argv: Vec<_> = launch.argv().map(String::as_str).collect();
    assert_eq!(
        argv,
        [
            "app-server",
            "--listen",
            "stdio://",
            "-c",
            "analytics.enabled=false",
            "-c",
            "feedback.enabled=false",
            "-c",
            "otel.exporter='none'",
            "-c",
            "otel.trace_exporter='none'",
            "-c",
            "otel.metrics_exporter='none'",
        ]
    );
    let restricted = crate::providers::codex_config_options("/work", &[]);
    let (restricted, remainder) = restricted.as_chunks::<2>();
    assert!(remainder.is_empty());
    for [_, setting] in argv[3..].as_chunks::<2>().0 {
        assert!(restricted.iter().any(|pair| pair == &["--config", setting]));
    }
}

#[test]
fn opening_params_pin_policy_and_resume_excludes_turn_history() {
    let settings = ThreadSettings::new(workspace(), Sandbox::WorkspaceWrite).unwrap();
    let (method, params) = settings.request(Some("model"), Some("low"), None);
    assert_eq!(method, "thread/start");
    assert_eq!(
        params,
        json!({
            "cwd": workspace(),
            "sandbox": "workspace-write",
            "approvalPolicy": "on-request",
            "approvalsReviewer": "user",
            "model": "model",
            "config": {"model_reasoning_effort": "low"},
        })
    );

    let settings = ThreadSettings::new(workspace(), Sandbox::ReadOnly).unwrap();
    let (method, params) = settings.request(None, None, Some(TEST_THREAD));
    assert_eq!(method, "thread/resume");
    assert_eq!(
        params,
        json!({
            "cwd": workspace(),
            "sandbox": "read-only",
            "approvalPolicy": "on-request",
            "approvalsReviewer": "user",
            "threadId": TEST_THREAD,
            "excludeTurns": true,
        })
    );
}

#[test]
fn attestation_accepts_both_requested_sandbox_shapes() {
    for (sandbox, policy) in [
        (
            Sandbox::WorkspaceWrite,
            json!({"type": "workspaceWrite", "networkAccess": false, "writableRoots": []}),
        ),
        (
            Sandbox::ReadOnly,
            json!({"type": "readOnly", "networkAccess": false}),
        ),
    ] {
        let settings = ThreadSettings::new(workspace(), sandbox).unwrap();
        assert_eq!(settings.attest(&thread_result(policy)), Ok(()));
    }
}

#[test]
fn attestation_refuses_each_mismatched_or_missing_field() {
    let settings = ThreadSettings::new(workspace(), Sandbox::WorkspaceWrite).unwrap();
    let good = thread_result(
        json!({"type": "workspaceWrite", "networkAccess": false, "writableRoots": []}),
    );
    let other = workspace().join("other");
    for (pointer, value, refusal, code) in [
        (
            "/approvalPolicy",
            json!("never"),
            AttestationRefusal::ApprovalPolicy,
            "unsupported_setting",
        ),
        (
            "/approvalsReviewer",
            json!("auto_review"),
            AttestationRefusal::ApprovalsReviewer,
            "unsupported_setting",
        ),
        (
            "/sandbox/type",
            json!("dangerFullAccess"),
            AttestationRefusal::Sandbox,
            "unsupported_setting",
        ),
        (
            "/cwd",
            json!(other),
            AttestationRefusal::EffectiveCwd,
            "unsupported_setting",
        ),
        (
            "/thread/cwd",
            json!(other),
            AttestationRefusal::ThreadCwd,
            "permission_denied",
        ),
    ] {
        let mut mismatch = good.clone();
        *mismatch.pointer_mut(pointer).unwrap() = value;
        assert_eq!(settings.attest(&mismatch), Err(refusal));
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        mismatch
            .pointer_mut(parent)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert_eq!(settings.attest(&mismatch), Err(refusal));
        assert_eq!(refusal.failure().code, code);
    }
}
