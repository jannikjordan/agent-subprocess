//! Text that starts with "/" in a chat with the user's setup, where commands run.

use super::*;

const REFUSED: &str = "Claude Code took this text as a command it does not run here. The model did not see it. Put a word before the slash to send it as text.";
const SENTENCE: &str = "/compact isn't available in this environment.";

fn answer(text: &str) -> Value {
    send(json!({"type":"assistant","session_id":ID,"message":{"role":"assistant",
        "model":"claude-haiku-5-5","content":[{"type":"text","text":text}]}}))
}

fn refusal_result() -> Value {
    send(json!({"type":"result","subtype":"success","is_error":false,"session_id":ID,
        "num_turns":0,"result":SENTENCE}))
}

/// Send one message and collect its events through `turn_finished`.
fn turn(core: &mut Core, text: &str, command: &str) -> (Vec<String>, Value) {
    prompt(core, text, command);
    let mut answers = Vec::new();
    let finished = until(core, |frame| {
        if matches!(frame["kind"].as_str(), Some("answer_snapshot" | "answer_delta")) {
            answers.push(frame["data"]["text"].as_str().unwrap().to_owned());
        }
        frame["kind"] == "turn_finished"
    });
    (answers, finished["data"].clone())
}

#[test]
fn claude_refused_command_fails_the_turn_and_the_chat_goes_on() {
    let work = Workspace::new();
    let mut steps = initialize(None);
    steps.extend([
        user("/compact", "default"),
        init("default"),
        send(json!({"$template":"claude.command_refused"})),
        refusal_result(),
        user("hello", ID),
        init("default"),
        answer("Ready."),
        result(),
    ]);
    let script = work.script(steps, "manual", false);
    let mut core = work.open(&script, json!({}));
    session(&core, "awaiting_attestation", "ask");
    let (answers, data) = turn(&mut core, "/compact", "refused");
    assert_eq!(answers, Vec::<String>::new());
    assert_eq!(data["outcome"], "failed", "{data}");
    assert_eq!(data["error"], json!({"code":"invalid_request","message":REFUSED}));
    let (answers, data) = turn(&mut core, "hello", "next");
    assert_eq!(answers, ["Ready."]);
    assert_eq!(data["outcome"], "completed", "{data}");
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
}

#[test]
fn claude_other_slash_text_and_the_sentence_stay_as_they_are() {
    // A leading space, a user's skill, an unknown name, a command that runs,
    // a model that repeats the sentence and a CLI without the mark.
    let texts = [" /compact", "/my-skill now", "/no-such-command", "/compact", "quote it", "no mark"];
    let work = Workspace::new();
    let mut steps = initialize(None);
    for (number, text) in texts.iter().enumerate() {
        steps.push(user(text, if number == 0 { "default" } else { ID }));
        steps.push(init("default"));
        match *text {
            "/compact" => steps.push(send(json!({"$template":"claude.system_status"}))),
            "no mark" => steps.push(send(json!({"$template":"claude.command_refused",
                "local_command_outcome":null}))),
            "quote it" => steps.push(answer(SENTENCE)),
            _ => steps.push(answer("Ready.")),
        }
        steps.push(result());
    }
    let script = work.script(steps, "manual", false);
    let mut core = work.open(&script, json!({}));
    session(&core, "awaiting_attestation", "ask");
    for (number, text) in texts.iter().enumerate() {
        let (answers, data) = turn(&mut core, text, &format!("c{number}"));
        let expected: &[&str] = match *text {
            "/compact" | "no mark" => &[],
            "quote it" => &[SENTENCE],
            _ => &["Ready."],
        };
        assert_eq!(answers, expected, "{text}");
        assert_eq!(data["outcome"], "completed", "{text}: {data}");
    }
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
}

fn delta(text: &str) -> Value {
    send(json!({"type":"stream_event","session_id":ID,
        "event":{"type":"content_block_delta","delta":{"type":"text_delta","text":text}}}))
}

#[test]
fn claude_refusal_holds_back_the_answer_and_outlasts_a_failed_result() {
    let work = Workspace::new();
    let mut failed = refusal_result();
    failed["send"]["subtype"] = json!("error_during_execution");
    failed["send"]["is_error"] = json!(true);
    let mut steps = initialize(None);
    steps.extend([
        user("/compact", "default"),
        init("default"),
        send(json!({"$template":"claude.command_refused"})),
        delta("late"),
        answer("late"),
        failed,
        user("hello", ID),
        init("default"),
        answer("Ready."),
        result(),
    ]);
    let script = work.script(steps, "manual", false);
    let mut core = work.open(&script, json!({}));
    session(&core, "awaiting_attestation", "ask");
    let (answers, data) = turn(&mut core, "/compact", "refused");
    assert_eq!(answers, Vec::<String>::new());
    assert_eq!(data["error"], json!({"code":"invalid_request","message":REFUSED}), "{data}");
    let (answers, data) = turn(&mut core, "hello", "next");
    assert_eq!(answers, ["Ready."]);
    assert_eq!(data["outcome"], "completed", "{data}");
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
}

#[test]
fn claude_refusal_of_another_record_leaves_the_turn_alone() {
    let refusal = |member: &str, value: Value| {
        let mut step = send(json!({"$template":"claude.command_refused"}));
        step["send"][member] = value;
        step
    };
    // A foreign session, a replay, a sub-agent and a record before the init.
    let cases = [
        ("session_id", json!("00000000-0000-4000-8000-000000000bad")),
        ("isReplay", json!(true)),
        ("parent_tool_use_id", json!("parent")),
        ("agent_id", json!("agent")),
    ];
    let work = Workspace::new();
    let mut steps = initialize(None);
    for (number, (member, value)) in cases.iter().enumerate() {
        steps.push(user("/compact", if number == 0 { "default" } else { ID }));
        steps.push(init("default"));
        steps.push(refusal(member, value.clone()));
        steps.push(answer("Ready."));
        steps.push(result());
    }
    steps.extend([
        user("/compact", ID),
        send(json!({"$template":"claude.command_refused"})),
        init("default"),
        answer("Ready."),
        result(),
    ]);
    let script = work.script(steps, "manual", false);
    let mut core = work.open(&script, json!({}));
    session(&core, "awaiting_attestation", "ask");
    for number in 0..=cases.len() {
        let (answers, data) = turn(&mut core, "/compact", &format!("c{number}"));
        assert_eq!(answers, ["Ready."], "{number}");
        assert_eq!(data["outcome"], "completed", "{number}: {data}");
    }
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
}
