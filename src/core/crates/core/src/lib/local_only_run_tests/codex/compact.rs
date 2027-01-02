//! `compact()` of a restricted Codex chat: the isolated thread is proven, then
//! compacted instead of prompted, with "local calls only" and without it.

use super::*;

const NOT_COMPACTED: &str = "Codex did not compact the chat.";
const ITEM: &str = "compaction-1";

fn started(thread: &str, turn: &str) -> Value {
    notify("turn/started", json!({"threadId":thread, "turn":{"id":turn, "status":"inProgress"}}))
}

fn item(method: &str, turn: &str, kind: &str, id: &str) -> Value {
    notify(method, json!({"threadId":THREAD, "turnId":turn, "item":{"type":kind, "id":id}}))
}

/// What Codex sends after `thread/compact/start`, as measured on 0.180.0.
fn turn() -> Vec<Value> {
    vec![
        respond(9, json!({})),
        notify("thread/status/changed", json!({"threadId":THREAD, "status":{"type":"active"}})),
        started(THREAD, TURN),
        item("item/started", TURN, "contextCompaction", ITEM),
        notify("thread/tokenUsage/updated", json!({"threadId":THREAD, "turnId":TURN,
            "tokenUsage":{"total":{"inputTokens":0, "cachedInputTokens":0, "outputTokens":0,
            "reasoningOutputTokens":0}}})),
        item("item/completed", TURN, "contextCompaction", ITEM),
        turn_ended("completed", Value::Null),
    ]
}

/// A chat that a first run started where the mode is on, whose next App Server
/// compacts with `after` following the request.
async fn chat(local_only: bool, after: Vec<Value>) -> Fake {
    let fake = host();
    if local_only {
        let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
        assert_eq!(first["status"], "succeeded", "{first}");
        assert_eq!(entries(&fake).len(), 1);
    }
    let mut script = Server::resumed().script();
    let sent = script.iter().position(|step| step["expect"]["method"] == "turn/start").unwrap();
    script.truncate(sent);
    script.push(json!({"expect":{"id":9, "method":"thread/compact/start",
        "params":{"threadId":THREAD}}, "exact":true}));
    script.extend(after);
    install_script(&fake, script);
    if !local_only {
        without_first(&fake);
    }
    fake
}

fn frame(fake: &Fake, extra: Value) -> Value {
    let mut frame = run_frame(fake, &json!({"provider":"codex", "compact":true,
        "session":"persistent", "resume_session_id":THREAD}));
    let fields = frame.as_object_mut().unwrap();
    fields.remove("prompt");
    fields.extend(extra.as_object().unwrap().clone());
    frame
}

async fn compact(fake: &Fake, local_only: bool) -> Value {
    dispatch(fake, frame(fake, json!({})), local_only).await
}

#[tokio::test]
async fn a_proven_compaction_succeeds_with_and_without_the_mode() {
    for local_only in [true, false] {
        let fake = chat(local_only, turn()).await;
        let before = sent(&fake, "turn/start").len();
        let result = compact(&fake, local_only).await;
        assert_eq!(result["status"], "succeeded", "{local_only}: {result}");
        assert_eq!(result["text"], "", "{result}");
        assert!(result.get("usage_summary").is_none_or(Value::is_null), "{result}");
        assert_eq!(sent(&fake, "turn/start").len(), before, "no text of the app is sent");
        assert_eq!(sent(&fake, "thread/compact/start").len(), 1);
        assert_eq!(entries(&fake).len(), usize::from(local_only));
    }
}

type Change = fn(&mut Vec<Value>);

#[tokio::test]
async fn any_other_course_of_the_turn_is_no_compaction() {
    // The steps of `turn`: 0 reply, 2 start, 3 item, 5 completion, 6 end.
    let cases: [(&str, Change); 16] = [
        ("no turn/started", |steps| {
            steps.remove(2);
        }),
        ("start before the reply", |steps| steps.swap(0, 2)),
        ("another reply", |steps| steps[0] = respond(9, json!({"turn":{"id":TURN}}))),
        ("another thread", |steps| steps[2] = started("other", TURN)),
        ("a second start", |steps| steps.insert(3, started(THREAD, TURN))),
        ("a second turn", |steps| steps.insert(4, started(THREAD, "second"))),
        ("item of another turn", |steps| {
            steps.insert(4, item("item/started", "second", "contextCompaction", "x"));
        }),
        ("another kind of item", |steps| {
            steps.insert(4, item("item/started", TURN, "agentMessage", "a"));
        }),
        ("the only item of another kind", |steps| {
            steps[3] = item("item/started", TURN, "agentMessage", ITEM);
            steps[5] = item("item/completed", TURN, "agentMessage", ITEM);
        }),
        ("another item ID", |steps| {
            steps[5] = item("item/completed", TURN, "contextCompaction", "other");
        }),
        ("completed item only", |steps| {
            steps.remove(3);
        }),
        ("no completed item", |steps| {
            steps.remove(5);
        }),
        ("end before the item", |steps| {
            steps.swap(5, 6);
        }),
        ("end of another turn", |steps| {
            steps[6] = notify("turn/completed", json!({"threadId":THREAD,
                "turn":{"id":"second", "status":"completed", "error":null}}));
        }),
        ("failed turn", |steps| steps[6] = turn_ended("failed", json!({"message":"x"}))),
        ("interrupted turn", |steps| steps[6] = turn_ended("interrupted", Value::Null)),
    ];
    for (name, change) in cases {
        for local_only in [true, false] {
            let mut steps = turn();
            change(&mut steps);
            let fake = chat(local_only, steps).await;
            let result = compact(&fake, local_only).await;
            assert_eq!(result["status"], "failed", "{name}: {result}");
            assert_eq!(result["error"]["message"], NOT_COMPACTED, "{name}: {result}");
            assert_eq!(entries(&fake).len(), usize::from(local_only), "{name}");
        }
    }
}

