//! What a reset leaves of the old session, driven through `receive`.

use super::checked_tests::{ID, background, cards, chat, init, open, question, spawn, ticket};
use super::*;
use crate::session::ProviderEvent;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream};

const NEW: &str = "00000000-0000-4000-8000-000000000c2b";
/// Long enough to see that a future waits.
const SHORT: std::time::Duration = std::time::Duration::from_millis(100);

fn reset() -> Value {
    json!({"type":"conversation_reset", "trigger":"clear", "session_id":ID,
        "user_message_uuid":"prompt-1"})
}

fn marked(mut frame: Value, session: &str) -> Value {
    frame["session_id"] = json!(session);
    frame
}

/// The new session passed its attestation.
fn attested(connection: &mut Connection<'_>, events: &ProviderEvents) {
    connection.native_id = Some(NEW.into());
    connection.cleared.attesting();
    connection.cleared.settled();
    events.ledger(|ledger| ledger.verified());
}

/// The request IDs that were refused, up to and including `last`.
async fn refused(peer: &mut DuplexStream, last: &str) -> Vec<String> {
    let mut lines = BufReader::new(peer).lines();
    let mut ids = Vec::new();
    while ids.last().map(String::as_str) != Some(last) {
        let line = tokio::time::timeout(CONTROL_TIMEOUT, lines.next_line())
            .await
            .expect("a refusal in time")
            .unwrap()
            .expect("a reply");
        let reply: Value = serde_json::from_str(&line).unwrap();
        // The stops of the agents a reset left behind are no replies.
        if reply["request"]["subtype"] == "stop_task" {
            continue;
        }
        assert_eq!(reply["response"]["response"]["behavior"], "deny", "{reply}");
        ids.push(reply["response"]["request_id"].as_str().unwrap().to_owned());
    }
    ids
}

macro_rules! chat_connection {
    ($settings:ident, $events:ident, $received:ident, $connection:ident, $peer:ident) => {
        let $settings = chat();
        // A reset claims the session it leaves.
        let root = crate::system::platform::TemporaryDirectory::for_test();
        let path = crate::system::platform::resolve(root.path()).unwrap();
        let store = Store::new(Provider::Claude, Some(path.clone())).with_fixture_namespace(path);
        let ($events, mut $received) = ProviderEvents::for_test_with_store(store.clone());
        $events.ledger(|ledger| ledger.verified());
        let (mut $connection, mut $peer) = open(&$settings, &$events, &store);
    };
}

#[tokio::test]
async fn a_replay_between_reset_and_init_changes_nothing() {
    chat_connection!(settings, events, _received, connection, _peer);
    connection.receive(reset(), false).await.unwrap();
    let result = json!({"type":"result", "session_id":NEW, "uuid":"r", "subtype":"success",
        "is_error":false, "user_message_uuid":"prompt-1"});
    for mut frame in [init(), result, reset()] {
        frame["isReplay"] = json!(true);
        connection.receive(frame, false).await.unwrap();
    }
    assert!(connection.cleared.awaits_init());
    assert!(connection.deferred.is_empty());
}

#[tokio::test]
async fn no_request_is_held_across_a_reset() {
    chat_connection!(settings, events, received, connection, peer);
    connection.native_id = None;
    connection.receive(marked(question("aside"), ID), false).await.unwrap();
    connection.receive(reset(), false).await.unwrap();
    // Without a mark, and marked for the session to come: refused at once.
    connection.receive(question("unmarked"), false).await.unwrap();
    connection.receive(marked(question("early"), NEW), false).await.unwrap();
    assert!(connection.deferred.is_empty());
    assert_eq!(refused(&mut peer, "early").await, ["aside", "unmarked", "early"]);
    assert_eq!(cards(&mut received), 0);
}

#[tokio::test]
async fn an_old_card_grants_nothing_and_its_id_starts_anew() {
    chat_connection!(settings, events, received, connection, _peer);
    connection.receive(question("ask"), false).await.unwrap();
    let old = ticket(&mut received);
    connection.receive(reset(), false).await.unwrap();
    assert!(!events.ledger(|ledger| ledger.verdict(old, Instant::now())));
    attested(&mut connection, &events);
    // A late withdrawal of the old session ends nothing of the new one.
    connection.receive(question("ask"), false).await.unwrap();
    let new = ticket(&mut received);
    let late = marked(json!({"type":"control_cancel_request", "request_id":"ask"}), ID);
    connection.receive(late, false).await.unwrap();
    assert_ne!(old, new);
    assert!(events.ledger(|ledger| ledger.verdict(new, Instant::now())));
}

