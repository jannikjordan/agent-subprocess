//! A stop that comes before the `init` of its turn, driven through `receive`.

use super::super::checked_tests::{ID, answers, background, chat, init, open, question, spawn};
use super::super::*;
use crate::screening::user_cli::screen::Screen;
use crate::session::{ProviderEvent, authority};
use serde_json::{Value, json};

const NEXT: &str = "00000000-0000-4000-8000-000000000c1b";

/// The open turn has not reported its `init` yet.
fn starting<'a>(
    settings: &'a Settings,
    events: &'a Arc<ProviderEvents>,
    store: &'a Store,
) -> (Connection<'a>, tokio::io::DuplexStream) {
    let (mut connection, peer) = open(settings, events, store);
    connection.turn.as_mut().unwrap().initialized = false;
    (connection, peer)
}

/// The turn's `init`, with the verification it starts already done.
async fn started(connection: &mut Connection<'_>) {
    connection.receive(init(), false).await.unwrap();
    connection.verification = None;
    connection.attested = true;
}

fn given_up() -> attribution::Failing {
    attribution::Failing {
        by: control_deadline(hook_label!("claude-unassigned")),
        turn: 1,
        ended: false,
    }
}

fn answer(request: &str, subtype: &str) -> Value {
    json!({"type":"control_response", "response":{"subtype":subtype, "request_id":request}})
}

fn ended(subtype: &str, reason: &str) -> Value {
    json!({"type":"result", "session_id":ID, "uuid":"end", "subtype":subtype,
        "is_error":subtype != "success", "terminal_reason":reason,
        "user_message_uuid":"prompt-1"})
}

fn aborted() -> Value {
    ended("error_during_execution", "aborted_streaming")
}

fn finished(received: &mut tokio::sync::mpsc::Receiver<ProviderEvent>) -> Vec<&'static str> {
    std::iter::from_fn(|| received.try_recv().ok())
        .filter_map(|event| match event {
            ProviderEvent::FinishedAfterInterrupt(_, outcome)
            | ProviderEvent::Finished(_, outcome) => Some(outcome),
            ProviderEvent::Unassigned(_) => Some("unassigned"),
            _ => None,
        })
        .collect()
}

/// The IDs of the stops and the other answers that reached the CLI.
async fn written(connection: Connection<'_>, peer: tokio::io::DuplexStream) -> Vec<String> {
    answers(connection, peer)
        .await
        .iter()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter_map(|frame| match frame["type"].as_str()? {
            "control_request" if frame["request"]["subtype"] == "interrupt" => {
                frame["request_id"].as_str().map(str::to_owned)
            }
            "control_response" => Some(
                format!("{}:{}", frame["response"]["request_id"].as_str()?,
                    frame["response"]["response"]["behavior"].as_str()?),
            ),
            _ => None,
        })
        .collect()
}

/// Also a stop that crosses the `init`: the first answer comes before or after
/// it, and the native result before the answer to the repeat.
#[tokio::test]
async fn a_stop_before_init_is_repeated_and_only_the_repeats_answer_ends_the_turn() {
    for answered_first in [true, false] {
        let settings = chat();
        let store = Store::new(Provider::Claude, None);
        let (events, mut received) = ProviderEvents::for_test();
        events.set_test_policy("auto_approve");
        events.ledger(|ledger| ledger.verified());
        let (mut connection, peer) = starting(&settings, &events, &store);
        connection.interrupt(1).await.unwrap();
        if answered_first {
            connection.receive(answer("interrupt-1", "success"), false).await.unwrap();
        }
        started(&mut connection).await;
        // Nothing is granted while the repeat is out, a sub-agent's included.
        connection.receive(question("main"), false).await.unwrap();
        let mut child = question("child");
        child["request"]["agent_id"] = json!("agent");
        connection.receive(child, false).await.unwrap();
        // Superseded, duplicate, unknown and replayed answers settle nothing.
        let mut replay = answer("interrupt-1-again-1", "success");
        replay["isReplay"] = json!(true);
        for stale in [answer("interrupt-1", "success"), answer("interrupt-1", "success"),
            answer("interrupt-1", "error"), answer("interrupt-9", "success"), replay]
        {
            connection.receive(stale, false).await.unwrap();
        }
        // Any further `init` gets a further stop, and only its answer counts.
        connection.receive(init(), false).await.unwrap();
        connection.receive(aborted(), false).await.unwrap();
        connection.receive(answer("interrupt-1-again-1", "success"), false).await.unwrap();
        assert!(finished(&mut received).is_empty(), "{answered_first}");
        connection.receive(answer("interrupt-1-again-2", "success"), false).await.unwrap();
        assert_eq!(finished(&mut received), ["interrupted"]);
        assert_eq!(
            written(connection, peer).await,
            ["interrupt-1", "interrupt-1-again-1", "main:deny", "child:deny", "interrupt-1-again-2"],
        );
    }
}

