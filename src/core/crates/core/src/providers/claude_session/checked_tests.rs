//! What a frame may change, driven through `receive` with a chat's connection.

use super::*;
use crate::session::ProviderEvent;
use crate::session::authority::ChildRequests;
use crate::system::process::ChildInput;
use serde_json::{Value, json};
use tokio::io::DuplexStream;
use tokio::io::{AsyncBufReadExt, BufReader as Lines};

const ID: &str = "00000000-0000-4000-8000-000000000c1a";

fn chat() -> Settings {
    Settings {
        configured: None,
        child_requests: ChildRequests::AsBefore,
        provider_turns: true,
        cwd: String::new(),
        selection: ModelSelection { model: None, effort: None },
        environment: vec![],
        mode: "ask".into(),
        resume: None,
        title: None,
        generation: 1,
        ephemeral: true,
    }
}

/// A connection with an open user turn whose message is not named yet.
fn open<'a>(
    settings: &'a Settings,
    events: &'a Arc<ProviderEvents>,
    store: &'a Store,
) -> (Connection<'a>, DuplexStream) {
    let (input, peer) = tokio::io::duplex(8192);
    let input: ChildInput = Box::new(input);
    let output = Box::new(std::io::Cursor::new(Vec::<u8>::new()));
    let mut connection = Connection::new(settings, events, store, false, input, output);
    connection.native_id = Some(ID.into());
    connection.turn = Some(Turn {
        id: 1,
        prompt_id: "prompt-1".into(),
        interrupt: None,
        interrupt_ack: false,
        outcome: None,
        pending_usage: None,
        initialized: true,
        refused: false,
        answered: false,
    });
    events.ledger(|ledger| ledger.turn_opened(1));
    (connection, peer)
}

fn spawn(call: &str, extra: Value) -> Value {
    let mut frame = json!({"type":"assistant", "session_id":ID, "uuid":call,
        "message":{"model":"claude-haiku-5-5",
            "content":[{"type":"tool_use", "id":call, "name":"Agent", "input":{}}]}});
    frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    frame
}

fn question(id: &str) -> Value {
    json!({"type":"control_request", "request_id":id, "request":{"subtype":"can_use_tool",
        "tool_name":"Bash", "input":{"command":"true"}, "tool_use_id":id}})
}

fn background(subtype: &str) -> Value {
    json!({"type":"system", "subtype":subtype, "session_id":ID, "task_id":"task", "run_id":"run",
        "status":"completed"})
}

#[tokio::test]
async fn replayed_and_foreign_frames_register_no_spawning_call() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    let (mut connection, _peer) = open(&settings, &events, &store);
    for frame in [
        spawn("replayed", json!({"isReplay":true})),
        spawn("foreign", json!({"session_id":"another"})),
        spawn("own", json!({})),
    ] {
        connection.receive(frame, false).await.unwrap();
    }
    let known = ["replayed", "foreign", "own"].map(|call| events.ledger(|ledger| ledger.has_call(call)));
    assert_eq!(known, [false, false, true]);
}

#[tokio::test]
async fn a_replayed_or_foreign_control_request_replaces_nothing() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    events.ledger(|ledger| ledger.verified());
    let (mut connection, _peer) = open(&settings, &events, &store);
    connection.receive(question("ask"), false).await.unwrap();
    let ticket = ticket(&mut received);
    for mark in [json!({"isReplay":true}), json!({"session_id":"another"})] {
        for mut frame in [question("ask"), json!({"type":"control_cancel_request", "request_id":"ask"})] {
            frame.as_object_mut().unwrap().extend(mark.as_object().unwrap().clone());
            connection.receive(frame, false).await.unwrap();
            assert!(events.ledger(|ledger| ledger.verdict(ticket, Instant::now())), "{mark}");
        }
    }
}

#[tokio::test]
async fn a_spawn_needs_a_known_session_and_a_known_owning_turn() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    let (mut connection, _peer) = open(&settings, &events, &store);
    let other = json!({"user_message_uuid":"prompt-0"});
    connection.receive(spawn("other", other), false).await.unwrap();
    connection.native_id = None;
    connection.receive(spawn("unknown", json!({})), false).await.unwrap();
    connection.native_id = Some(ID.into());
    connection.turn = None;
    connection.receive(spawn("after", json!({})), false).await.unwrap();
    // A sub-agent's record names its parent, from which its owner follows.
    let nested = json!({"parent_tool_use_id":"parent"});
    connection.receive(spawn("nested", nested), false).await.unwrap();
    let known = ["other", "unknown", "after", "nested"]
        .map(|call| events.ledger(|ledger| ledger.has_call(call)));
    assert_eq!(known, [false, false, false, true]);
}

