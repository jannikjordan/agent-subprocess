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
        if number == 0 {
            steps.push(init("default"));
        }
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