/// A record of background work or of an earlier prompt, before the turn's own.
#[tokio::test]
async fn another_init_before_the_own_one_does_not_use_up_the_repeat() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    let (mut connection, peer) = starting(&settings, &events, &store);
    connection.interrupt(1).await.unwrap();
    let mut earlier = init();
    earlier["user_message_uuid"] = json!("prompt-0");
    connection.receive(earlier, false).await.unwrap();
    started(&mut connection).await;
    assert_eq!(
        written(connection, peer).await,
        ["interrupt-1", "interrupt-1-again-1", "interrupt-1-again-2"],
    );
}

#[tokio::test]
async fn a_stop_after_init_is_written_once() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    let (mut connection, peer) = starting(&settings, &events, &store);
    started(&mut connection).await;
    connection.interrupt(1).await.unwrap();
    assert_eq!(written(connection, peer).await, ["interrupt-1"]);
}

#[tokio::test]
async fn the_turn_of_compact_gets_the_repeat_too() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    let (mut connection, peer) = starting(&settings, &events, &store);
    connection.turn.as_mut().unwrap().requested = Some(Default::default());
    connection.interrupt(1).await.unwrap();
    started(&mut connection).await;
    assert_eq!(written(connection, peer).await, ["interrupt-1", "interrupt-1-again-1"]);
}

#[tokio::test]
async fn a_rejected_repeat_fails_as_a_rejected_stop_does() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    let (mut connection, _peer) = starting(&settings, &events, &store);
    connection.interrupt(1).await.unwrap();
    started(&mut connection).await;
    let rejected = connection.receive(answer("interrupt-1-again-1", "error"), false).await;
    assert_eq!(rejected.unwrap_err().code(), Some("provider_error"));
}

/// A close, a failure (also a configured run's policy failure), the turn's own
/// result, or the result of a turn given up as unassigned came first.
#[tokio::test]
async fn an_init_after_the_turn_was_given_up_sends_nothing() {
    for case in ["close", "failed", "result", "unassigned"] {
        let settings = chat();
        let store = Store::new(Provider::Claude, None);
        let (events, _received) = ProviderEvents::for_test();
        let (mut connection, peer) = starting(&settings, &events, &store);
        connection.interrupt(1).await.unwrap();
        connection.failed = case == "failed";
        if case == "unassigned" {
            connection.turns.failing = Some(given_up());
        }
        if case == "result" || case == "unassigned" {
            connection.receive(aborted(), false).await.unwrap();
        }
        connection.receive(init(), case == "close").await.unwrap();
        assert_eq!(written(connection, peer).await, ["interrupt-1"], "{case}");
    }
}