#[tokio::test]
async fn only_the_commands_message_stays_of_the_old_attribution() {
    chat_connection!(settings, events, _received, connection, _peer);
    connection.turns.sent(7, "prompt-0");
    connection.turns.sent(1, "prompt-1");
    let mut started = background("task_started");
    started["run_id"] = json!("run");
    connection.receive(started, false).await.unwrap();
    connection.turns.await_init();
    let said = json!({"type":"assistant", "session_id":ID, "uuid":"said",
        "message":{"model":"claude-haiku-5-5", "content":[{"type":"text", "text":"heard"}]}});
    connection.receive(said, false).await.unwrap();
    connection.turns.bound.push(3);
    connection.receive(reset(), false).await.unwrap();
    let turns = &connection.turns;
    assert!(!turns.unclear() && turns.deadline().is_none() && turns.bound.is_empty());
    assert!(matches!(turns.lane, attribution::Lane::Direct));
    assert_eq!(turns.cause(&json!("run")), None);
    assert_eq!((turns.prompt(1), turns.prompt(7)), (Some("prompt-1"), None));
}

/// An older SDK sees an agent's request as the main agent's.
#[tokio::test]
async fn an_older_sdk_gets_no_card_for_an_agent_of_the_old_session() {
    chat_connection!(settings, events, received, connection, peer);
    connection.receive(spawn("call", json!({})), false).await.unwrap();
    let mut started = background("task_started");
    started["task_type"] = json!("local_agent");
    started["tool_use_id"] = json!("call");
    connection.receive(started, false).await.unwrap();
    connection.receive(reset(), false).await.unwrap();
    attested(&mut connection, &events);
    let mut asked = question("late");
    asked["request"]["agent_id"] = json!("task");
    connection.receive(asked, false).await.unwrap();
    assert_eq!(refused(&mut peer, "late").await, ["late"]);
    let mut seen = std::iter::from_fn(|| received.try_recv().ok());
    assert!(!seen.any(|event| matches!(event, ProviderEvent::Approval(_))));
}

#[tokio::test]
async fn a_turn_being_stopped_as_unassigned_follows_no_reset() {
    chat_connection!(settings, events, _received, connection, _peer);
    connection.turns.failing = Some(attribution::Failing {
        request: "unassigned-1".into(),
        by: control_deadline(hook_label!("claude-unassigned")),
        turn: 1,
        answered: false,
        ended: false,
    });
    connection.receive(reset(), false).await.unwrap();
    assert_eq!(connection.native_id.as_deref(), Some(ID));
    assert!(connection.turns.failing.is_some());
}

/// An answer to an old card must not win against a reset that still waits.
#[tokio::test]
async fn a_reset_withdraws_the_old_approvals_before_it_waits() {
    chat_connection!(settings, events, received, connection, _peer);
    connection.receive(question("ask"), false).await.unwrap();
    let old = ticket(&mut received);
    let own = events.ledger(|ledger| ledger.cli_turn_opened());
    connection.turns.lane = attribution::Lane::Cli(attribution::Cli { turn: own, ..Default::default() });
    while tokio::time::timeout(SHORT, events.send(ProviderEvent::AgentsChanged)).await.is_ok() {}
    let waiting = tokio::time::timeout(SHORT, connection.receive(reset(), false)).await;
    assert!(waiting.is_err(), "the reset waits for the event queue");
    assert!(!events.ledger(|ledger| ledger.verdict(old, Instant::now())));
    assert!(events.grants_stopped(own));
}

/// A reset after more agents or calls than are kept by name ends the chat, and
/// the app keeps no ID of the session that was left.
#[tokio::test]
async fn an_overflow_of_the_tracked_agents_or_calls_ends_the_chat_at_a_reset() {
    for tasks in [true, false] {
        chat_connection!(settings, events, received, connection, _peer);
        if tasks {
            for number in 0..=4096 {
                let mut frame = background("task_started");
                frame["task_id"] = json!(format!("task-{number}"));
                connection.receive(frame, false).await.unwrap();
                while received.try_recv().is_ok() {}
            }
        } else {
            let blocks: Vec<Value> = (0..=4096)
                .map(|number| json!({"type":"tool_use", "id":format!("call-{number}"), "name":"Agent"}))
                .collect();
            let said = json!({"type":"assistant", "session_id":ID, "message":{"content":blocks}});
            connection.receive(said, false).await.unwrap();
        }
        while received.try_recv().is_ok() {}
        assert!(connection.receive(reset(), false).await.is_err(), "tasks: {tasks}");
        assert_eq!(connection.native_id, None);
        assert!(std::iter::from_fn(|| received.try_recv().ok())
            .any(|event| matches!(event, ProviderEvent::Resetting)));
    }
}
