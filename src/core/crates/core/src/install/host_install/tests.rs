use super::*;

#[tokio::test]
async fn installer_requests_validate_each_redirect_before_fetching() {
    for provider in Provider::ALL {
        let recipe = recipe(provider);
        let target = format!("https://{}/bootstrap.sh", recipe.hosts[1]);
        let mut requested = Vec::new();
        transport::download(&recipe, async |url| {
            requested.push(url.to_owned());
            Ok((
                if requested.len() == 1 {
                    format!("302 {target}")
                } else {
                    "200 ".into()
                },
                4,
            ))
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
            let error = transport::download(&recipe, async |url| {
                requests.push(url.to_owned());
                Ok((format!("302 {redirect}"), 0))
            })
            .await
            .unwrap_err();
            assert_eq!(error.code, "installer_download_failed");
            assert_eq!(requests, [recipe.source]);
        }
    }
}

#[tokio::test]
async fn installer_rejects_failed_and_oversized_downloads() {
    for (size, transfer_ok) in [
        (0, true),
        (20, false),
        (0, false),
        (transport::MAX_BYTES + 1, true),
    ] {
        let error = transport::download(&recipe(Provider::Codex), async |_| {
            if transfer_ok {
                Ok(("200 ".into(), size))
            } else {
                Err(transport::failed())
            }
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "installer_download_failed");
    }
}

#[tokio::test]
async fn installer_rejects_overrides_and_invalid_requests_without_execution() {
    use crate::wire::protocol::Inbound;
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
        let report = run(id, request, &stop, Instant::now(), crate::system::policy::LocalOnly::Off).await;
        assert_eq!(report["error"]["code"], code);
        assert_eq!(report["error"]["reason"].as_str(), reason);
    }
    let frame = br#"{"type":"install_cli","operation_id":"r1","provider":"codex","deadline_seconds":10,"custom_executable":true}"#;
    let Inbound::InstallCli(id, request) = protocol::parse_frame(frame, true) else {
        panic!()
    };
    handle.request(process::StopReason::Cancel);
    assert_eq!(
        run(id, request, &stop, Instant::now(), crate::system::policy::LocalOnly::Off).await["error"]["code"],
        "cancelled"
    );
}

#[test]
fn installer_frames_use_distinct_schema_envelopes() {
    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    let request = json!({
        "type":"install_cli", "operation_id":"r1", "provider":"codex",
        "deadline_seconds":10.0, "custom_executable":true, "windows_install":true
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
    let fixtures: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../../../../tests/conformance/install-invalid-frames.json"
    ))
    .unwrap();
    for mut result in fixtures {
        result["operation_id"] = json!("r1");
        result["provider"] = json!("codex");
        assert!(!validator.is_valid(&json!({"type":"finished", "install_cli":result})));
    }
}

#[test]
fn a_record_in_windows_text_mode_ends_like_any_other() {
    assert_eq!(transport::response("1.1|7||200  END\r\n").unwrap(), "200 ");
    for line in ["1.1|7||200  END\r", "1.1|7||200  END\r\r\n", "1.1|7||200  END \r\n"] {
        assert!(transport::response(line).map_or(true, |response| response != "200 "), "{line:?}");
    }
}

#[test]
fn installer_requires_a_framed_successful_body() {
    for line in [
        "1.1|245||200  END\n",
        "1.1||chunked|200  END\n",
        "2|||200  END\n",
        "3|||200  END\n",
    ] {
        assert_eq!(transport::response(line).unwrap(), "200 ");
    }
    assert!(transport::response("1.1|||200  END\n").is_err());
    assert!(transport::response("1.1|245||200  END").is_err());
    let redirect = "302 https://downloads.claude.ai/install";
    assert_eq!(
        transport::response(&format!("1.1|||{redirect} END\n")).unwrap(),
        redirect
    );
}

#[test]
fn a_failed_install_result_carries_only_what_its_code_does() {
    use crate::rules::run_rules::table;
    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    let artifact = json!({"executable": std::env::temp_dir().join("codex"), "version": "1.2.3"});
    for &code in table::INSTALL_ERROR_CODES {
        let errors: Vec<Failure> = match code {
            "installer_unavailable" => table::INSTALL_REASONS.iter().map(|&reason| refusal(reason)).collect(),
            _ => vec![Failure::new(code, "Failed.")],
        };
        for error in errors {
            // The stages set these before a mismatch; a refusal comes before any stage.
            let mut result = json!({"operation_id": "r1", "provider": "codex"});
            if code != "installer_unavailable" {
                result["destination"] = artifact.clone();
                result["selected"] = artifact.clone();
                result["remedy"] = json!("use_verified_executable");
            }
            report_error(&mut result, Provider::Codex, &error);
            trim_failed(&mut result, error.code);
            assert!(
                validator.is_valid(&json!({"type": "finished", "install_cli": result})),
                "{result}"
            );
        }
    }
}

/// An app may open the setup page, so no other address can leave the core.
#[test]
fn the_setup_page_is_always_the_providers_own() {
    for (provider, page) in [
        (Provider::Claude, "https://code.claude.com/docs/en/setup"),
        (Provider::Codex, "https://developers.openai.com/codex/cli/"),
    ] {
        assert_eq!(facts(provider, None)["setup_url"], page);
        let mut result = json!({});
        report_error(&mut result, provider, &refusal("unsafe_home"));
        assert_eq!(result["setup_url"], page);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn only_the_installer_script_starts_nothing_in_the_mode() {
    use crate::system::policy::{LocalOnly, Source};
    use crate::system::process::{marker_program, start_test_spawner};
    start_test_spawner();
    // The probes are fixed system tools; the vendor's installer is a provider.
    for (local_only, installs) in [(LocalOnly::On(Source::Client), false), (LocalOnly::Off, true)] {
        let root = crate::system::platform::TemporaryDirectory::new().unwrap();
        let (argv, mark) = marker_program(root.path());
        let (_handle, stop) = process::stop_channel();
        let deadline = Instant::now() + std::time::Duration::from_secs(8);
        let ctx = verify::Context {
            cwd: root.path(),
            env: Vec::new(),
            stop: &stop,
            deadline,
            local_only,
        };
        let fallback = verify::destination_failure();
        let _ = ctx.capture(&argv, fallback).await;
        assert!(mark.exists(), "probe {local_only:?}");
        let _ = std::fs::remove_file(&mark);
        let _ = ctx.run_installer(argv.clone()).await;
        assert_eq!(mark.exists(), installs, "installer {local_only:?}");
    }
}
