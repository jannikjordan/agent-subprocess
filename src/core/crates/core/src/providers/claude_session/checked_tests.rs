//! What a frame may change, driven through `receive` with a chat's connection.

use super::*;
use super::checked::Checked;
use crate::session::ProviderEvent;
use crate::screening::user_cli::screen::Screen;
use crate::session::authority::ChildRequests;
use crate::system::process::ChildInput;
use serde_json::{Value, json};
use tokio::io::DuplexStream;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader as Lines};

pub(super) const ID: &str = "00000000-0000-4000-8000-000000000c1a";

pub(super) fn chat() -> Settings {
    Settings {
        configured: None,
        child_requests: ChildRequests::AsBefore,
        provider_turns: true,
        context_events: false,
        context_window: None,
        sub_agents: Default::default(),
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
pub(super) fn open<'a>(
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
        slash: false,
        compaction: Default::default(),
        requested: None,
    });
    events.ledger(|ledger| ledger.turn_opened(1));
    (connection, peer)
}

pub(super) fn spawn(call: &str, extra: Value) -> Value {
    let mut frame = json!({"type":"assistant", "session_id":ID, "uuid":call,
        "message":{"model":"claude-haiku-5-5",
            "content":[{"type":"tool_use", "id":call, "name":"Agent", "input":{}}]}});
    frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    frame
}

/// For the driver's test of its limit: give up the open turn beside a
/// sub-agent whose end never comes.
pub(crate) async fn give_up_beside_a_sub_agent(events: &Arc<ProviderEvents>) {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (mut connection, _peer) = open(&settings, events, &store);
    connection.receive(spawn("call", json!({})), false).await.unwrap();
    let mut run = background("task_started");
    run["task_type"] = json!("local_agent");
    run["tool_use_id"] = json!("call");
    connection.receive(run, false).await.unwrap();
    connection.turns.await_init();
    connection.turns.init_by = Some(Instant::now());
    connection.expire_attribution().await.unwrap();
}

pub(super) fn question(id: &str) -> Value {
    json!({"type":"control_request", "request_id":id, "request":{"subtype":"can_use_tool",
        "tool_name":"Bash", "input":{"command":"true"}, "tool_use_id":id}})
}

pub(super) fn background(subtype: &str) -> Value {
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
pub(super) fn ticket(received: &mut tokio::sync::mpsc::Receiver<ProviderEvent>) -> u64 {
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
    let settings = chat();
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

/// The hold runs out in the very sweep that registers the request.
#[tokio::test(start_paused = true)]
async fn a_hold_that_expires_while_a_policy_decides_withdraws_that_grant_too() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    events.set_test_policy("auto_approve");
    events.ledger(|ledger| ledger.verified());
    let (mut connection, _peer) = open(&settings, &events, &store);
    connection.receive(background("task_started"), false).await.unwrap();
    connection.receive(background("task_notification"), false).await.unwrap();
    let said = json!({"type":"assistant", "session_id":ID, "uuid":"said",
        "message":{"model":"claude-haiku-5-5", "content":[{"type":"text", "text":"heard"}]}});
    connection.receive(said, false).await.unwrap();
    tokio::time::advance(std::time::Duration::from_secs(6)).await;
    // Not through `receive`, whose own sweep would run the hold out first.
    let asked = Checked::of(question("ask"), Some(ID), &Default::default(), false).unwrap();
    connection.act(asked, false).await.unwrap();
    assert!(connection.turns.cli_turn().is_some());
    let granted = std::iter::from_fn(|| received.try_recv().ok())
        .any(|event| matches!(event, ProviderEvent::Approval(_)));
    assert!(!granted);
}

#[tokio::test]
async fn a_childs_marks_must_name_the_turn_of_its_parent() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    let (mut connection, _peer) = open(&settings, &events, &store);
    connection.turns.sent(1, "prompt-1");
    connection.receive(spawn("parent", json!({})), false).await.unwrap();
    // The next message: the agent of the first turn runs on.
    connection.turns.sent(2, "prompt-2");
    connection.turn.as_mut().unwrap().id = 2;
    connection.turn.as_mut().unwrap().prompt_id = "prompt-2".into();
    events.ledger(|ledger| ledger.turn_opened(2));
    for (call, mark) in [("current", "prompt-2"), ("unknown", "prompt-0"), ("own", "prompt-1")] {
        let child = json!({"parent_tool_use_id":"parent", "user_message_uuid":mark});
        connection.receive(spawn(call, child), false).await.unwrap();
    }
    let unmarked = json!({"parent_tool_use_id":"parent"});
    connection.receive(spawn("unmarked", unmarked), false).await.unwrap();
    let known = ["current", "unknown", "own", "unmarked"]
        .map(|call| events.ledger(|ledger| ledger.has_call(call)));
    assert_eq!(known, [false, false, true, true]);
}