#[tokio::test]
async fn the_init_of_a_reset_session_gets_the_stop_too() {
    let settings = chat();
    // The reset claims the session it leaves.
    let root = crate::system::platform::TemporaryDirectory::for_test();
    let path = crate::system::platform::resolve(root.path()).unwrap();
    let store = Store::new(Provider::Claude, Some(path.clone())).with_fixture_namespace(path);
    let (events, mut received) = ProviderEvents::for_test_with_store(store.clone());
    let (mut connection, peer) = starting(&settings, &events, &store);
    connection.interrupt(1).await.unwrap();
    started(&mut connection).await;
    let reset = json!({"type":"conversation_reset", "trigger":"clear", "session_id":ID,
        "user_message_uuid":"prompt-1"});
    connection.receive(reset, false).await.unwrap();
    let mut next = init();
    next["session_id"] = json!(NEXT);
    connection.receive(next, false).await.unwrap();
    assert_eq!(connection.native_id.as_deref(), Some(NEXT));
    // The new session's records wait until it is attested.
    connection.verification = None;
    connection.cleared.settled();
    let mut end = aborted();
    end["session_id"] = json!(NEXT);
    connection.receive(end, false).await.unwrap();
    connection.receive(answer("interrupt-1-again-2", "success"), false).await.unwrap();
    assert_eq!(finished(&mut received), ["interrupted"]);
    assert_eq!(
        written(connection, peer).await,
        ["interrupt-1", "interrupt-1-again-1", "interrupt-1-again-2"],
    );
}

/// A turn that is being given up as unassigned keeps the next prompt back until
/// the repeated stop is answered too.
#[tokio::test]
async fn an_unassigned_turn_is_not_released_while_the_repeat_is_out() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let (mut connection, _peer) = starting(&settings, &events, &store);
    connection.turns.failing = Some(given_up());
    connection.interrupt(1).await.unwrap();
    started(&mut connection).await;
    connection.receive(aborted(), false).await.unwrap();
    assert!(finished(&mut received).is_empty());
    assert!(connection.turn.is_some());
    connection.receive(answer("interrupt-1-again-1", "success"), false).await.unwrap();
    assert_eq!(finished(&mut received), ["unassigned"]);
}

/// The turn waits for its own `init` after a result that nobody could place.
#[tokio::test]
async fn a_stopped_turn_that_waits_for_its_init_stays_open_for_it() {
    for comes in [true, false] {
        let settings = chat();
        let store = Store::new(Provider::Claude, None);
        let (events, mut received) = ProviderEvents::for_test();
        let (mut connection, peer) = starting(&settings, &events, &store);
        connection.turns.await_init();
        connection.interrupt(1).await.unwrap();
        connection.receive(answer("interrupt-1", "success"), false).await.unwrap();
        assert!(finished(&mut received).is_empty(), "{comes}");
        let expected = if comes {
            started(&mut connection).await;
            connection.receive(aborted(), false).await.unwrap();
            connection.receive(answer("interrupt-1-again-1", "success"), false).await.unwrap();
            vec!["interrupt-1", "interrupt-1-again-1"]
        } else {
            connection.turns.init_by = Some(Instant::now());
            connection.expire_attribution().await.unwrap();
            vec!["interrupt-1"]
        };
        assert_eq!(finished(&mut received), ["interrupted"], "{comes}");
        assert!(connection.turns.failing.is_none());
        assert_eq!(written(connection, peer).await, expected);
    }
}

/// Only then does the result nobody can place begin the wait: the stop proves
/// nothing about it, so the turn is given up as unassigned.
#[tokio::test]
async fn a_stop_written_before_the_wait_does_not_end_the_turn_with_it() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let (mut connection, peer) = starting(&settings, &events, &store);
    for subtype in ["task_started", "task_notification"] {
        connection.receive(background(subtype), false).await.unwrap();
    }
    connection.interrupt(1).await.unwrap();
    connection.receive(answer("interrupt-1", "success"), false).await.unwrap();
    let unnamed = json!({"type":"result", "session_id":ID, "uuid":"whose", "subtype":"success",
        "is_error":false});
    connection.receive(unnamed, false).await.unwrap();
    connection.turns.init_by = Some(Instant::now());
    connection.expire_attribution().await.unwrap();
    assert!(finished(&mut received).is_empty() && connection.turn.is_some());
    assert!(connection.turns.failing.is_some());
    connection.receive(answer("unassigned-1", "success"), false).await.unwrap();
    assert!(finished(&mut received).is_empty());
    connection.receive(aborted(), false).await.unwrap();
    assert_eq!(finished(&mut received), ["unassigned"]);
    assert_eq!(written(connection, peer).await, ["interrupt-1", "unassigned-1"]);
}

