use super::*;
use crate::platform::TemporaryDirectory;
use std::fs;

#[tokio::test]
async fn installer_requests_validate_each_redirect_before_fetching() {
    for provider in Provider::ALL {
        let recipe = recipe(provider);
        let scratch = TemporaryDirectory::new().unwrap();
        let script = scratch.path().join("install.sh");
        let target = format!("https://{}/bootstrap.sh", recipe.hosts[1]);
        let mut requested = Vec::new();
        transport::download(&recipe, &script, async |url| {
            assert!(!script.exists());
            requested.push(url.to_owned());
            fs::write(&script, b"body").unwrap();
            Ok(if requested.len() == 1 {
                format!("302 {target}")
            } else {
                "200 ".into()
            })
        })
        .await
        .unwrap();
        assert_eq!(requested, [recipe.source.to_owned(), target]);

        for redirect in [
            "http://downloads.claude.ai/install",
            "https://downloads.claude.ai@evil.invalid/install",
            "https://downloads.claude.ai.evil.invalid/install",
            "https://releases.openai.com:443/install",
            "https://downloads.claude.ai\\@evil.invalid/install",
            "https://evil.invalid/install",
        ] {
            let mut requests = Vec::new();
            let error = transport::download(&recipe, &script, async |url| {
                requests.push(url.to_owned());
                Ok(format!("302 {redirect}"))
            })
            .await
            .unwrap_err();
            assert_eq!(error.code, "installer_download_failed");
            assert_eq!(requests, [recipe.source]);
        }
    }
}

#[tokio::test]
async fn installer_rejects_failed_and_oversized_downloads_and_cleans_scratch() {
    let path;
    {
        let scratch = TemporaryDirectory::new().unwrap();
        path = scratch.path().to_owned();
        let script = path.join("install.sh");
        for (size, transfer_ok) in [
            (0, true),
            (20, false),
            (0, false),
            (transport::MAX_BYTES + 1, true),
        ] {
            let error = transport::download(&recipe(Provider::Codex), &script, async |_| {
                fs::write(&script, vec![0; size as usize]).unwrap();
                if transfer_ok {
                    Ok("200 ".into())
                } else {
                    Err(transport::failed())
                }
            })
            .await
            .unwrap_err();
            assert_eq!(error.code, "installer_download_failed");
        }
    }
    assert!(!path.exists());
}

#[tokio::test]
async fn installer_rejects_overrides_and_invalid_requests_without_execution() {
    use crate::protocol::Inbound;
    let (handle, stop) = process::stop_channel();
    for (fields, code, reason) in [
        (
            r#","custom_executable":true"#,
            "installer_unavailable",
            Some("custom_executable"),
        ),
        (
            r#","url":"https://evil.invalid/script""#,
            "invalid_request",
            None,
        ),
        (r#","deadline_seconds":300"#, "invalid_request", None),
    ] {
        let frame = format!(
            r#"{{"type":"install_cli","operation_id":"r1","provider":"codex","deadline_seconds":10{fields}}}"#
        );
        let Inbound::InstallCli(id, request) = protocol::parse_frame(frame.as_bytes(), true) else {
            panic!("attributable request");
        };
        let report = run(id, request, &stop, Instant::now()).await;
        assert_eq!(report["error"]["code"], code);
        assert_eq!(report["error"]["reason"].as_str(), reason);
    }
    let frame = br#"{"type":"install_cli","operation_id":"r1","provider":"codex","deadline_seconds":10,"custom_executable":true}"#;
    let Inbound::InstallCli(id, request) = protocol::parse_frame(frame, true) else {
        panic!()
    };
    handle.request(process::StopReason::Cancel);
    assert_eq!(
        run(id, request, &stop, Instant::now()).await["error"]["code"],
        "cancelled"
    );
}

#[test]
fn installer_frames_use_distinct_schema_envelopes() {
    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    let request = json!({
        "type":"install_cli", "operation_id":"r1", "provider":"codex",
        "deadline_seconds":10.0, "custom_executable":true
    });
    let outcome = json!({
        "type":"finished", "install_cli":{
            "operation_id":"r1", "provider":"codex", "outcome":"error",
            "setup_url":"https://developers.openai.com/codex/cli/", "remedy":"update_override",
            "error":{
                "code":"installer_unavailable", "reason":"custom_executable", "message":"Use official setup."
            }
        }
    });
    assert!(validator.is_valid(&request));
    assert!(validator.is_valid(&outcome));
    let mut invalid = outcome;
    invalid["providers"] = json!([]);
    assert!(!validator.is_valid(&invalid));
}

#[test]
fn installer_requires_a_framed_successful_body() {
    for line in [
        "1.1|245||200  END",
        "1.1||chunked|200  END",
        "2|||200  END",
        "3|||200  END",
    ] {
        assert_eq!(transport::response(line).unwrap(), "200 ");
    }
    assert!(transport::response("1.1|||200  END").is_err());
    let redirect = "302 https://downloads.claude.ai/install";
    assert_eq!(
        transport::response(&format!("1.1|||{redirect} END")).unwrap(),
        redirect
    );
}
