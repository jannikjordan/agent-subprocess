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
        "runtimeWorkspaceRoots": [cwd],
        "activePermissionProfile": null,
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
fn app_server_argv_uses_stdio_and_shared_restricting_overrides() {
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
            "-c",
            "features.exec_permission_approvals=false",
            "-c",
            "features.request_permissions_tool=false",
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
fn workspace_write_requests_exclude_inherited_tmpdir_on_start_and_resume() {
    for (resume, expected_method) in [(None, "thread/start"), (Some(TEST_THREAD), "thread/resume")]
    {
        let settings = ThreadSettings::new(workspace(), Sandbox::WorkspaceWrite, resume).unwrap();
        let (method, params) = settings.request(None, Some("low"));
        assert_eq!(method, expected_method);
        assert_eq!(
            params["config"],
            json!({
                "model_reasoning_effort": "low",
                "sandbox_workspace_write.exclude_tmpdir_env_var": true
            })
        );
    }
}

#[test]
fn workspace_write_attestation_requires_tmpdir_exclusion() {
    let settings = ThreadSettings::new(workspace(), Sandbox::WorkspaceWrite, None).unwrap();
    let inherited_tmpdir = workspace().with_file_name("external-temp");
    for policy in [
        json!({"type": "workspaceWrite", "writableRoots": []}),
        json!({"type": "workspaceWrite", "writableRoots": [], "excludeTmpdirEnvVar": false}),
        json!({"type": "workspaceWrite", "writableRoots": [], "excludeTmpdirEnvVar": null}),
        json!({"type": "workspaceWrite", "writableRoots": [inherited_tmpdir], "excludeTmpdirEnvVar": true}),
    ] {
        assert_eq!(
            settings.attest(&thread_result(policy)),
            Err(AttestationRefusal::Sandbox)
        );
    }
    for exclude_slash_tmp in [false, true] {
        let policy = json!({
            "type": "workspaceWrite",
            "writableRoots": [],
            "excludeTmpdirEnvVar": true,
            "excludeSlashTmp": exclude_slash_tmp,
        });
        assert_eq!(settings.attest(&thread_result(policy)), Ok(()));
    }
}

#[test]
fn opening_params_pin_policy_and_resume_excludes_turn_history() {
    let settings = ThreadSettings::new(workspace(), Sandbox::WorkspaceWrite, None).unwrap();
    let (method, params) = settings.request(Some("model"), Some("low"));
    assert_eq!(method, "thread/start");
    assert_eq!(
        params,
        json!({
            "cwd": workspace(),
            "runtimeWorkspaceRoots": [workspace()],
            "sandbox": "workspace-write",
            "approvalPolicy": "on-request",
            "approvalsReviewer": "user",
            "model": "model",
            "config": {
                "model_reasoning_effort": "low",
                "sandbox_workspace_write.exclude_tmpdir_env_var": true
            },
        })
    );

    let settings = ThreadSettings::new(workspace(), Sandbox::ReadOnly, Some(TEST_THREAD)).unwrap();
    let (method, params) = settings.request(None, None);
    assert_eq!(method, "thread/resume");
    assert_eq!(
        params,
        json!({
            "cwd": workspace(),
            "runtimeWorkspaceRoots": [workspace()],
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
            json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true, "networkAccess": false, "writableRoots": []}),
        ),
        (
            Sandbox::ReadOnly,
            json!({"type": "readOnly", "networkAccess": false}),
        ),
    ] {
        let settings = ThreadSettings::new(workspace(), sandbox, None).unwrap();
        assert_eq!(settings.attest(&thread_result(policy)), Ok(()));
    }
}