/// The library's own stop of a turn it gives up is a stop like the app's:
/// nothing more is granted, and one that crosses the `init` is repeated.
#[tokio::test]
async fn the_stop_of_an_unassigned_turn_grants_nothing_and_is_repeated() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    events.set_test_policy("auto_approve");
    events.ledger(|ledger| ledger.verified());
    let (mut connection, peer) = starting(&settings, &events, &store);
    for subtype in ["task_started", "task_notification"] {
        connection.receive(background(subtype), false).await.unwrap();
    }
    let unnamed = json!({"type":"result", "session_id":ID, "uuid":"whose", "subtype":"success",
        "is_error":false});
    connection.receive(unnamed, false).await.unwrap();
    connection.turns.init_by = Some(Instant::now());
    connection.expire_attribution().await.unwrap();
    connection.receive(question("main"), false).await.unwrap();
    started(&mut connection).await;
    connection.receive(aborted(), false).await.unwrap();
    connection.receive(answer("unassigned-1", "success"), false).await.unwrap();
    assert!(finished(&mut received).is_empty());
    connection.receive(answer("interrupt-1-again-1", "success"), false).await.unwrap();
    assert_eq!(finished(&mut received), ["unassigned"]);
    assert_eq!(
        written(connection, peer).await,
        ["unassigned-1", "main:deny", "interrupt-1-again-1"],
    );
}

/// Give the open turn up: a wait for its `init` runs out.
async fn give_up(connection: &mut Connection<'_>) {
    connection.turns.await_init();
    connection.turns.init_by = Some(Instant::now());
    connection.expire_attribution().await.unwrap();
}

#[tokio::test]
async fn the_stop_of_an_unassigned_turn_ends_the_grants_that_wait_for_a_person() {
    let mut settings = chat();
    settings.child_requests = ChildRequests::Detached;
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    events.ledger(|ledger| {
        *ledger = authority::Ledger::new(Provider::Claude, ChildRequests::Detached, false);
        ledger.verified();
        ledger.turn_opened(1);
    });
    let (mut connection, peer) = starting(&settings, &events, &store);
    started(&mut connection).await;
    events.ledger(|ledger| ledger.verified());
    connection.receive(spawn("call", json!({})), false).await.unwrap();
    let mut run = background("task_started");
    run["task_type"] = json!("local_agent");
    run["tool_use_id"] = json!("call");
    connection.receive(run, false).await.unwrap();
    connection.receive(question("main"), false).await.unwrap();
    let mut child = question("child");
    child["request"]["agent_id"] = json!("task");
    connection.receive(child, false).await.unwrap();
    connection.sweep().await.unwrap();
    let cards: Vec<_> = std::iter::from_fn(|| received.try_recv().ok())
        .filter_map(|event| match event {
            ProviderEvent::Approval(card) => Some((card.key.detached(), card.key.ticket.unwrap())),
            _ => None,
        })
        .collect();
    assert_eq!(cards.iter().map(|card| card.0).collect::<Vec<_>>(), [false, true]);
    give_up(&mut connection).await;
    // The write of a reply asks exactly this.
    for (detached, ticket) in cards {
        let granted = events.ledger(|ledger| ledger.verdict(ticket, Instant::now()));
        assert!(!granted, "detached: {detached}");
    }
    connection.sweep().await.unwrap();
    assert_eq!(written(connection, peer).await, ["unassigned-1"]);
}

/// A repeat of the app's stop, then the library's own, then a further repeat.
#[tokio::test]
async fn a_replaced_stop_is_not_used_again_and_its_answer_says_nothing() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let (mut connection, peer) = starting(&settings, &events, &store);
    connection.interrupt(1).await.unwrap();
    started(&mut connection).await;
    give_up(&mut connection).await;
    connection.receive(init(), false).await.unwrap();
    for replaced in ["interrupt-1-again-1", "unassigned-1"] {
        connection.receive(answer(replaced, "error"), false).await.unwrap();
    }
    connection.receive(aborted(), false).await.unwrap();
    assert!(finished(&mut received).is_empty());
    connection.receive(answer("interrupt-1-again-2", "success"), false).await.unwrap();
    assert_eq!(finished(&mut received), ["unassigned"]);
    assert_eq!(
        written(connection, peer).await,
        ["interrupt-1", "interrupt-1-again-1", "unassigned-1", "interrupt-1-again-2"],
    );
}

