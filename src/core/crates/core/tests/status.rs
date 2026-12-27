//! The `feature_status` frame against the built core: one question per process,
//! then only the end of input, and no CLI is started.

mod common;

use common::{Core, Launch, Line, TempDir, confined_env, observations};
use serde_json::{Value, json};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(20);

/// A core whose only CLI records every start.
fn start(root: &TempDir) -> Core {
    let core = Core::start(Launch {
        env: confined_env(&root.path, None, &[]),
        native_env: Vec::new(),
        gate: None,
        inherit: None,
    });
    let features = core.hello()["features"].clone();
    assert!(features.as_array().unwrap().iter().any(|name| name == "feature_status"));
    core
}

fn question(query: Value) -> Value {
    json!({
        "type": "feature_status", "id": "asked", "query": query,
        "facts": {"provider": "claude"}, "core_features": [],
    })
}

fn run_query(native_tools: Value) -> Value {
    json!({
        "operation": "run", "permissions": "prompt_only", "session": null, "resume": false,
        "selected": [], "approval_mode": "ask", "native_tools": native_tools,
    })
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

/// Ask one question, close the input and take the answer.
fn answered(label: &str, query: Value) -> Value {
    let root = TempDir::new(label);
    let mut core = start(&root);
    core.send(&question(query));
    core.close_stdin();
    let answer = frame(&core);
    assert_eq!(exit_code(&mut core), Some(0));
    let started = observations(&root.path.join("claude.observations.jsonl")).unwrap();
    assert!(started.is_empty(), "{started:?}");
    answer
}

#[test]
fn a_question_is_answered_and_ends_cleanly_at_the_end_of_input() {
    let answer = answered("status-auth", json!({"operation": "auth"}));
    assert_eq!(answer["type"], "status");
    assert_eq!(answer["id"], "asked");
    assert_eq!(answer["refusal"], Value::Null);
    assert_eq!(answer["features"].as_array().unwrap().len(), 6);
}

#[test]
fn native_tools_no_request_can_name_are_refused_in_the_answer() {
    let answer = answered("status-tools", run_query(json!(["bogus"])));
    assert_eq!(answer["refusal"]["raise_as"], "setting");
    assert_eq!(answer["refusal"]["tool"], "native_tools");
    assert_eq!(answer["features"], json!([]));
}

#[test]
fn anything_after_the_question_ends_the_core_with_a_frame_error() {
    let root = TempDir::new("status-second");
    let mut core = start(&root);
    core.send(&question(json!({"operation": "auth"})));
    assert_eq!(frame(&core)["type"], "status");
    core.send(&question(json!({"operation": "auth"})));
    assert_eq!(exit_code(&mut core), Some(2));
}

#[test]
fn a_refused_fact_reaches_no_output() {
    const MARK: &str = "zz_marked_value";
    let root = TempDir::new("status-marked");
    let mut core = start(&root);
    let mut asked = question(json!({"operation": "auth"}));
    asked["facts"]["auth_status"] = json!(MARK);
    core.send(&asked);
    assert_eq!(exit_code(&mut core), Some(2));
    let said = core.stderr_text();
    assert!(!said.contains(MARK), "{said}");
}

#[test]
fn a_malformed_question_gets_no_answer() {
    let mut unknown_member = question(json!({"operation": "auth"}));
    unknown_member["other"] = json!(1);
    let mut unknown_fact = question(json!({"operation": "auth"}));
    unknown_fact["facts"]["other"] = json!(1);
    let mut unknown_name = run_query(json!([]));
    unknown_name["selected"] = json!(["other"]);
    let chats = json!({"operation": "interactive"});
    for (index, asked) in [unknown_member, unknown_fact, question(unknown_name), question(chats)]
        .into_iter()
        .enumerate()
    {
        let root = TempDir::new(&format!("status-malformed-{index}"));
        let mut core = start(&root);
        core.send(&asked);
        assert_eq!(exit_code(&mut core), Some(2), "{asked}");
    }
}
