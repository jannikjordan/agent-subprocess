use super::configured::{init_metadata, model_matches};
use serde_json::json;

/// Observe a frame as the connection does, behind its check.
fn observe(turn: &mut super::configured::Turn, frame: &serde_json::Value) -> crate::base::failure::Result<bool> {
    let checked = super::checked::Checked::of(frame.clone(), Some("s"), &Default::default(), false);
    checked.map_or(Ok(true), |frame| turn.observe(&frame, Some("s"), Some("haiku")))
}

#[test]
fn configured_model_aliases_match_only_their_canonical_family() {
    for (requested, reported, expected) in [
        ("haiku", "claude-haiku-5-5", true),
        ("sonnet", "claude-sonnet-5-5", true),
        ("opus", "claude-opus-5-5", true),
        ("fable", "claude-fable-next", true),
        ("haiku", "claude-sonnet-5-5", false),
        ("claude-haiku-5-5", "claude-haiku-5-5", true),
        ("claude-haiku-5-5", "claude-haiku-5-6", false),
        ("haiku[1m]", "claude-haiku-5-5", false),
        ("haiku-extra", "claude-haiku-5-5", false),
        ("Haiku", "claude-haiku-5-5", false),
        ("", "claude-haiku-5-5", false),
        ("haiku", "haiku", false),
        ("haiku", "claude-haiku-", false),
        ("claude-", "claude-", false),
        ("claude-3-haiku-20240307", "claude-3-haiku-20240307", true),
        ("claude-3-haiku-20240307", "claude-3-haiku-20240308", false),
        ("claude-sonnet-5[1m]", "claude-sonnet-5[1m]", true),
        ("sonnet[1m]", "claude-sonnet-5[1m]", true),
        ("sonnet[1m]", "claude-sonnet-[1m]", false),
        ("sonnet[1m]", "claude-sonnet-5", false),
        ("haiku", "claude-haiku-5[1m]", false),
        ("claude-mythos-1[2m]", "claude-mythos-1[2m]", true),
        ("mythos[2m]", "claude-mythos-1[2m]", true),
        ("mythos", "claude-mythos-1[2m]", false),
        ("mythos[2m]", "claude-mythos-1[1m]", false),
        ("mythos[]", "claude-mythos-1", false),
    ] {
        assert_eq!(
            model_matches(requested, reported),
            expected,
            "{requested} / {reported}"
        );
    }
}

#[test]
fn configured_init_display_metadata_accepts_native_names_and_unknown_members() {
    for frame in [
        json!({"tools":[],"mcp_servers":[]}),
        json!({"tools":["Read", "mcp__claude.ai Gmail__search", "日本語 tool", ""],
            "mcp_servers":[{"name":"claude.ai Gmail","status":"connected","future":true},
                {"name":"claude.ai Claude Docs","status":"Needs authentication"},
                {"name":"Wörterbücher 日本語","status":"connected"}],
            "plugins":[{"name":"My plugin.v2 日本語"}], "slash_commands":["My command.v2"],
            "agents":["Research agent 日本語"],"skills":["My skill.v2"],"future":{"extra":[]}}),
    ] {
        init_metadata(&frame).unwrap();
    }
}

#[test]
fn configured_init_errors_name_fields_without_native_values() {
    for (frame, field) in [
        (json!({"tools":null,"mcp_servers":[]}), "system/init.tools"),
        (
            json!({"tools":[17],"mcp_servers":[]}),
            "system/init.tools[]",
        ),
        (
            json!({"tools":[],"mcp_servers":null}),
            "system/init.mcp_servers",
        ),
        (
            json!({"tools":[],"mcp_servers":[17]}),
            "system/init.mcp_servers[]",
        ),
        (
            json!({"tools":[],"mcp_servers":[{"name":17,"status":"secret-native-value"}]}),
            "system/init.mcp_servers[].name",
        ),
        (
            json!({"tools":[],"mcp_servers":[{"name":"secret-native-value","status":17}]}),
            "system/init.mcp_servers[].status",
        ),
        (
            json!({"tools":["x".repeat(4097)],"mcp_servers":[]}),
            "system/init.tools[]",
        ),
        (
            json!({"tools":vec!["x";4097],"mcp_servers":[]}),
            "system/init.tools",
        ),
    ] {
        let error = init_metadata(&frame).unwrap_err().into_failure();
        assert_eq!(error.code, "protocol_error");
        assert!(error.message.contains(field), "{error:?}");
        assert!(!error.message.contains("secret-native-value"));
    }
}

