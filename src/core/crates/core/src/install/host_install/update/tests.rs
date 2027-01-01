use super::*;
use super::updater::{update_environment, updater_path};
use crate::system::platform::Environment;
use crate::wire::protocol::Inbound;

fn request(fields: &str) -> Vec<u8> {
    format!(
        r#"{{"type":"cli_update","operation_id":"r1","provider":"codex","deadline_seconds":10{fields}}}"#
    )
    .into_bytes()
}

#[tokio::test]
async fn custom_executables_and_invalid_requests_stop_before_any_work() {
    let (handle, stop) = process::stop_channel();
    let answer = async |fields: &str| {
        let Inbound::CliUpdate(id, request) = protocol::parse_frame(&request(fields), true) else {
            panic!("attributable request");
        };
        run(id, request, &stop, Instant::now(), crate::system::policy::LocalOnly::Off).await
    };
    for action in ["check", "update"] {
        let report = answer(&format!(r#","action":"{action}","custom_executable":true"#)).await;
        assert_eq!(report["error"]["reason"], "custom_executable");
        assert_eq!(report["remedy"], "update_override");
        assert_eq!(report["setup_url"], "https://developers.openai.com/codex/cli/");
    }
    for fields in [
        "",
        r#","action":"install""#,
        r#","action":"check","url":"https://evil.invalid""#,
    ] {
        assert_eq!(answer(fields).await["error"]["code"], "invalid_request");
    }
    handle.request(process::StopReason::Cancel);
    // A request that cannot be read ran nothing, so the cancel has nothing to outrank.
    let unread = answer("").await;
    assert_eq!(unread["error"]["code"], "invalid_request");
    assert!(unread.get("action").is_none());
    let report = answer(r#","action":"update""#).await;
    assert_eq!(report["error"]["code"], "cancelled");
    assert!(report.get("before").is_none());
}

#[test]
fn update_frames_follow_the_two_result_tables() {
    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    for (fixtures, valid) in [
        (
            include_str!("../../../../../../../../tests/conformance/update-valid-frames.json"),
            true,
        ),
        (
            include_str!("../../../../../../../../tests/conformance/update-invalid-frames.json"),
            false,
        ),
    ] {
        let rows: Vec<Value> = serde_json::from_str(fixtures).unwrap();
        for mut result in rows {
            result["operation_id"] = json!("r1");
            result["provider"] = json!("codex");
            let frame = json!({"type": "finished", "cli_update": result});
            assert_eq!(validator.is_valid(&frame), valid, "{frame}");
        }
    }
    let sent = serde_json::from_slice(&request(r#","action":"check""#)).unwrap();
    assert!(validator.is_valid(&sent));
}

#[test]
fn version_sources_accept_one_exact_release() {
    assert_eq!(claude_version("10.20.30").as_deref(), Some("10.20.30"));
    for text in ["", "1.2", "1.2.3\n", "v1.2.3", "1.2.3-rc.1", "<html>1.2.3</html>"] {
        assert_eq!(claude_version(text), None, "{text:?}");
    }
    assert_eq!(
        codex_version(br#"{"tag_name":"rust-v1.2.3","assets":[]}"#).as_deref(),
        Some("1.2.3")
    );
    for text in [
        r#"{"tag_name":"v1.2.3"}"#,
        r#"{"tag_name":"rust-v1.2.3-alpha.1"}"#,
        r#"{"tag_name":"rust-v1.2.3","tag_name":"rust-v9.9.9"}"#,
        r#"{"tag_name":"rust-v1.2.3","other":{"a":1,"a":2}}"#,
        r#"{"tag_name":"rust-v000000000000000000000000000000001.2.3"}"#,
        r#"["rust-v1.2.3"]"#,
        r#"{"assets":[]}"#,
        "<html></html>",
    ] {
        assert_eq!(codex_version(text.as_bytes()), None, "{text}");
    }
}

#[test]
fn newer_compares_numbers_and_counts_a_prerelease_as_older() {
    for (provider, available, installed, newer) in [
        (Provider::Codex, "1.10.0", "codex-cli 1.9.9", Some(true)),
        (Provider::Codex, "1.2.3", "codex-cli 1.2.3", Some(false)),
        (Provider::Codex, "1.2.3", "codex-cli 2.0.0", Some(false)),
        (Provider::Codex, "1.2.3", "codex-cli 1.2.3-alpha.1", Some(true)),
        (Provider::Claude, "1.2.3", "1.2.3+build (Claude Code)", Some(false)),
        (Provider::Claude, "1.2.3", "unknown", None),
    ] {
        assert_eq!(
            compat::is_newer_release(provider, available, installed),
            newer,
            "{installed}"
        );
    }
}

#[test]
fn only_the_codex_update_process_skips_the_server_restart() {
    let update = |provider: Provider, environment: &[(&str, &str)]| -> Environment {
        let environment = environment
            .iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect();
        update_environment(provider, environment, Path::new("/home/store"))
            .into_iter()
            .collect()
    };
    let value = |env: &Environment, name: &str| env.get(std::ffi::OsStr::new(name)).cloned();
    let codex = update(Provider::Codex, &[("CODEX_HOME", "relative")]);
    assert_eq!(value(&codex, "CODEX_EXEC_SERVER_URL"), Some("none".into()));
    assert_eq!(value(&codex, "CODEX_NON_INTERACTIVE"), Some("1".into()));
    assert_eq!(value(&codex, "CODEX_HOME"), Some("/home/store".into()));
    let claude = update(Provider::Claude, &[]);
    assert_eq!(value(&claude, "DO_NOT_TRACK"), Some("1".into()));
    for name in ["CODEX_EXEC_SERVER_URL", "CODEX_NON_INTERACTIVE", "CLAUDE_CONFIG_DIR"] {
        assert_eq!(value(&claude, name), None, "{name}");
    }
}

#[cfg(windows)]
#[test]
fn the_update_command_gets_the_drive_of_windows_and_not_the_applications_value() {
    let drive = crate::system::platform::system_drive().unwrap();
    for provider in [Provider::Codex, Provider::Claude] {
        let environment = [("SYSTEMDRIVE", "Z:"), ("systemdrive", "Y:")]
            .map(|(name, value)| (name.into(), value.into()))
            .into();
        let env = update_environment(provider, environment, Path::new("/home/store"));
        let values: Vec<_> = env
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("SystemDrive"))
            .map(|(_, value)| value)
            .collect();
        assert_eq!(values, [&drive]);
    }
}

#[test]
fn the_terminal_variable_never_reaches_the_update_command() {
    let name = crate::system::process::INHERIT_TERMINAL;
    for provider in [Provider::Codex, Provider::Claude] {
        let environment = [(name.into(), "1".into())].into();
        let env = update_environment(provider, environment, Path::new("/home/store"));
        assert!(env.iter().all(|(key, _)| key != name));
    }
}

#[test]
fn a_held_claim_makes_the_next_operation_busy() {
    let home = TemporaryDirectory::new().unwrap();
    let held = claim(home.path()).unwrap();
    assert_eq!(claim(home.path()).unwrap_err().code, "installer_busy");
    drop(held);
    claim(home.path()).unwrap();
}

#[test]
fn a_failed_update_result_carries_only_what_its_code_does() {
    use crate::rules::run_rules::table;
    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    // Codes that both actions can end with.
    let shared = [
        "invalid_request",
        "cancelled",
        "timeout",
        "core_error",
        "cli_missing",
        "installer_verification_failed",
        "installer_unavailable",
        // The admission ends either action with these, before its first stage.
        "local_only_required",
        "local_only_refused",
        "policy_invalid",
    ];
    // A check takes no claim and runs no updater, so it cannot find one taken,
    // fail to execute or mismatch. An update reads no release host, so only a
    // check ends with `update_check_failed`. For a check,
    // `package_managed_installation` is the reason of a success, not a refusal.
    // No action ends with `permission_denied` or `provider_error`: the version
    // probe absorbs a CLI that it cannot run.
    let unreached = ["permission_denied", "provider_error"];
    let actions: [(&str, &[&str], &[&str]); 2] = [
        ("check", &["update_check_failed"], &["custom_executable"]),
        (
            "update",
            &[
                "auth_busy",
                "installer_busy",
                "installer_execution_failed",
                "installer_selection_mismatch",
            ],
            &["custom_executable", "package_managed_installation"],
        ),
    ];
    for &code in table::UPDATE_ERROR_CODES {
        assert!(
            shared.contains(&code)
                || unreached.contains(&code)
                || actions.iter().any(|(_, own, _)| own.contains(&code)),
            "{code} has no action"
        );
    }
    for (action, own, reasons) in actions {
        for &code in shared.iter().chain(own) {
            let errors: Vec<Failure> = match code {
                "installer_unavailable" => reasons.iter().map(|&reason| refusal(reason)).collect(),
                _ => vec![Failure::new(code, "Failed.")],
            };
            for error in errors {
                for members in members_before_failure(action, code) {
                    // Only the check of Claude reads a release channel.
                    let provider = if members.contains(&"channel_unknown") {
                        Provider::Claude
                    } else {
                        Provider::Codex
                    };
                    let mut result = result_with(provider, action, members);
                    report_error(&mut result, provider, &error);
                    let expected = members_kept(&result, code);
                    trim_failed(&mut result, error.code);
                    assert_eq!(result, expected, "{action} {code} {members:?}");
                    let frame = json!({"type": "finished", "cli_update": result});
                    assert!(validator.is_valid(&frame), "{frame}");
                }
            }
        }
    }
}

/// Every member set the stages of an action can have made before they fail.
/// The claim is taken before any of them, and an update finds no usable CLI
/// only before it reads the version it starts from.
fn members_before_failure(action: &str, code: &str) -> Vec<&'static [&'static str]> {
    const CHECKED: &[&str] = &["installed", "available_version", "update_available"];
    const SELECTED: &[&str] = &["before", "after", "selected", "remedy"];
    match (action, code) {
        // A start after the updater ran can be refused, once `before` is read.
        ("update", "local_only_refused") => vec![&[], &["before"]],
        (_, "auth_busy" | "installer_busy" | "local_only_required" | "local_only_refused" | "policy_invalid")
        | ("update", "cli_missing") => vec![&[]],
        // A check that names a reason succeeds, so only the caller's stop can
        // still end it.
        ("check", "cancelled" | "invalid_request") => vec![
            CHECKED,
            &["installed", "package_managed"],
            &["installed", "channel_unknown"],
        ],
        ("check", _) => vec![CHECKED],
        // The CLI that discovery offers afterwards can be gone.
        (_, "installer_selection_mismatch") => {
            vec![SELECTED, &["before", "after", "remedy"], &["before", "after", "remedy", "check"]]
        }
        // Only the update command ends like this: after `before`, ahead of `after`.
        (_, "installer_execution_failed") => vec![&["before"]],
        _ => vec![&[], &["before"], SELECTED, &["before", "after"]],
    }
}

/// An unfinished result that holds these members.
fn result_with(provider: Provider, action: &str, members: &[&str]) -> Value {
    let name = provider.name();
    let artifact = json!({"executable": std::env::temp_dir().join(name), "version": "1.2.3"});
    let mut result = json!({"operation_id": "r1", "provider": name, "action": action});
    for &member in members {
        match member {
            "available_version" => result[member] = json!("1.2.4"),
            "update_available" => result[member] = json!(true),
            "remedy" => result[member] = json!("use_verified_executable"),
            "package_managed" => {
                let reason = "package_managed_installation";
                result["reason"] = json!(reason);
                offer_manual_route(&mut result, provider, reason);
            }
            "channel_unknown" => result["reason"] = json!("update_channel_unknown"),
            "check" => result[member] = json!({"status": "ok"}),
            _ => result[member] = artifact.clone(),
        }
    }
    result
}

/// What a failure with this code must leave of a result, written apart from the
/// product's own table.
fn members_kept(result: &Value, code: &str) -> Value {
    let kept: &[&str] = match code {
        "update_check_failed" => &["installed"],
        "installer_selection_mismatch" => &["before", "after", "selected", "remedy", "check"],
        "installer_unavailable" => &["setup_url", "remedy"],
        _ => &["before"],
    };
    let mut expected = result.clone();
    expected.as_object_mut().unwrap().retain(|name, _| {
        ["operation_id", "provider", "action", "outcome", "error"].contains(&name.as_str())
            || kept.contains(&name.as_str())
    });
    expected
}

#[tokio::test]
async fn an_unreadable_request_names_no_action_and_no_reason() {
    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    let (_handle, stop) = process::stop_channel();
    let id = protocol::RunIdentity {
        run_id: "r1".into(),
        provider: Provider::Codex,
    };
    let result = run(id, None, &stop, Instant::now(), crate::system::policy::LocalOnly::Off).await;
    assert_eq!(result["error"]["code"], "invalid_request");
    assert!(result.get("action").is_none() && result["error"].get("reason").is_none());
    assert!(validator.is_valid(&json!({"type": "finished", "cli_update": result})));
}

/// The installer must not be able to run a program from the launcher's folder.
#[cfg(unix)]
#[test]
fn the_updater_path_needs_the_system_programs_and_a_folder_it_can_hold() {
    let root = TemporaryDirectory::for_test();
    let (first, second) = (root.path().join("usr"), root.path().join("bin"));
    for folder in [&first, &second] {
        std::fs::create_dir(folder).unwrap();
    }
    let system = format!("{}:{}", first.display(), second.display());
    let launchers = root.path().join("launchers");
    let refusal = |system: &str, launchers: &Path| updater_path(system, launchers).unwrap_err().message;
    let program = |file: PathBuf, mode| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&file, "").unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    program(first.join("sh"), 0o700);
    assert!(refusal(&system, &launchers).contains("`sh` or `curl`"));
    program(second.join("curl"), 0o600);
    assert!(refusal(&system, &launchers).contains("`sh` or `curl`"));
    program(second.join("curl"), 0o700);
    let path = updater_path(&system, &launchers).unwrap();
    assert_eq!(path.to_str().unwrap(), format!("{system}:{}", launchers.display()));
    assert!(refusal(&system, &root.path().join("a:b")).contains("colon"));
}