/// The wait for the `init` runs out while the stop still owes its answer.
#[tokio::test]
async fn an_init_that_never_comes_leaves_the_turn_open_until_the_stop_is_answered() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let (mut connection, _peer) = starting(&settings, &events, &store);
    connection.turns.await_init();
    connection.interrupt(1).await.unwrap();
    connection.turns.init_by = Some(Instant::now());
    connection.expire_attribution().await.unwrap();
    assert!(finished(&mut received).is_empty() && connection.turn.is_some());
    connection.receive(answer("interrupt-1", "success"), false).await.unwrap();
    assert_eq!(finished(&mut received), ["interrupted"]);
}

/// A one-shot run with an approval policy.
fn configured_chat() -> Settings {
    let mut settings = chat();
    let environment = crate::system::platform::Environment::default();
    settings.configured = Some(configured::Policy::new(
        None,
        Arc::new(Screen::new(Provider::Claude, environment.clone(), Instant::now() + CONTROL_TIMEOUT)),
        &environment,
    ));
    settings
}

/// The `init` such a run accepts.
fn configured_init() -> Value {
    let mut own = init();
    for (key, value) in [("apiKeySource", json!("none")), ("tools", json!([])), ("mcp_servers", json!([]))] {
        own[key] = value;
    }
    own
}

/// Its native result waits for the verification, while a further `init` is read
/// at once.
#[tokio::test]
async fn a_held_result_of_the_turn_ends_the_repeats() {
    let settings = configured_chat();
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    let (mut connection, peer) = starting(&settings, &events, &store);
    connection.configured_turn.prompt = Some("prompt-1".into());
    connection.interrupt(1).await.unwrap();
    connection.receive(configured_init(), false).await.unwrap();
    assert!(connection.verification.is_some());
    // A sub-agent's result is held too, but its admission drops it later.
    for mark in ["agent_id", "parent_tool_use_id"] {
        let mut child = aborted();
        child[mark] = json!("agent");
        connection.receive(child, false).await.unwrap();
    }
    connection.receive(configured_init(), false).await.unwrap();
    connection.receive(aborted(), false).await.unwrap();
    assert_eq!(connection.deferred.len(), 3);
    connection.receive(configured_init(), false).await.unwrap();
    assert_eq!(
        written(connection, peer).await,
        ["interrupt-1", "interrupt-1-again-1", "interrupt-1-again-2"],
    );
}

#[tokio::test]
async fn a_configured_session_repeats_the_stop_too() {
    let settings = configured_chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let (mut connection, peer) = starting(&settings, &events, &store);
    connection.configured_turn.prompt = Some("prompt-1".into());
    connection.interrupt(1).await.unwrap();
    connection.receive(configured_init(), false).await.unwrap();
    connection.verification = None;
    connection.attested = true;
    connection.receive(aborted(), false).await.unwrap();
    connection.receive(answer("interrupt-1-again-1", "success"), false).await.unwrap();
    assert_eq!(finished(&mut received), ["interrupted"]);
    assert_eq!(written(connection, peer).await, ["interrupt-1", "interrupt-1-again-1"]);
}

/// The driver supervises the sub-agent's interrupt only once it is woken.
#[tokio::test]
async fn an_interrupt_that_waits_for_a_sub_agent_wakes_the_driver() {
    let settings = chat();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let (mut connection, _peer) = open(&settings, &events, &store);
    connection.receive(spawn("call", json!({})), false).await.unwrap();
    let mut run = background("task_started");
    run["task_type"] = json!("local_agent");
    run["tool_use_id"] = json!("call");
    connection.receive(run, false).await.unwrap();
    while received.try_recv().is_ok() {}
    // As the driver does before it passes the app's stop on.
    events.revoke_agents();
    connection.interrupt(1).await.unwrap();
    assert!(std::iter::from_fn(|| received.try_recv().ok())
        .any(|event| matches!(event, ProviderEvent::AgentsChanged)));
}
