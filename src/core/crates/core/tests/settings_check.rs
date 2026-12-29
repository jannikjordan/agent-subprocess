//! The `check` frame against the built core: what it answers, what may follow
//! it, and that neither a check nor a refused run starts a CLI.

mod common;

use common::{Core, Launch, Line, TempDir, confined_env, fake_override, observations};
use serde_json::{Value, json};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(20);

fn start(root: &TempDir) -> Core {
    let core = Core::start(Launch {
        env: confined_env(&root.path, None, &[]),
        native_env: Vec::new(),
        gate: None,
        inherit: None,
    });
    let features = core.hello()["features"].clone();
    assert!(features.as_array().unwrap().iter().any(|name| name == "settings_check"));
    core
}

/// A `check` frame for a fresh run with these further settings.
fn check(settings: Value) -> Value {
    let mut selection = json!({"provider": "claude", "cwd": "work", "prompt": {"$present": true}});
    extend(&mut selection, settings);
    json!({"type": "check", "id": "asked", "operation": "run", "selection": selection})
}

fn extend(target: &mut Value, members: Value) {
    let target = target.as_object_mut().unwrap();
    target.extend(members.as_object().unwrap().clone());
}

/// A `run` frame for the fake CLI with these further members.
fn run(root: &TempDir, id: &str, members: Value) -> Value {
    let scenario = json!({"version": "2.1.400 (Claude Code)"});
    let mut frame = json!({
        "type": "run", "run_id": id, "provider": "claude", "cwd": root.path, "prompt": "Synthetic.",
        "permissions": "prompt_only", "deadline_seconds": 30,
        "executable": fake_override(&root.path, "claude", &scenario),
    });
    extend(&mut frame, members);
    frame
}

fn frame(core: &Core) -> Value {
    match core.next_line(LIMIT) {
        Some(Line::Frame(frame)) => frame,
        other => panic!("expected a frame, got {other:?}"),
    }
}

/// The exit code, after which the core wrote nothing further.
fn exit_code(core: &mut Core) -> Option<i32> {
    let code = core.wait_exit(LIMIT).expect("the core exits").code();
    assert!(matches!(core.next_line(LIMIT), Some(Line::Eof)));
    code
}

fn assert_no_cli_started(root: &TempDir) {
    let started = observations(&root.path.join("claude.observations.jsonl")).unwrap();
    assert!(started.is_empty(), "{started:?}");
}

#[test]
fn a_check_is_answered_and_ends_cleanly_at_the_end_of_input() {
    let root = TempDir::new("check-answer");
    let mut core = start(&root);
    core.send(&check(json!({})));
    core.close_stdin();
    assert_eq!(
        frame(&core),
        json!({"type": "checked", "id": "asked", "refusal": null, "control_lane": false})
    );
    assert_eq!(exit_code(&mut core), Some(0));
}

#[test]
fn a_refusal_names_every_field_and_the_control_lane() {
    let root = TempDir::new("check-refusal");
    let mut core = start(&root);
    core.send(&check(json!({"permissions": "user_cli"})));
    let answer = frame(&core);
    assert_eq!(answer["control_lane"], true);
    assert_eq!(
        answer["refusal"],
        json!({
            "raise_as": "setting", "code": "invalid_request", "reason": null, "tool": null,
            "remedy": null, "message": answer["refusal"]["message"],
        })
    );
    core.close_stdin();
    assert_eq!(exit_code(&mut core), Some(0));
}

#[test]
fn a_launcher_beside_the_selection_changes_no_answer_and_is_not_opened() {
    let root = TempDir::new("check-launcher");
    let secret = "/synthetic-secret/launcher";
    for settings in [json!({}), json!({"permissions": "user_cli"}), json!({"max_turns": 3})] {
        let answers = [None, Some(json!([secret, "argument"]))].map(|launcher| {
            let mut request = check(settings.clone());
            if let Some(launcher) = launcher {
                request["executable"] = launcher;
            }
            let mut core = start(&root);
            core.send(&request);
            core.close_stdin();
            let answer = frame(&core);
            assert_eq!(exit_code(&mut core), Some(0), "{settings}");
            answer
        });
        assert_eq!(answers[0], answers[1], "{settings}");
        assert!(!answers[1].to_string().contains("synthetic-secret"));
    }
    let mut chat = check_chat(json!({}));
    chat["executable"] = json!([secret]);
    let mut core = start(&root);
    core.send(&chat);
    core.close_stdin();
    assert_eq!(frame(&core)["refusal"], Value::Null);
    assert_eq!(exit_code(&mut core), Some(0));
}