#[tokio::test]
async fn an_older_codex_is_not_compacted() {
    for local_only in [true, false] {
        let fake = chat(local_only, turn()).await;
        super::stream::age(&fake);
        let result = compact(&fake, local_only).await;
        assert_eq!(result["status"], "failed", "{result}");
        let message = result["error"]["message"].as_str().unwrap();
        assert!(message.contains("0.180.0"), "{message}");
        assert!(sent(&fake, "thread/compact/start").is_empty(), "{local_only}");
    }
}

#[tokio::test]
async fn a_rejected_request_is_no_compaction() {
    let rejected = json!({"send":{"id":9, "error":{"code":-32600, "message":"no"}}});
    let fake = chat(false, vec![rejected]).await;
    let result = compact(&fake, false).await;
    assert_eq!(result["error"]["message"], NOT_COMPACTED, "{result}");
}

#[tokio::test]
async fn a_server_request_ends_the_compaction_and_drops_the_entry() {
    let mut steps = turn();
    steps.insert(4, json!({"send":{"id":50, "method":"item/commandExecution/requestApproval",
        "params":{}}}));
    let fake = chat(true, steps).await;
    let result = compact(&fake, true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(entries(&fake).is_empty(), "a contradicted chat is resumed no more");
}

/// The entry is away while the chat is rewritten and back after the deadline.
#[tokio::test]
async fn a_deadline_after_the_request_keeps_the_entry() {
    let mut steps = turn();
    steps.truncate(4);
    steps.push(json!({"sleep_ms":60000}));
    let fake = chat(true, steps).await;
    let run = dispatch(&fake, frame(&fake, json!({"deadline_seconds":6.0})), true);
    let during = async {
        while sent(&fake, "thread/compact/start").is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        entries(&fake).len()
    };
    let (result, during) = tokio::join!(run, during);
    assert_eq!((during, entries(&fake).len()), (0, 1), "{result}");
    assert_eq!(result["status"], "timed_out", "{result}");
}

#[tokio::test]
async fn a_compaction_that_ends_before_the_request_keeps_the_entry() {
    let fake = chat(true, Vec::new()).await;
    let mut script = Server::resumed().script();
    script.truncate(8);
    script.push(json!({"sleep_ms":60000}));
    install_script(&fake, script);
    let result = dispatch(&fake, frame(&fake, json!({"deadline_seconds":6.0})), true).await;
    assert_eq!(result["status"], "timed_out", "{result}");
    assert!(sent(&fake, "thread/compact/start").is_empty());
    assert_eq!(entries(&fake).len(), 1);
}

/// Before the request nothing was rewritten, after it Codex may still be at it.
/// Either way the chat stays known.
#[tokio::test]
async fn a_cancel_around_the_request_keeps_the_entry() {
    let proving = |fake: &Fake| {
        let mut script = Server::resumed().script();
        script.truncate(8);
        script.push(json!({"sleep_ms":60000}));
        install_script(fake, script);
    };
    for after_the_request in [false, true] {
        let mut steps = turn();
        steps.truncate(4);
        steps.push(json!({"sleep_ms":60000}));
        let fake = chat(true, steps).await;
        let sent_method = if after_the_request {
            "thread/compact/start"
        } else {
            proving(&fake);
            "config/read"
        };
        let cancel = received(&fake, sent_method, Duration::from_secs(1));
        let (result, _) = dispatch_cancelling(&fake, frame(&fake, json!({})), true, cancel).await;
        assert_eq!(result["status"], "cancelled", "{after_the_request}: {result}");
        assert_eq!(sent(&fake, "thread/compact/start").len(), usize::from(after_the_request));
        assert_eq!(entries(&fake).len(), 1, "{after_the_request}");
    }
}