#[test]
fn configured_model_errors_name_both_identifiers() {
    use super::*;
    use crate::screening::user_cli::screen::Screen;
    let environment = crate::system::platform::Environment::default();
    let policy = configured::Policy::new(
        None,
        Arc::new(Screen::new(
            Provider::Claude,
            environment.clone(),
            Instant::now() + CONTROL_TIMEOUT,
        )),
        &environment,
    );
    for requested in ["", "haiku[1m]", "haiku-extra", "sonnet", "claude-haiku-5-6"] {
        let error = policy
            .model(
                &json!("claude-haiku-5-5"),
                &ModelSelection {
                    model: Some(requested.into()),
                    effort: None,
                },
            )
            .unwrap_err()
            .into_failure();
        assert_eq!(error.code, "unsupported_setting");
        assert!(
            error.message.contains(requested) && error.message.contains("claude-haiku-5-5"),
            "{error:?}"
        );
    }
}

#[test]
fn macscreen_overlay_keeps_main_model_and_team_lifecycle() {
    let launch = super::configured_overlay(super::launch(
        "ask",
        &super::ModelSelection {
            model: None,
            effort: None,
        },
        None,
        None,
        true,
    ));
    let index = launch.args.iter().position(|v| v == "--settings").unwrap();
    let overlay: serde_json::Value = serde_json::from_str(&launch.args[index + 1]).unwrap();
    assert_eq!(
        overlay,
        serde_json::json!({"env":{"CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS":"0"},"switchModelsOnFlag":false})
    );
    assert!(launch.args.iter().any(|v| v == "--no-session-persistence"));
    assert!(init_metadata(&serde_json::json!({"tools":["TeamCreate"],"mcp_servers":[]})).is_err());
}

#[test]
fn a_turn_the_cli_starts_itself_neither_ends_nor_fails_a_configured_run() {
    let result = |text: &str, extra: serde_json::Value| {
        let mut frame = json!({"type":"result", "session_id":"s", "subtype":"success",
            "is_error":false, "result":text});
        frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        frame
    };
    let assistant = |text: &str| {
        json!({"type":"assistant", "session_id":"s",
            "message":{"model":"claude-haiku-5-5", "content":[{"type":"text", "text":text}]}})
    };
    let mut turn = super::configured::Turn::default();
    turn.prompt = Some("prompt".into());
    let mut observe = |frame: &serde_json::Value| self::observe(&mut turn, frame);
    let origin = json!({"origin":{"kind":"task-notification"}});
    // Before the run's result, it is not the run's.
    assert!(observe(&result("early", origin.clone())).unwrap());
    assert!(!observe(&assistant("mine")).unwrap());
    assert!(!observe(&result("mine", json!({"user_message_uuid":"prompt"}))).unwrap());
    let init = json!({"type":"system", "subtype":"init", "session_id":"s"});
    assert!(!observe(&init).unwrap());
    assert!(observe(&assistant("later")).unwrap());
    assert!(observe(&result("later", origin.clone())).unwrap());
    let mut other = origin;
    other["user_message_uuid"] = json!("another");
    assert!(observe(&result("later", other)).unwrap());
    let late = result("changed", json!({"user_message_uuid":"prompt"}));
    assert!(observe(&late).is_err(), "a second result of the prompt contradicts the first");
}

#[test]
fn a_replayed_result_is_not_the_configured_runs_terminal() {
    let mut turn = super::configured::Turn::default();
    turn.prompt = Some("prompt".into());
    let replayed = json!({"type":"result", "session_id":"s", "subtype":"success", "is_error":false,
        "result":"old", "user_message_uuid":"prompt", "isReplay":true});
    observe(&mut turn, &replayed).unwrap();
    assert!(turn.terminal.is_none());
}