#[test]
fn only_one_request_of_the_same_id_may_follow() {
    let root = TempDir::new("check-follow");
    for next in [
        check(json!({})),
        run(&root, "another", json!({})),
        json!({"type": "list_providers", "deadline_seconds": 30}),
        json!({"type": "cancel"}),
    ] {
        let mut core = start(&root);
        core.send(&check(json!({})));
        assert_eq!(frame(&core)["type"], "checked");
        core.send(&next);
        assert_eq!(exit_code(&mut core), Some(2), "{next}");
    }
    assert_no_cli_started(&root);
}

/// A readable check but for this launcher.
fn with_launcher(launcher: Value) -> String {
    let mut request = check(json!({}));
    request["executable"] = launcher;
    request.to_string()
}

#[test]
fn a_check_the_core_cannot_read_completely_is_no_check() {
    let root = TempDir::new("check-unreadable");
    let mut unknown_member = check(json!({}));
    unknown_member["checked"] = json!(true);
    let mut other_operation = check(json!({}));
    other_operation["operation"] = json!("list_providers");
    // A chat has no prompt.
    let mut run_setting = check(json!({}));
    run_setting["operation"] = json!("open_session");
    let mut bad_id = check(json!({}));
    bad_id["id"] = json!("no id");
    let repeated = check(json!({})).to_string().replace("\"id\":", "\"id\":\"asked\",\"id\":");
    let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
    let nested = check(json!({"tags": "deep"})).to_string().replace("\"deep\"", &deep);
    let oversized = check(json!({"model": "x".repeat(9 * 1024 * 1024)}));
    let lines = [
        unknown_member.to_string(),
        other_operation.to_string(),
        run_setting.to_string(),
        bad_id.to_string(),
        check(json!({"sudo": true})).to_string(),
        with_launcher(json!("cli")),
        with_launcher(json!([])),
        with_launcher(json!([""])),
        with_launcher(json!(["cli", 1])),
        with_launcher(json!(null)),
        check(json!({"model": {"$other": 1}})).to_string(),
        check(json!({"model": {"$text": "m", "extra": 1}})).to_string(),
        check(json!({"cwd": {"$path": "w", "images": true}})).to_string(),
        repeated,
        nested,
        oversized.to_string(),
    ];
    for line in lines {
        let mut core = start(&root);
        // The core may stop reading an oversized line.
        let _ = core.send_raw(format!("{line}\n").as_bytes());
        let shown = line.chars().take(120).collect::<String>();
        assert_eq!(exit_code(&mut core), Some(2), "{shown}");
    }
}

#[test]
fn a_long_value_is_judged_and_never_returned() {
    let root = TempDir::new("check-long");
    let mut core = start(&root);
    let secret = "synthetic-secret ".repeat(3000);
    core.send(&check(json!({"permissions": secret, "output_schema": {"$present": true}})));
    let answer = frame(&core);
    assert_eq!(answer["refusal"]["code"], "invalid_request");
    assert!(!answer.to_string().contains("synthetic-secret"));
    core.close_stdin();
    assert_eq!(exit_code(&mut core), Some(0));
}

/// The settings of a check and of the run that carries the same ones.
fn refused_settings() -> Vec<(Value, Value)> {
    let same = |settings: Value| (settings.clone(), settings);
    let thresholds = json!({"max_used_percent": {"$pairs": [["session", 50]]}, "session": "persistent"});
    vec![
        same(json!({"permissions": "workspace_read", "max_turns": 3.0})),
        same(json!({"permissions": "user_cli", "workspace_trusted": false})),
        same(json!({"approval_timeout_seconds": 5})),
        same(json!({"resume_session_id": "00000000-0000-4000-8000-000000000001", "answer_deltas": true})),
        same(json!({"native_tools": ["sub_agents"]})),
        (thresholds, json!({"max_used_percent": {"session": 50}, "session": "persistent"})),
        same(json!({"system_prompt": "Synthetic house rules"})),
    ]
}

#[test]
fn what_a_check_refuses_the_run_refuses_too_and_starts_no_cli() {
    let root = TempDir::new("check-agrees");
    for (selection, members) in refused_settings() {
        let mut core = start(&root);
        core.send(&check(selection));
        let refusal = frame(&core)["refusal"].clone();
        assert!(refusal.is_object(), "{members}");
        core.send(&run(&root, "asked", members.clone()));
        let after_check = result(&core);
        assert_eq!(after_check["status"], "failed", "{members}");
        // Off macOS no route takes a turn limit, so a run names that first.
        let route_first = members.get("max_turns").is_some() && !cfg!(target_os = "macos");
        for key in ["code", "message"].into_iter().filter(|_| !route_first) {
            assert_eq!(after_check["error"][key], refusal[key], "{members}");
        }
        core.close_stdin();
        assert_eq!(exit_code(&mut core), Some(0));

        // An older SDK sends the run alone and gets the same answer.
        let mut core = start(&root);
        core.send(&run(&root, "asked", members.clone()));
        assert_eq!(result(&core), after_check, "{members}");
    }
    assert_no_cli_started(&root);
}

