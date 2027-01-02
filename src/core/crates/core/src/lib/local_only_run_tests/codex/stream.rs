//! Live text of a restricted Codex run: the isolated thread publishes the
//! deltas of its own answer, with "local calls only" and without it.

use super::*;
use crate::run::operation::MAX_ANSWER_BYTES;

fn in_turn(method: &str, extra: Value) -> Value {
    let mut params = json!({"threadId":THREAD, "turnId":TURN});
    params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    notify(method, params)
}

fn item(method: &str, id: &str, phase: Option<&str>, text: &str) -> Value {
    let mut item = json!({"type":"agentMessage", "id":id, "text":text});
    if let Some(phase) = phase {
        item["phase"] = json!(phase);
    }
    in_turn(method, json!({"item":item}))
}

fn delta(id: &str, text: &str) -> Value {
    in_turn("item/agentMessage/delta", json!({"itemId":id, "delta":text}))
}

/// A server whose turn sends `messages` between its start and its end.
fn writes(mut server: Server, messages: Vec<Value>) -> Server {
    let mut turn = vec![server.turn[0].clone()];
    turn.extend(messages);
    turn.push(turn_ended("completed", Value::Null));
    server.turn = turn;
    server
}

fn one_message(server: Server) -> Server {
    writes(server, vec![
        item("item/started", "a", Some("final_answer"), ""),
        delta("a", "Dra"),
        delta("a", "ft"),
        item("item/completed", "a", Some("final_answer"), "Final"),
    ])
}

/// As `run`, with or without the mode, and with the events of the answer.
async fn heard(fake: &Fake, server: &Server, extra: Value, local_only: bool) -> (Value, Vec<(String, String)>) {
    server.install(fake);
    if !local_only {
        without_first(fake);
    }
    let mut frame = json!({"provider":"codex", "answer_deltas":true});
    frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let (result, events) = dispatch_heard(fake, run_frame(fake, &frame), local_only).await;
    let texts = events.iter()
        .filter_map(|frame| {
            let event = frame;
            let kind = event["kind"].as_str().filter(|kind| kind.starts_with("answer_"))?;
            Some((kind.to_owned(), event["text"].as_str().unwrap_or_default().to_owned()))
        })
        .collect();
    (result, texts)
}

fn texts(events: &[(String, String)]) -> Vec<(&str, &str)> {
    events.iter().map(|(kind, text)| (kind.as_str(), text.as_str())).collect()
}

const LIVE: [(&str, &str); 3] =
    [("answer_delta", "Dra"), ("answer_delta", "ft"), ("answer_snapshot", "Final")];

#[tokio::test]
async fn a_run_streams_its_answer_with_and_without_the_mode() {
    for local_only in [true, false] {
        let fake = host();
        let (result, events) = heard(&fake, &one_message(Server::new()), json!({}), local_only).await;
        assert_eq!(result["status"], "succeeded", "{local_only}: {result}");
        assert_eq!(result["text"], "Final", "the completed item wins over its deltas");
        assert_eq!(texts(&events), LIVE, "{local_only}");
        assert_eq!(sent(&fake, "thread/start")[0]["environments"], json!([]));
        let session = fake.observations().into_iter()
            .filter(|row| row["kind"] == "session" && row["argv"].is_array())
            .last()
            .unwrap();
        assert_eq!(session["env"]["CODEX_EXEC_SERVER_URL"], "none", "{local_only}");
    }
}

#[tokio::test]
async fn a_kept_chat_streams_and_so_does_its_resume() {
    for local_only in [true, false] {
        let fake = host();
        let kept = json!({"session":"persistent"});
        let (first, events) = heard(&fake, &one_message(Server::new().kept()), kept, local_only).await;
        assert_eq!(first["status"], "succeeded", "{local_only}: {first}");
        assert_eq!(texts(&events), LIVE);
        let resumed = json!({"session":"persistent", "resume_session_id":THREAD});
        let (second, events) = heard(&fake, &one_message(Server::resumed()), resumed, local_only).await;
        assert_eq!(second["status"], "succeeded", "{local_only}: {second}");
        assert_eq!(texts(&events), LIVE);
        assert_eq!(entries(&fake).len(), usize::from(local_only));
    }
}