pub(super) fn init() -> Value {
    json!({"type":"system", "subtype":"init", "session_id":ID, "cwd":"",
        "model":"claude-haiku-5-5", "permissionMode":"default"})
}

pub(super) fn cards(received: &mut tokio::sync::mpsc::Receiver<ProviderEvent>) -> usize {
    std::iter::from_fn(|| received.try_recv().ok())
        .filter(|event| matches!(event, ProviderEvent::Approval(_)))
        .count()
}

/// What was written to the CLI, one line for each answer.
pub(super) async fn answers(mut connection: Connection<'_>, mut peer: DuplexStream) -> Vec<String> {
    connection.writer.finish().await.unwrap();
    let mut written = String::new();
    peer.read_to_string(&mut written).await.unwrap();
    written.lines().map(str::to_owned).collect()
}

fn marked(mut frame: Value, session: &str) -> Value {
    frame["session_id"] = json!(session);
    frame
}

/// The session is not known yet when its mark arrives: it gets no card, and
/// no turn that is open later.
#[tokio::test]
async fn a_marked_request_before_the_session_is_known_is_refused_for_good() {
    // `asked_in_a_turn`: it arrives in a turn that fails before `init`,
    // or before the first prompt.
    for (mark, asked_in_a_turn) in [(ID, true), ("another", true), (ID, false)] {
        let settings = chat();
        let store = Store::new(Provider::Claude, None);
        let (events, mut received) = ProviderEvents::for_test();
        events.set_test_policy("auto_approve");
        events.ledger(|ledger| ledger.verified());
        let (mut connection, peer) = open(&settings, &events, &store);
        connection.native_id = None;
        let mut next = connection.turn.take().unwrap();
        if asked_in_a_turn {
            connection.turn = Some(next);
            connection.receive(marked(question("ask"), mark), false).await.unwrap();
            let failed = json!({"type":"result", "session_id":ID, "uuid":"failed",
                "subtype":"error_during_execution", "is_error":true});
            connection.receive(failed, false).await.unwrap();
            assert!(connection.turn.is_none());
            next = open(&settings, &events, &store).0.turn.unwrap();
        } else {
            connection.receive(marked(question("ask"), mark), false).await.unwrap();
        }
        next.id = 2;
        events.ledger(|ledger| ledger.turn_opened(2));
        connection.turn = Some(next);
        connection.receive(init(), false).await.unwrap();
        connection.verification = None;
        events.ledger(|ledger| ledger.verified());
        connection.sweep().await.unwrap();
        assert_eq!(cards(&mut received), 0, "{mark} {asked_in_a_turn}");
        let written = answers(connection, peer).await;
        assert_eq!(written.len(), 1, "{mark} {asked_in_a_turn}: {written:?}");
        assert!(written[0].contains(r#""behavior":"deny""#), "{written:?}");
    }
}

/// An unmarked request is shown before `init` as later. A marked frame of its
/// ID ends it, unless it is a replay.
#[tokio::test]
async fn a_marked_frame_before_init_ends_the_open_request_of_its_id() {
    let cancel = json!({"type":"control_cancel_request", "request_id":"ask"});
    let mut replay = question("ask");
    replay["isReplay"] = json!(true);
    for (frame, ends, denied) in [(question("ask"), true, 1), (cancel, true, 0), (replay, false, 0)] {
        let settings = chat();
        let store = Store::new(Provider::Claude, None);
        let (events, mut received) = ProviderEvents::for_test();
        events.ledger(|ledger| ledger.verified());
        let (mut connection, peer) = open(&settings, &events, &store);
        connection.native_id = None;
        connection.receive(question("ask"), false).await.unwrap();
        let ticket = ticket(&mut received);
        connection.receive(marked(frame.clone(), ID), false).await.unwrap();
        let open = events.ledger(|ledger| ledger.verdict(ticket, Instant::now()));
        assert_eq!(open, !ends, "{frame}");
        assert!(connection.attest_by.is_none(), "nothing waits: {frame}");
        assert_eq!(cards(&mut received), 0, "{frame}");
        assert_eq!(answers(connection, peer).await.len(), denied, "{frame}");
    }
}

#[tokio::test]
async fn a_frame_of_a_left_session_never_becomes_a_checked_frame() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    let (mut connection, _peer) = open(&settings, &events, &store);
    let reset = json!({"type":"conversation_reset", "trigger":"clear", "session_id":ID,
        "user_message_uuid":"prompt-1"});
    let mut replayed = reset.clone();
    replayed["isReplay"] = json!(true);
    assert!(connection.admit(replayed, false).await.unwrap().is_none());
    assert_eq!(connection.native_id.as_deref(), Some(ID));
    connection.cleared = clear::left(ID);
    connection.native_id = Some("new".into());
    for stale in [
        json!({"type":"system", "subtype":"init", "session_id":ID}),
        spawn("stale", json!({})),
        reset,
    ] {
        assert!(connection.admit(stale, false).await.unwrap().is_none());
    }
}

/// A configured run follows no turns, but its automatic policy may not decide a
/// question that names another message.
#[tokio::test]
async fn a_configured_run_refuses_a_question_of_another_message() {
    for agent in [None, Some("task")] {
        let mut settings = chat();
        let environment = crate::system::platform::Environment::default();
        settings.configured = Some(configured::Policy::new(
            None,
            Arc::new(Screen::new(Provider::Claude, environment.clone(), Instant::now() + CONTROL_TIMEOUT)),
            &environment,
        ));
        let store = Store::new(Provider::Claude, None);
        let (events, mut received) = ProviderEvents::for_test();
        events.set_test_policy("auto_approve");
        events.ledger(|ledger| ledger.verified());
        let (mut connection, peer) = open(&settings, &events, &store);
        let mut asked = question("ask");
        asked["user_message_uuid"] = json!("another");
        asked["request"]["agent_id"] = json!(agent);
        connection.receive(asked, false).await.unwrap();
        assert_eq!(cards(&mut received), 0, "{agent:?}");
        let written = answers(connection, peer).await;
        assert_eq!(written.len(), 1, "{agent:?}: {written:?}");
        assert!(written[0].contains(r#""behavior":"deny""#), "{written:?}");
    }
}

#[tokio::test]
async fn a_context_request_that_was_not_queued_was_never_asked() {
    let settings = Settings { context_events: true, ..chat() };
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test_with_store(store.clone());
    let (mut connection, peer) = open(&settings, &events, &store);
    connection.attested = true;
    let reply = |id: &str| {
        json!({"type":"control_response",
            "response":{"request_id":id, "subtype":"success", "response":{}}})
    };
    // Nothing yields, so the writer takes none of these.
    while connection.send(json!({"type":"keep_alive"})).is_ok() {}
    connection.ask_context();
    assert!(!connection.context.expects(&reply("context-1")));
    let mut lines = Lines::new(peer).lines();
    let mut next = async || -> Value {
        serde_json::from_str(&lines.next_line().await.unwrap().expect("a frame")).unwrap()
    };
    for _ in 0..WRITE_QUEUE {
        assert_eq!(next().await["type"], "keep_alive");
    }
    connection.ask_context();
    assert!(connection.context.expects(&reply("context-1")));
    assert_eq!(next().await["request"]["subtype"], "get_context_usage");
}