fn result(core: &Core) -> Value {
    loop {
        let frame = frame(core);
        if frame["type"] == "finished" {
            return frame["result"].clone();
        }
    }
}

#[test]
fn an_accepted_check_allows_no_other_run() {
    let root = TempDir::new("check-changed");
    let mut core = start(&root);
    core.send(&check(json!({})));
    assert_eq!(frame(&core)["refusal"], Value::Null);
    core.send(&run(&root, "asked", json!({"permissions": "user_cli", "workspace_trusted": false})));
    assert_eq!(result(&core)["error"]["code"], "invalid_request");
    assert_no_cli_started(&root);
}

#[test]
fn the_answer_arrives_although_a_bad_frame_follows_at_once() {
    let root = TempDir::new("check-pipelined");
    for _ in 0..20 {
        let mut core = start(&root);
        let _ = core.send_raw(format!("{}\nnot a frame\n", check(json!({}))).as_bytes());
        assert_eq!(frame(&core)["type"], "checked");
        assert_eq!(exit_code(&mut core), Some(2));
    }
}

/// A `check` frame for a `user_cli` chat with these further settings.
fn check_chat(settings: Value) -> Value {
    let mut selection = json!({"provider": "claude", "cwd": "work", "workspace_trusted": true});
    extend(&mut selection, settings);
    json!({"type": "check", "id": "asked", "operation": "open_session", "selection": selection})
}

/// An `open_session` frame for the fake CLI with these further members.
fn open_session(root: &TempDir, id: &str, members: Value) -> Value {
    let scenario = json!({"version": "2.1.400 (Claude Code)"});
    let mut frame = json!({
        "type": "open_session", "session_ref": id, "provider": "claude", "cwd": root.path,
        "permissions": "user_cli", "workspace_trusted": true, "approval_mode": "ask",
        "executable": fake_override(&root.path, "claude", &scenario),
    });
    extend(&mut frame, members);
    frame
}

/// The settings of a chat check and the members of the frame that carries the
/// same ones, each a refusal.
fn refused_chats() -> Vec<(Value, Value)> {
    let same = |settings: Value| (settings.clone(), settings);
    vec![
        same(json!({"workspace_trusted": false})),
        same(json!({"permissions": "prompt_only"})),
        same(json!({"approval_mode": "full_access"})),
        same(json!({"approval_mode": "unheard_of"})),
        same(json!({"approval_policy": "auto_approve"})),
        same(json!({"session": "ephemeral", "title": "Synthetic"})),
        same(json!({"native_tools": ["web_search"]})),
        same(json!({"system_prompt": "Synthetic house rules"})),
        same(json!({"model": "bad model"})),
        same(json!({"effort": ""})),
        same(json!({"env_passthrough": ["DO_NOT_TRACK"]})),
    ]
}

#[test]
fn what_a_chat_check_refuses_the_open_session_refuses_and_starts_no_cli() {
    let root = TempDir::new("check-chat-agrees");
    for (selection, members) in refused_chats() {
        let mut core = start(&root);
        core.send(&check_chat(selection));
        let answer = frame(&core);
        assert_eq!(answer["control_lane"], false);
        let refusal = answer["refusal"].clone();
        assert!(refusal.is_object(), "{members}");
        core.send(&open_session(&root, "asked", members.clone()));
        let after_check = session_result(&core);
        assert_eq!(after_check["status"], "failed", "{members}");
        for key in ["code", "message"] {
            assert_eq!(after_check["error"][key], refusal[key], "{members}");
        }
        core.close_stdin();
        assert_eq!(exit_code(&mut core), Some(0));

        // An older SDK opens without a check and gets the same answer.
        let mut core = start(&root);
        core.send(&open_session(&root, "asked", members.clone()));
        assert_eq!(session_result(&core), after_check, "{members}");
    }
    assert_no_cli_started(&root);
}

fn session_result(core: &Core) -> Value {
    loop {
        let frame = frame(core);
        if frame["type"] == "finished" {
            return frame["session"].clone();
        }
    }
}