#[test]
fn attestation_refuses_each_mismatched_or_missing_field() {
    let settings = ThreadSettings::new(workspace(), Sandbox::WorkspaceWrite, None).unwrap();
    let good = thread_result(
        json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true, "networkAccess": false, "writableRoots": []}),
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
            AttestationRefusal::EffectiveCwd,
            "unsupported_setting",
        ),
        (
            "/runtimeWorkspaceRoots",
            json!([workspace(), other]),
            AttestationRefusal::Roots,
            "unsupported_setting",
        ),
        (
            "/activePermissionProfile",
            json!({"id":"synthetic-profile"}),
            AttestationRefusal::Profile,
            "unsupported_setting",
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

#[test]
fn start_and_resume_use_their_own_workspace_failure_codes() {
    let mut result = thread_result(json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true}));
    let foreign = json!(workspace().join("foreign"));
    result["cwd"] = foreign.clone();
    result["thread"]["cwd"] = foreign;
    let start = ThreadSettings::new(workspace(), Sandbox::WorkspaceWrite, None).unwrap();
    let resume =
        ThreadSettings::new(workspace(), Sandbox::WorkspaceWrite, Some(TEST_THREAD)).unwrap();
    assert_eq!(
        start.attest(&result).unwrap_err().failure().code,
        "unsupported_setting"
    );
    result["cwd"] = json!(workspace());
    assert_eq!(
        resume.attest(&result).unwrap_err().failure().code,
        "permission_denied"
    );
}

#[test]
fn sandbox_attestation_checks_effective_write_and_network_scope() {
    let write = ThreadSettings::new(workspace(), Sandbox::WorkspaceWrite, None).unwrap();
    let read = ThreadSettings::new(workspace(), Sandbox::ReadOnly, None).unwrap();
    for (settings, policy) in [
        (
            &write,
            json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true}),
        ),
        (
            &write,
            json!({"type": "workspaceWrite", "writableRoots": [workspace()],
            "excludeTmpdirEnvVar": true, "excludeSlashTmp": false}),
        ),
        (
            &write,
            json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true, "excludeSlashTmp": true}),
        ),
        (&read, json!({"type": "readOnly", "writableRoots": []})),
    ] {
        assert_eq!(settings.attest(&thread_result(policy)), Ok(()));
    }

    for (settings, policy) in [
        (
            &write,
            json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true, "networkAccess": true}),
        ),
        (
            &write,
            json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true, "writableRoots": [workspace().join("..")]}),
        ),
        (
            &write,
            json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true, "writableRoots": [workspace().join(".git")]}),
        ),
        (
            &write,
            json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true, "writableRoots": ["relative"]}),
        ),
        (
            &write,
            json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true, "networkAccess": null}),
        ),
        (&read, json!({"type": "readOnly", "networkAccess": true})),
        (
            &read,
            json!({"type": "readOnly", "writableRoots": [workspace()]}),
        ),
    ] {
        assert_eq!(
            settings.attest(&thread_result(policy)),
            Err(AttestationRefusal::Sandbox)
        );
    }
}

#[test]
fn duplicate_settings_invalidate_the_rpc_reply_in_both_orders() {
    let permitted = json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true});
    let base = thread_result(permitted.clone());
    for (key, unsafe_value) in [
        ("approvalPolicy", json!("never")),
        ("cwd", json!(workspace().join("foreign"))),
        (
            "sandbox",
            json!({"type": "workspaceWrite", "excludeTmpdirEnvVar": true, "networkAccess": true}),
        ),
    ] {
        let mut result = base.clone();
        let safe_value = result.as_object_mut().unwrap().remove(key).unwrap();
        let rest = result.to_string();
        let rest = &rest[1..rest.len() - 1];
        for (first, last) in [(&unsafe_value, &safe_value), (&safe_value, &unsafe_value)] {
            let frame = format!(r#"{{"id":1,"result":{{{rest},"{key}":{first},"{key}":{last}}}}}"#);
            assert!(serde_json::from_str::<Value>(&frame).is_ok());
            assert!(rpc::Message::decode(frame.as_bytes()).is_none());
        }
    }
}