#[tokio::test]
async fn commentary_is_never_shown() {
    let fake = host();
    let server = writes(Server::new(), vec![
        item("item/started", "c", Some("commentary"), ""),
        delta("c", "thinking aloud"),
        item("item/completed", "c", Some("commentary"), "thinking aloud"),
        item("item/started", "a", Some("final_answer"), ""),
        delta("a", "one"),
        item("item/completed", "a", Some("final_answer"), "one"),
    ]);
    let (result, events) = heard(&fake, &server, json!({}), true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(texts(&events), [("answer_delta", "one"), ("answer_snapshot", "one")]);
}

/// Two answers make none, and the app saw the second one replace the first.
#[tokio::test]
async fn a_second_answer_empties_the_text() {
    let fake = host();
    let server = writes(Server::new(), vec![
        item("item/started", "a", Some("final_answer"), ""),
        delta("a", "one"),
        item("item/completed", "a", Some("final_answer"), "one"),
        item("item/started", "b", Some("final_answer"), ""),
        delta("b", "two"),
        item("item/completed", "b", Some("final_answer"), "two"),
    ]);
    let (result, events) = heard(&fake, &server, json!({}), true).await;
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(texts(&events), [("answer_delta", "one"), ("answer_snapshot", ""), ("answer_delta", "two")]);
}

/// Such an item can still turn out to be commentary.
#[tokio::test]
async fn a_message_without_a_phase_shows_only_its_completion() {
    let fake = host();
    let server = writes(Server::new(), vec![
        item("item/started", "a", None, ""),
        delta("a", "thinking aloud"),
        item("item/completed", "a", None, "Final"),
    ]);
    let (result, events) = heard(&fake, &server, json!({}), true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(texts(&events), [("answer_snapshot", "Final")]);
}

/// The turn starts and writes before Codex has answered `turn/start`.
fn ahead_of_the_reply() -> Server {
    let mut server = Server::new();
    server.early = vec![
        server.turn.remove(0),
        item("item/started", "a", Some("final_answer"), ""),
        delta("a", "Dra"),
        delta("a", "ft"),
    ];
    server.turn = vec![
        item("item/completed", "a", Some("final_answer"), "Final"),
        turn_ended("completed", Value::Null),
    ];
    server
}

#[tokio::test]
async fn text_before_the_turn_is_confirmed_waits_for_the_reply() {
    let fake = host();
    let (result, events) = heard(&fake, &ahead_of_the_reply(), json!({}), true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    // The held pieces leave as one.
    assert_eq!(texts(&events), [("answer_delta", "Draft"), ("answer_snapshot", "Final")]);

    // The reply names another turn, so none of the text ever leaves.
    let fake = host();
    let mut script = ahead_of_the_reply().script();
    let reply = script.iter_mut().find(|step| step["send"]["result"]["turn"].is_object()).unwrap();
    reply["send"]["result"]["turn"]["id"] = json!("another");
    install_script(&fake, script);
    let frame = run_frame(&fake, &json!({"provider":"codex", "answer_deltas":true}));
    let (result, events) = dispatch_heard(&fake, frame, true).await;
    assert_eq!(result["status"], "failed", "{result}");
    assert!(events.iter().all(|event| event["kind"] != "answer_delta"), "{events:?}");
}

/// Without the mode the run takes the same proof, which a managed layer fails.
#[tokio::test]
async fn a_managed_layer_ends_the_run_before_the_prompt() {
    let fake = host();
    let mut server = Server::new();
    server.layers = json!([{"name":{"type":"sessionFlags"}},
        {"name":{"type":"legacyManagedConfigTomlFromFile"}}]);
    let (result, events) = heard(&fake, &server, json!({}), false).await;
    assert_eq!(result["error"]["code"], "unsupported_setting", "{result}");
    assert!(sent(&fake, "turn/start").is_empty());
    assert!(events.is_empty(), "{events:?}");
}

#[tokio::test]
async fn an_answer_without_deltas_is_its_snapshot() {
    let fake = host();
    let (result, events) = heard(&fake, &Server::new(), json!({}), true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(texts(&events), [("answer_snapshot", ANSWERED)]);
}

#[tokio::test]
async fn a_run_that_asks_for_no_live_text_publishes_none() {
    let fake = host();
    let extra = json!({"answer_deltas":false});
    let (result, events) = heard(&fake, &one_message(Server::new()), extra, true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(texts(&events), [("answer_snapshot", "Final")]);
}

#[tokio::test]
async fn a_delta_of_another_thread_turn_or_item_publishes_nothing() {
    let foreign = |thread: &str, turn: &str, id: &str| {
        notify("item/agentMessage/delta",
            json!({"threadId":thread, "turnId":turn, "itemId":id, "delta":"foreign"}))
    };
    let cases = [
        ("thread", foreign("other", TURN, "a")),
        ("turn", foreign(THREAD, "other", "a")),
        ("item", foreign(THREAD, TURN, "other")),
    ];
    for (name, message) in cases {
        let fake = host();
        let server = writes(Server::new(), vec![item("item/started", "a", Some("final_answer"), ""), message]);
        let (result, events) = heard(&fake, &server, json!({}), true).await;
        assert_eq!(result["error"]["code"], "protocol_error", "{name}: {result}");
        assert!(events.is_empty(), "{name}: {events:?}");
    }
}

#[tokio::test]
async fn a_delta_before_the_proof_keeps_the_prompt_back() {
    for local_only in [true, false] {
        let fake = host();
        let mut server = Server::new();
        server.held = vec![delta("a", "early")];
        let (result, events) = heard(&fake, &server, json!({}), local_only).await;
        let code = if local_only { "local_only_refused" } else { "unsupported_setting" };
        assert_eq!(result["error"]["code"], code, "{result}");
        assert!(events.is_empty() && sent(&fake, "turn/start").is_empty());
    }
}

#[tokio::test]
async fn without_the_mode_a_refusal_names_what_asked_for_the_thread() {
    let fake = host();
    let mut server = Server::new();
    server.requirements = json!({"requirements":{"allowedSandboxModes":["read-only"]}});
    let (result, _) = heard(&fake, &server, json!({}), false).await;
    assert_eq!(result["error"]["code"], "unsupported_setting", "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("answer_deltas=True was refused, because it runs on the isolated thread"),
        "{message}");
    assert!(message.ends_with("managed requirements, which the mode does not accept."), "{message}");
    assert!(sent(&fake, "turn/start").is_empty());
}

#[tokio::test]
async fn live_text_takes_no_output_schema() {
    let fake = host();
    let schema = json!({"type":"object", "properties":{}, "required":[], "additionalProperties":false});
    let (result, _) = heard(&fake, &Server::new(), json!({"output_schema":schema}), false).await;
    assert_eq!(result["error"]["code"], "unsupported_setting", "{result}");
    assert!(fake.observations().is_empty(), "nothing may start");
}

/// An answer of five quarters of the output budget.
fn over_the_budget() -> Vec<Value> {
    // The fake writes out `$repeat`: a scenario is too small to hold the text.
    let part = json!({"$repeat":"x", "count":MAX_ANSWER_BYTES / 4});
    // Only `emit` writes `$repeat` out.
    let large = json!({"emit":in_turn("item/agentMessage/delta", json!({"itemId":"a", "delta":part}))["send"]});
    let mut messages = vec![item("item/started", "a", Some("final_answer"), "")];
    messages.extend((0..5).map(|_| large.clone()));
    messages
}

#[tokio::test]
async fn live_text_over_the_output_budget_ends_the_run() {
    let fake = host();
    let server = writes(Server::new(), over_the_budget());
    let (result, events) = heard(&fake, &server, json!({}), true).await;
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["error"]["code"], "protocol_error", "{result}");
    assert_eq!(result["error"]["message"], "The CLI exceeded the 4 MiB answer limit.", "{result}");
    assert_eq!(events.len(), 4, "{}", events.len());
}

/// Codex never answers `turn/start`, so the text stays held.
#[tokio::test]
async fn held_text_over_the_output_budget_ends_the_run() {
    let fake = host();
    let mut server = Server::new();
    server.early = std::iter::once(server.turn[0].clone()).chain(over_the_budget()).collect();
    let mut script = server.script();
    let reply = script.iter().position(|step| step["send"]["result"]["turn"].is_object()).unwrap();
    script[reply] = json!({"sleep_ms":60000});
    install_script(&fake, script);
    let frame = run_frame(&fake, &json!({"provider":"codex", "answer_deltas":true, "deadline_seconds":8.0}));
    let (result, events) = dispatch_heard(&fake, frame, true).await;
    assert_eq!(result["error"]["message"], "The CLI exceeded the 4 MiB answer limit.", "{result}");
    assert!(events.iter().all(|event| event["kind"] != "answer_delta"), "{}", events.len());
}

#[tokio::test]
async fn a_deadline_between_deltas_ends_the_run_with_what_was_written() {
    let fake = host();
    let mut server = writes(Server::new(), vec![item("item/started", "a", Some("final_answer"), ""), delta("a", "Dra")]);
    server.turn.pop();
    server.turn.push(json!({"sleep_ms":60000}));
    let (result, events) = heard(&fake, &server, json!({"deadline_seconds":6.0}), true).await;
    assert_eq!(result["status"], "timed_out", "{result}");
    assert_eq!(texts(&events), [("answer_delta", "Dra")]);
}

/// The app cancels while Codex is writing, once with nobody reading a long text.
#[tokio::test]
async fn a_cancel_between_deltas_ends_the_run() {
    for (written, local_only) in [(1, true), (1, false), (2000, true)] {
        let fake = host();
        let mut messages = vec![item("item/started", "a", Some("final_answer"), "")];
        messages.extend((0..written).map(|_| delta("a", "x")));
        let mut server = writes(Server::new(), messages);
        server.turn.pop();
        server.turn.push(json!({"sleep_ms":60000}));
        server.install(&fake);
        if !local_only {
            without_first(&fake);
        }
        let frame = run_frame(&fake, &json!({"provider":"codex", "answer_deltas":true}));
        let cancel = received(&fake, "turn/start", Duration::from_secs(2));
        let (result, events) = dispatch_cancelling(&fake, frame, local_only, cancel).await;
        assert_eq!(result["status"], "cancelled", "{written} {local_only}: {result}");
        assert!(events.iter().any(|event| event["kind"] == "answer_delta"), "{events:?}");
    }
}

/// The app reads nothing until the run ends.
#[tokio::test]
async fn many_deltas_that_nobody_reads_keep_the_final_answer() {
    let fake = host();
    let mut messages = vec![item("item/started", "a", Some("final_answer"), "")];
    messages.extend((0..2000).map(|_| delta("a", "x")));
    messages.push(item("item/completed", "a", Some("final_answer"), "Final"));
    let (result, events) = heard(&fake, &writes(Server::new(), messages), json!({}), true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["text"], "Final");
    assert_eq!(events.last().map(|(kind, text)| (kind.as_str(), text.as_str())), Some(("answer_snapshot", "Final")));
}

/// Give the installed CLI the release before the floor of the isolated thread.
pub(super) fn age(fake: &Fake) {
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["version"] = json!("codex-cli 0.179.0");
    fs::write(path, scenario.to_string()).unwrap();
}

#[tokio::test]
async fn an_older_codex_streams_nothing_on_the_isolated_thread() {
    for local_only in [true, false] {
        let fake = host();
        age(&fake);
        let (result, _) = heard(&fake, &Server::new(), json!({}), local_only).await;
        assert_eq!(result["status"], "failed", "{result}");
        let message = result["error"]["message"].as_str().unwrap();
        assert!(message.contains("0.180.0"), "{message}");
        assert!(sent(&fake, "thread/start").is_empty(), "{local_only}");
    }
}

#[tokio::test]
async fn held_text_of_a_replaced_message_never_leaves() {
    let fake = host();
    let mut server = Server::new();
    server.early = vec![
        server.turn[0].clone(),
        item("item/started", "a", Some("final_answer"), ""),
        delta("a", "one"),
        item("item/started", "b", Some("final_answer"), ""),
        delta("b", "two"),
        delta("b", ""),
    ];
    server.turn = vec![
        item("item/completed", "a", Some("final_answer"), "one"),
        item("item/completed", "b", Some("final_answer"), "two"),
        turn_ended("completed", Value::Null),
    ];
    let (result, events) = heard(&fake, &server, json!({}), true).await;
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(texts(&events), [("answer_delta", "two")]);
}

/// Text went by the first phase, so another one contradicts it.
#[tokio::test]
async fn a_message_that_changes_its_phase_ends_the_run() {
    let messages = || vec![
        item("item/started", "a", Some("final_answer"), ""),
        delta("a", "aloud"),
        item("item/completed", "a", Some("commentary"), "aloud"),
    ];
    for confirmed in [false, true] {
        let fake = host();
        let server = if confirmed {
            writes(Server::new(), messages())
        } else {
            let mut server = Server::new();
            server.early = std::iter::once(server.turn[0].clone()).chain(messages()).collect();
            server.turn = vec![turn_ended("completed", Value::Null)];
            server
        };
        let (result, events) = heard(&fake, &server, json!({}), true).await;
        assert_eq!(result["error"]["message"], "Codex changed the phase of an assistant item.", "{result}");
        let shown: &[(&str, &str)] = if confirmed { &[("answer_delta", "aloud")] } else { &[] };
        assert_eq!(texts(&events), shown, "{confirmed}");
    }
}

#[tokio::test]
async fn a_cancel_while_text_is_held_publishes_nothing() {
    let fake = host();
    let (first, _) = heard(&fake, &one_message(Server::new().kept()), json!({"session":"persistent"}), true).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let mut server = Server::resumed();
    server.early = vec![server.turn[0].clone(), item("item/started", "a", Some("final_answer"), ""), delta("a", "Dra")];
    let mut script = server.script();
    let reply = script.iter().position(|step| step["send"]["result"]["turn"].is_object()).unwrap();
    script[reply] = json!({"sleep_ms":60000});
    install_script(&fake, script);
    let resumed = json!({"provider":"codex", "answer_deltas":true, "session":"persistent", "resume_session_id":THREAD});
    let before = sent(&fake, "turn/start").len();
    let (result, events) = dispatch_cancelling(&fake, run_frame(&fake, &resumed), true, async {
        tokio::time::sleep(Duration::from_secs(5)).await;
    })
    .await;
    assert_eq!(result["status"], "cancelled", "{result}");
    assert!(events.iter().all(|event| event["kind"] != "answer_delta"), "{events:?}");
    assert_eq!(sent(&fake, "turn/start").len(), before + 1);
    assert_eq!(entries(&fake).len(), 1);
    // The chat is free again.
    let (next, _) = heard(&fake, &one_message(Server::resumed()), json!({"session":"persistent", "resume_session_id":THREAD}), true).await;
    assert_eq!(next["status"], "succeeded", "{next}");
}