#[test]
fn an_accepted_chat_check_allows_no_other_settings() {
    let root = TempDir::new("check-chat-changed");
    let mut core = start(&root);
    core.send(&check_chat(json!({})));
    assert_eq!(frame(&core)["refusal"], Value::Null);
    core.send(&open_session(&root, "asked", json!({"approval_mode": "full_access"})));
    assert_eq!(session_result(&core)["error"]["code"], "permission_denied");
    assert_no_cli_started(&root);
}

#[test]
fn only_the_checked_kind_of_request_with_the_same_id_may_follow() {
    let root = TempDir::new("check-chat-follow");
    for (asked, next) in [
        (check_chat(json!({})), run(&root, "asked", json!({}))),
        (check_chat(json!({})), open_session(&root, "another", json!({}))),
        (check_chat(json!({})), check_chat(json!({}))),
        (check(json!({})), open_session(&root, "asked", json!({}))),
    ] {
        let mut core = start(&root);
        core.send(&asked);
        assert_eq!(frame(&core)["type"], "checked");
        core.send(&next);
        assert_eq!(exit_code(&mut core), Some(2), "{next}");
    }
    // The end of input after the answer is a clean exit.
    let mut core = start(&root);
    core.send(&check_chat(json!({})));
    core.close_stdin();
    assert_eq!(frame(&core)["type"], "checked");
    assert_eq!(exit_code(&mut core), Some(0));
    assert_no_cli_started(&root);
}

/// The check and the session of one chat with a policy no evidence qualifies,
/// in a core with these further variables and without those dropped.
fn disabled_policy(root: &TempDir, launcher: &[String], dropped: &str) -> (Value, Value) {
    let hook = (
        "AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI".to_owned(),
        common::fake_cli().to_string_lossy().into_owned(),
    );
    let mut env = confined_env(&root.path, None, &[hook]);
    env.retain(|(name, _)| name != dropped);
    let mut core = Core::start(Launch {
        env,
        native_env: Vec::new(),
        gate: None,
        inherit: None,
    });
    core.hello();
    let settings = json!({"approval_policy": "auto_approve", "session": "ephemeral"});
    let mut asked = check_chat(settings.clone());
    asked["executable"] = json!(launcher);
    core.send(&asked);
    let refusal = frame(&core)["refusal"].clone();
    let mut opened = open_session(root, "asked", settings);
    opened["executable"] = json!(launcher);
    core.send(&opened);
    core.close_stdin();
    (refusal, session_result(&core)["error"].clone())
}

#[test]
fn the_test_fixture_opens_a_policy_cell_for_the_check_and_its_session_alike() {
    let root = TempDir::new("check-chat-fixture");
    let fixture = open_session(&root, "asked", json!({}))["executable"].clone();
    let fixture: Vec<String> = serde_json::from_value(fixture).unwrap();
    let other = vec![fixture[1].clone(), fixture[1].clone()];
    let policy_refusal = |refusal: &Value, error: &Value| {
        assert!(refusal.is_object(), "{error}");
        for key in ["code", "message"] {
            assert_eq!(error[key], refusal[key]);
        }
    };
    let (refusal, error) = disabled_policy(&root, &fixture, "");
    // Release builds, and a release core under test, have no hooks.
    if cfg!(debug_assertions) && common::release_core().is_none() {
        assert_eq!(refusal, Value::Null);
        assert_ne!(error["code"], "unsupported_setting", "{error}");
    } else {
        policy_refusal(&refusal, &error);
    }
    for (launcher, dropped) in [
        (&fixture, "AGENT_SUBPROCESS_CORE_TEST_CONFINE"),
        (&other, ""),
    ] {
        let (refusal, error) = disabled_policy(&root, launcher, dropped);
        policy_refusal(&refusal, &error);
    }
}

#[test]
fn an_open_session_without_a_required_member_is_no_session_and_starts_no_cli() {
    let root = TempDir::new("check-chat-required");
    for member in ["permissions", "workspace_trusted", "approval_mode"] {
        let mut incomplete = open_session(&root, "asked", json!({}));
        assert!(incomplete.as_object_mut().unwrap().remove(member).is_some());
        let mut core = start(&root);
        core.send(&incomplete);
        let error = session_result(&core)["error"].clone();
        assert_eq!(error["code"], "invalid_request", "{member}");
        assert_eq!(error["message"], "The SDK sent an invalid protocol frame.", "{member}");
    }
    // A broken shape answers before any setting is judged.
    let broken = json!({"model": "bad model", "executable": "not-a-list"});
    let mut core = start(&root);
    core.send(&open_session(&root, "asked", broken));
    let message = session_result(&core)["error"]["message"].clone();
    assert_eq!(message, "The SDK sent an invalid protocol frame.");
    assert_no_cli_started(&root);
}