#[tokio::test]
async fn a_policy_grant_made_while_unclear_is_withdrawn_when_the_part_becomes_a_cli_turn() {
    for hidden in [false, true] {
        let settings = chat();
        let store = Store::new(Provider::Claude, None);
        let (events, mut received) = ProviderEvents::for_test();
        events.set_test_policy("auto_approve");
        events.ledger(|ledger| ledger.verified());
        let _taken: Vec<_> = std::iter::from_fn(|| events.cli_place()).take(if hidden { 64 } else { 0 }).collect();
        let (mut connection, _peer) = open(&settings, &events, &store);
        connection.receive(background("task_started"), false).await.unwrap();
        connection.receive(background("task_notification"), false).await.unwrap();
        connection.receive(question("ask"), false).await.unwrap();
        let ticket = ticket(&mut received);
        let granted = || events.ledger(|ledger| ledger.verdict(ticket, Instant::now()));
        assert!(granted());
        let said = json!({"type":"assistant", "session_id":ID, "uuid":"said",
            "message":{"model":"claude-haiku-5-5", "content":[{"type":"text", "text":"heard"}]}});
        connection.receive(said, false).await.unwrap();
        // The held part becomes a turn, which stays open.
        connection.unplaced(false).await.unwrap();
        assert!(connection.turns.cli_turn().is_some());
        assert!(!granted(), "hidden: {hidden}");
    }
}

/// The ticket of the request that was published.
fn ticket(received: &mut tokio::sync::mpsc::Receiver<ProviderEvent>) -> u64 {
    std::iter::from_fn(|| received.try_recv().ok())
        .find_map(|event| match event {
            ProviderEvent::Approval(request) => request.key.ticket,
            _ => None,
        })
        .expect("the request is published at once")
}

/// A replayed record read before the answer to `initialize` changes nothing.
#[tokio::test]
async fn startup_records_pass_the_same_check() {
    let mut settings = chat();
    settings.resume = Some(ID.into());
    let status = json!({"type":"system", "subtype":"status", "permissionMode":"auto",
        "session_id":ID, "isReplay":true});
    let answer = json!({"type":"control_response",
        "response":{"request_id":"initialize", "subtype":"success", "response":{}}});
    let output = std::io::Cursor::new(format!("{status}\n{answer}\n").into_bytes());
    let (input, _peer) = tokio::io::duplex(8192);
    let (events, mut received) = ProviderEvents::for_test();
    let store = Store::new(Provider::Claude, None);
    let (_control, mut controls) = tokio::sync::mpsc::channel(1);
    let _ = Connection::new(&settings, &events, &store, false, input, Box::new(output))
        .exchange(&mut controls, Instant::now() + CONTROL_TIMEOUT, &AtomicBool::new(false))
        .await;
    let refused = std::iter::from_fn(|| received.try_recv().ok()).any(|event| {
        matches!(event, ProviderEvent::Failed(error) if error.code == "unsupported_setting")
    });
    assert!(!refused);
}

#[tokio::test]
async fn a_cli_turn_without_a_place_for_its_end_shows_and_grants_nothing() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let _taken: Vec<_> = std::iter::from_fn(|| events.cli_place()).collect();
    let (mut connection, peer) = open(&settings, &events, &store);
    connection.turn = None;
    connection.receive(json!({"type":"system", "subtype":"init", "session_id":ID,
        "model":"claude-haiku-5-5", "permissionMode":"default"}), false).await.ok();
    connection.turns.init();
    connection.receive(question("ask"), false).await.unwrap();
    let mut line = String::new();
    Lines::new(peer).read_line(&mut line).await.unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["response"]["response"]["behavior"], "deny");
    while let Ok(event) = received.try_recv() {
        assert!(!matches!(event, ProviderEvent::Approval(_)));
    }
}

/// The finished turn can still wait for the writer's verdict when the CLI
/// starts to answer by itself.
#[tokio::test]
async fn an_answer_of_the_cli_opens_its_turn_before_the_finished_turn_is_out() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let (mut connection, _peer) = open(&settings, &events, &store);
    connection.verification = Some(Box::pin(std::future::pending()));
    let result = json!({"type":"result", "session_id":ID, "uuid":"mine", "subtype":"success",
        "is_error":false, "result":"waits", "user_message_uuid":"prompt-1"});
    connection.receive(result, false).await.unwrap();
    assert!(connection.turn.is_some(), "it waits for the verdict");
    connection.turns.init();
    let said = json!({"type":"assistant", "session_id":ID, "uuid":"said",
        "message":{"model":"claude-haiku-5-5", "content":[{"type":"text", "text":"heard"}]}});
    connection.receive(said, false).await.unwrap();
    let started = std::iter::from_fn(|| received.try_recv().ok())
        .any(|event| matches!(event, ProviderEvent::CliStarted(..)));
    assert!(started);
}
