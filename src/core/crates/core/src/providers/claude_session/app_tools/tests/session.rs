//! App-only sessions through the session dispatcher and fake processes.

use super::*;

/// Send each step's command once its event arrived. `touch` creates a file.
pub(super) async fn chat(fake: &Fake, steps: &[(&str, Value)]) -> (Value, Vec<Value>) {
    chat_with(fake, json!({}), steps).await
}

pub(super) async fn chat_with(fake: &Fake, settings: Value, steps: &[(&str, Value)]) -> (Value, Vec<Value>) {
    process::start_test_spawner();
    let mut request = fake.request.clone();
    for key in [
        "run_id",
        "prompt",
        "deadline_seconds",
        "tool_inventory",
        "run_usage",
    ] {
        request.as_object_mut().unwrap().remove(key);
    }
    request["type"] = json!("open_session");
    request["session_ref"] = json!("chat");
    request["session"] = json!("ephemeral");
    for (key, value) in settings.as_object().unwrap() {
        request[key] = value.clone();
    }
    let opened = crate::wire::protocol::parse_frame(request.to_string().as_bytes(), true);
    let writer = Writer::new();
    let (ready, receive) = oneshot::channel();
    let serve = crate::serve(|_, sender, close, _| {
        sender.try_send(opened).unwrap();
        assert!(ready.send((sender, close)).is_ok());
        Ok((writer.clone(), || ()))
    });
    let drive = async {
        let (sender, close) = receive.await.unwrap();
        let mut events = Vec::new();
        for (number, (awaited, command)) in steps.iter().enumerate() {
            if let Some(name) = awaited.strip_prefix("file:") {
                tokio::time::timeout(PATIENCE, async {
                    while !fake.directory.join(name).is_file() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("missing fake receipt {name}"));
            } else {
                wait_event(&writer, &mut events, awaited, |event| {
                    event.to_string().contains(awaited)
                })
                .await;
            }
            if let Some(name) = command["touch"].as_str() {
                fs::write(fake.directory.join(name), "").unwrap();
                continue;
            }
            let id = format!("c{number}");
            if command["type"] == "close" {
                // The stdin reader passes a close on this way, ahead of the queue.
                close.send_replace(Some(id));
                break;
            }
            let mut command = command.as_object().unwrap().clone();
            let rejection = command.remove("expect_error");
            sender
                .send(Inbound::Command(id.clone(), command))
                .await
                .unwrap();
            if let Some(rejection) = rejection {
                wait_event(&writer, &mut events, &id, |event| {
                    if event["kind"] != "command_result" || event["data"]["command_id"] != id {
                        return false;
                    }
                    assert_eq!(event["data"]["error"]["code"], rejection, "{event}");
                    true
                })
                .await;
            }
        }
        (events, sender, close)
    };
    let (code, (mut events, _sender, _close)) = tokio::join!(
        crate::rules::evidence::APP_TOOLS_TEST_MINIMUM.scope(
            [2, 1, 353],
            crate::system::claims::TEST_NAMESPACE.scope(
                fake.directory.clone(),
                process::CHILD_ENVIRONMENT.scope(fake.environment(), serve),
            ),
        ),
        drive,
    );
    assert_eq!(code, 0);
    while let Some(event) = writer.take_session_event() {
        events.push(event);
    }
    (writer.take_finished_for_test().unwrap(), events)
}

async fn wait_event(
    writer: &Writer,
    events: &mut Vec<Value>,
    description: &str,
    matches: impl Fn(&Value) -> bool,
) {
    tokio::time::timeout(PATIENCE, async {
        loop {
            let Some(event) = writer.take_session_event() else {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            };
            let found = matches(&event);
            events.push(event);
            if found {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {description}, events: {events:?}"));
}

pub(super) fn waiting_for(name: &str) -> Value {
    json!({"wait_for_file":name, "timeout_ms":30_000})
}

fn poll() -> Value {
    expect("mcp_status")["expect"].clone()
}

pub(super) fn prompt(text: &str) -> Value {
    json!({"expect":{"type":"user", "message":{"content":text}}, "defer":[poll()]})
}

fn used(id: &str) -> Value {
    json!({"send":{"type":"assistant", "session_id":ID, "message":{"id":format!("m-{id}"), "content":[
        {"type":"tool_use", "id":id, "name":"mcp__app__ping", "input":{"n":1}}]}}})
}

fn settled(id: &str) -> Value {
    json!({"send":{"type":"user", "session_id":ID, "message":{"content":[
        {"type":"tool_result", "tool_use_id":id, "content":"pong"}]}}})
}

pub(super) fn send(text: &str) -> Value {
    json!({"type":"send", "text":text})
}

/// Attest a session, then play the turns.
pub(super) fn playing(turns: impl FnOnce(&Fake) -> Vec<Value>) -> Fake {
    let mut script = starting();
    script.push(response(json!({"mcpServers":[server("connected")]})));
    let fake = Fake::new(script);
    let turns = turns(&fake);
    update(&fake, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.extend(turns);
        *script = with_notices(script);
        // The core may close stdout right after the last result.
        script.pop_if(|step| step["send"]["type"] == "command_lifecycle");
    });
    fake
}

/// Add steps to the app server, which has finished its handshake.
fn serving_then(fake: &Fake, steps: Vec<Value>) {
    rewrite(fake, "server.json", |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.extend(steps);
        for step in script {
            // A session has no deadline that ends it before this wait does.
            if step.get("expect").is_some() && step.get("timeout_ms").is_none() {
                step["timeout_ms"] = json!(PATIENCE_MS);
            }
        }
    });
}

pub(super) fn interrupted() -> Value {
    json!({"expect":{"type":"control_request", "request":{"subtype":"interrupt"}},
        "capture":{"id":"/request_id"}, "defer":[poll()]})
}

pub(super) fn session_result() -> Value {
    let mut frame = result();
    frame["send"]["uuid"] = json!(crate::providers::session_events::PromptIds::default().next());
    frame
}

pub(super) fn aborted() -> Value {
    let mut aborted = session_result();
    aborted["send"]["subtype"] = json!("error_during_execution");
    aborted["send"]["terminal_reason"] = json!("aborted_streaming");
    aborted["send"]["is_error"] = json!(true);
    aborted
}

pub(super) fn refused(control: &str) -> Value {
    answer(control, json!({"error":{}}))
}

pub(super) fn outcomes(events: &[Value]) -> Vec<&str> {
    let ended = events
        .iter()
        .filter(|event| event["kind"] == "turn_finished");
    ended
        .map(|event| event["data"]["outcome"].as_str().unwrap())
        .collect()
}

/// How many calls reached the app.
fn relayed(fake: &Fake) -> usize {
    let methods = fake.app_methods();
    methods
        .iter()
        .filter(|method| *method == "tools/call")
        .count()
}

#[tokio::test]
async fn app_tools_session_runs_turns_and_refuses_an_earlier_call() {
    let fake = playing(|fake| {
        let mut script = Vec::new();
        for id in ["toolu_1", "toolu_2"] {
            script.extend([
                prompt(id),
                init(fake, &[]),
                used(id),
                call(id, id, "ping"),
                answer(id, json!({"result":{"content":[{"text":"pong"}]}})),
                settled(id),
                session_result(),
            ]);
        }
        script.extend([
            prompt("third"),
            init(fake, &[]),
            // The first turn's record arrives again and must not announce its ID.
            used("toolu_1"),
            call("stale", "toolu_1", "ping"),
            answer("stale", json!({"error":{}})),
            session_result(),
        ]);
        script
    });
    let pong = [
        json!({"expect":{"method":"tools/call"}, "capture":{"rpc":"/id"}}),
        json!({"send":{"jsonrpc":"2.0", "id":{"$var":"rpc"}, "result":{"content":[{"type":"text","text":"pong"}]}}}),
    ];
    serving_then(&fake, [pong.clone(), pong].concat());
    let (finished, events) = chat(
        &fake,
        &[
            ("awaiting_attestation", send("toolu_1")),
            ("turn_finished", send("toolu_2")),
            ("turn_finished", send("third")),
            ("turn_finished", json!({"type":"close"})),
        ],
    )
    .await;
    assert_eq!(
        finished["session"]["status"], "closed",
        "{finished} {events:?}"
    );
    transcript(&fake);
    assert_eq!(outcomes(&events), ["completed"; 3], "{events:?}");
    assert_eq!(relayed(&fake), 2);
}

#[tokio::test]
async fn app_tools_session_requires_current_init_and_stream_ownership() {
    let fake = playing(|fake| {
        let mut first = prompt("first");
        first["capture"] = json!({"previous":"/uuid"});
        let mut delayed = init(fake, &[]);
        delayed["send"]["user_message_uuid"] = json!({"$var":"previous"});
        let start = |id| {
            json!({"send":{"type":"stream_event", "session_id":ID, "event":{
                "type":"message_start", "message":{"id":id, "role":"assistant", "content":[]}
            }}})
        };
        let partial = |id| {
            json!({"send":{"type":"stream_event", "session_id":ID, "event":{
                "type":"content_block_start", "content_block":{
                    "type":"tool_use", "name":"mcp__app__ping", "id":id, "input":{}
                }
            }}})
        };
        vec![
            first,
            init(fake, &[]),
            session_result(),
            start("between-turns"),
            call("unknown", "seen-in-gap", "ping"),
            refused("unknown"),
            json!({"touch":"gap-refused"}),
            prompt("second"),
            delayed,
            used("before-init"),
            call("early", "before-init", "ping"),
            refused("early"),
            init(fake, &[]),
            partial("late-partial"),
            call("late", "late-partial", "ping"),
            refused("late"),
            used("seen-in-gap"),
            call("reused", "seen-in-gap", "ping"),
            refused("reused"),
            start("current"),
            partial("current-partial"),
            call("good", "current-partial", "ping"),
            answer("good", json!({"result":{"content":[]}})),
            settled("current-partial"),
            session_result(),
        ]
    });
    serving_then(
        &fake,
        vec![
            json!({"expect":{"method":"tools/call", "params":{"_meta":{"claudecode/toolUseId":"current-partial"}}},
            "capture":{"rpc":"/id"}}),
            json!({"send":{"jsonrpc":"2.0", "id":{"$var":"rpc"}, "result":{"content":[]}}}),
        ],
    );
    let (finished, events) = chat(
        &fake,
        &[
            ("awaiting_attestation", send("first")),
            // The refusal comes before the next prompt, as the fake expects.
            ("turn_finished", json!({"touch":"first-turn-ended"})),
            ("file:gap-refused", send("second")),
            ("turn_finished", json!({"type":"close"})),
        ],
    )
    .await;
    assert_eq!(
        finished["session"]["status"], "closed",
        "{finished} {events:?}"
    );
    transcript(&fake);
    assert_eq!(outcomes(&events), ["completed", "completed"]);
    assert_eq!(relayed(&fake), 1);
}

fn stream(event: Value) -> Value {
    json!({"send":{"type":"stream_event", "session_id":ID, "event":event}})
}

fn text_delta(text: &str) -> Value {
    stream(json!({"type":"content_block_delta", "delta":{"type":"text_delta", "text":text}}))
}

#[tokio::test]
async fn app_tools_session_drops_text_from_a_replayed_stream() {
    let start = |id| {
        stream(json!({
            "type":"message_start", "message":{"id":id, "role":"assistant", "content":[]}
        }))
    };
    let fake = playing(|fake| {
        vec![
            stream(json!({"type":"ping"})),
            prompt("first"),
            init(fake, &[]),
            start("first-message"),
            stream(json!({"type":"message_stop"})),
            session_result(),
            stream(json!({"type":"future_notice"})),
            prompt("second"),
            init(fake, &[]),
            start("first-message"),
            text_delta("stale text"),
            stream(json!({"type":"message_stop"})),
            start("second-message"),
            text_delta("fresh text"),
            session_result(),
        ]
    });
    let (finished, events) = chat(
        &fake,
        &[
            ("awaiting_attestation", send("first")),
            ("turn_finished", send("second")),
            ("turn_finished", json!({"type":"close"})),
        ],
    )
    .await;
    assert_eq!(
        finished["session"]["status"], "closed",
        "{finished} {events:?}"
    );
    assert_eq!(outcomes(&events), ["completed", "completed"]);
    assert!(
        !events
            .iter()
            .any(|event| event.to_string().contains("stale text"))
    );
    assert!(
        events
            .iter()
            .any(|event| event.to_string().contains("fresh text"))
    );
}

#[tokio::test]
async fn app_tools_run_accepts_standalone_deltas_and_stream_notices() {
    let fake = Fake::new(released());
    update(&fake, |scenario| {
        let steps = scenario["session"]["script"].as_array_mut().unwrap();
        steps.insert(0, stream(json!({"type":"ping"})));
    });
    let turn = [
        init(&fake, &[]),
        text_delta("standalone"),
        result(),
        stream(json!({"type":"future_notice"})),
    ];
    play(&fake, turn);
    let (finished, _) = fake.run().await;
    assert_eq!(finished["status"], "succeeded", "{finished}");
}

#[tokio::test]
async fn app_tools_session_requires_a_result_id() {
    let fake = playing(|fake| vec![prompt("first"), init(fake, &[]), result()]);
    let (finished, _) = chat_with(
        &fake,
        json!({"idle_close_seconds":1.0}),
        &[("awaiting_attestation", send("first"))],
    )
    .await;
    assert_eq!(
        finished["session"]["error"]["code"], "protocol_error",
        "{finished}"
    );
    assert!(
        finished["session"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("result.uuid")
    );
}

#[tokio::test]
async fn app_tools_session_accepts_other_pre_init_errors_after_interrupt() {
    let fake = playing(|fake| {
        let mut failure = aborted();
        failure["send"]
            .as_object_mut()
            .unwrap()
            .remove("terminal_reason");
        vec![
            prompt("first"),
            json!({"touch":"prompt-read"}),
            interrupted(),
            failure,
            response(json!({})),
            prompt("second"),
            init(fake, &[]),
            session_result(),
        ]
    });
    let (finished, events) = chat(
        &fake,
        &[
            ("awaiting_attestation", send("first")),
            ("file:prompt-read", json!({"type":"interrupt"})),
            ("turn_finished", send("second")),
            ("turn_finished", json!({"type":"close"})),
        ],
    )
    .await;
    assert_eq!(
        finished["session"]["status"], "closed",
        "{finished} {events:?}"
    );
    assert_eq!(outcomes(&events), ["failed", "completed"]);
}

#[tokio::test]
async fn app_tools_session_rejects_success_before_init_even_after_interrupt() {
    let fake = playing(|_| {
        vec![
            prompt("first"),
            json!({"touch":"prompt-read"}),
            interrupted(),
            response(json!({})),
            session_result(),
        ]
    });
    let (finished, _) = chat(
        &fake,
        &[
            ("awaiting_attestation", send("first")),
            ("file:prompt-read", json!({"type":"interrupt"})),
        ],
    )
    .await;
    assert_eq!(
        finished["session"]["error"]["code"], "protocol_error",
        "{finished}"
    );
    assert!(
        finished["session"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("before valid app_tools system/init")
    );
}

#[tokio::test]
async fn app_tools_session_drops_replayed_pre_init_interrupt_result() {
    let fake = playing(|fake| {
        let mut ending = aborted();
        ending["send"]["uuid"] = json!("00000000-0000-4000-8000-000000000001");
        vec![
            prompt("first"),
            json!({"touch":"prompt-read"}),
            interrupted(),
            ending.clone(),
            response(json!({})),
            prompt("second"),
            init(fake, &[]),
            ending,
            session_result(),
        ]
    });
    let (finished, events) = chat(
        &fake,
        &[
            ("awaiting_attestation", send("first")),
            ("file:prompt-read", json!({"type":"interrupt"})),
            ("turn_finished", send("second")),
            ("turn_finished", json!({"type":"close"})),
        ],
    )
    .await;
    assert_eq!(
        finished["session"]["status"], "closed",
        "{finished} {events:?}"
    );
    transcript(&fake);
    assert_eq!(outcomes(&events), ["interrupted", "completed"]);
}

#[tokio::test]
async fn app_tools_session_accepts_both_orders_of_result_and_interrupt_reply() {
    for result_first in [true, false] {
        let fake = playing(|fake| {
            let reply = response(json!({}));
            let end = if result_first {
                [session_result(), reply]
            } else {
                [reply, aborted()]
            };
            let mut script = vec![
                prompt("first"),
                init(fake, &[]),
                // The core answers this after it took the init. A stop before
                // that would rightly be sent a second time.
                message(
                    "started",
                    json!({"jsonrpc":"2.0", "id":98, "method":"ping"}),
                ),
                answer("started", json!({"id":98, "result":{}})),
                json!({"touch":"prompt-read"}),
                interrupted(),
                end[0].clone(),
                message(
                    "barrier",
                    json!({"jsonrpc":"2.0", "id":99, "method":"ping"}),
                ),
                answer("barrier", json!({"id":99, "result":{}})),
                json!({"touch":"first-half-processed"}),
                waiting_for("release-second-half"),
                end[1].clone(),
            ];
            script.extend([prompt("second"), init(fake, &[]), session_result()]);
            script
        });
        let (finished, events) = chat(
            &fake,
            &[
                ("awaiting_attestation", send("first")),
                ("file:prompt-read", json!({"type":"interrupt"})),
                ("file:first-half-processed", json!({"type":"interrupt"})),
                (
                    "file:first-half-processed",
                    json!({
                        "type":"send", "text":"premature", "expect_error":"turn_active"
                    }),
                ),
                (
                    "file:first-half-processed",
                    json!({"touch":"release-second-half"}),
                ),
                ("turn_finished", send("second")),
                ("turn_finished", json!({"type":"close"})),
            ],
        )
        .await;
        assert_eq!(
            finished["session"]["status"], "closed",
            "{result_first} {finished} {events:?}"
        );
        let sent = transcript(&fake);
        assert_eq!(
            sent.iter()
                .filter(|frame| frame["request"]["subtype"] == "interrupt")
                .count(),
            1
        );
        for id in ["c1", "c2"] {
            assert!(
                events.iter().any(|event| event["kind"] == "command_result"
                    && event["data"]["command_id"] == id
                    && event["data"]["outcome"] == "accepted"),
                "{id}: {events:?}"
            );
        }
        let first = if result_first {
            "completed"
        } else {
            "interrupted"
        };
        assert_eq!(outcomes(&events), [first, "completed"], "{result_first}");
    }
}

#[tokio::test]
async fn app_tools_session_refuses_a_call_between_turns() {
    let fake = playing(|fake| {
        vec![
            prompt("first"),
            init(fake, &[]),
            // Announced in the turn, but only requested after its result.
            used("toolu_1"),
            session_result(),
            call("gap", "toolu_1", "ping"),
            refused("gap"),
            json!({"touch":"gap-refused"}),
            prompt("second"),
            init(fake, &[]),
            session_result(),
        ]
    });
    let (finished, events) = chat(
        &fake,
        &[
            ("awaiting_attestation", send("first")),
            // The refusal comes before the next prompt, as the fake expects.
            ("turn_finished", json!({"touch":"first-turn-ended"})),
            ("file:gap-refused", send("second")),
            ("turn_finished", json!({"type":"close"})),
        ],
    )
    .await;
    assert_eq!(
        finished["session"]["status"], "closed",
        "{finished} {events:?}"
    );
    transcript(&fake);
    assert_eq!(outcomes(&events), ["completed"; 2]);
    assert_eq!(relayed(&fake), 0);
}

#[tokio::test]
async fn app_tools_session_interrupt_before_init_keeps_the_turn_closed() {
    for opened in [true, false] {
        let fake = playing(|fake| {
            let mut script = vec![
                prompt("first"),
                json!({"touch":"prompt-read"}),
                interrupted(),
                response(json!({})),
            ];
            if opened {
                script.extend([
                    init(fake, &[]),
                    // Claude ignored the first stop, so it is sent again.
                    interrupted(),
                    response(json!({})),
                    used("toolu_1"),
                    call("c1", "toolu_1", "ping"),
                    refused("c1"),
                ]);
            }
            script.extend([
                aborted(),
                prompt("second"),
                init(fake, &[]),
                session_result(),
            ]);
            script
        });
        let (finished, events) = chat(
            &fake,
            &[
                ("awaiting_attestation", send("first")),
                ("file:prompt-read", json!({"type":"interrupt"})),
                ("turn_finished", send("second")),
                ("turn_finished", json!({"type":"close"})),
            ],
        )
        .await;
        assert_eq!(
            finished["session"]["status"], "closed",
            "{opened} {finished} {events:?}"
        );
        transcript(&fake);
        assert_eq!(outcomes(&events), ["interrupted", "completed"], "{opened}");
        assert_eq!(relayed(&fake), 0, "{opened}");
    }
}

/// A turn with one call that the app never answers. The interrupt withdraws it
/// and refuses the next one.
fn unanswered() -> Fake {
    let fake = playing(|fake| {
        vec![
            prompt("first"),
            init(fake, &[]),
            used("toolu_1"),
            call("c1", "toolu_1", "ping"),
            interrupted(),
            refused("c1"),
            used("toolu_2"),
            call("c2", "toolu_2", "ping"),
            refused("c2"),
            // A closing session stops reading at the reply to its interrupt.
            aborted(),
            response(json!({})),
        ]
    });
    serving_then(&fake, vec![json!({"expect":{"method":"tools/call"}})]);
    fake
}

#[tokio::test]
async fn app_tools_session_close_withdraws_the_open_call() {
    let fake = unanswered();
    let (finished, events) = chat(
        &fake,
        &[
            ("awaiting_attestation", send("first")),
            ("\"started\"", json!({"type":"close"})),
        ],
    )
    .await;
    assert_eq!(
        finished["session"]["status"], "closed",
        "{finished} {events:?}"
    );
    transcript(&fake);
    assert_eq!(outcomes(&events), ["interrupted"]);
    assert_eq!(relayed(&fake), 1);
}

#[tokio::test]
async fn app_tools_session_turn_deadline_withdraws_the_open_call_and_idle_closes() {
    let fake = unanswered();
    let (finished, events) = chat_with(
        &fake,
        json!({"turn_deadline_seconds":5.0, "idle_close_seconds":1.0}),
        &[("awaiting_attestation", send("first"))],
    )
    .await;
    assert_eq!(
        finished["session"]["status"], "closed",
        "{finished} {events:?}"
    );
    transcript(&fake);
    assert_eq!(outcomes(&events), ["interrupted"]);
}

#[tokio::test]
async fn app_tools_session_startup_has_a_deadline() {
    let fake = playing(|_| Vec::new());
    update(&fake, |scenario| {
        scenario["session"]["script"] = json!([{"wait_for_file":"never", "timeout_ms":60_000}]);
    });
    let limit = json!({"startup_timeout_seconds":2.0});
    let (finished, events) = chat_with(&fake, limit, &[]).await;
    assert_eq!(
        finished["session"]["status"], "timed_out",
        "{finished} {events:?}"
    );
    assert!(outcomes(&events).is_empty());
}

#[tokio::test]
async fn app_tools_session_fails_a_turn_without_init() {
    let fake = playing(|_| {
        vec![
            prompt("first"),
            interrupted(),
            response(json!({})),
            aborted(),
        ]
    });
    let (finished, events) = chat(&fake, &[("awaiting_attestation", send("first"))]).await;
    let message = finished["session"]["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("system/init before its deadline"),
        "{finished}"
    );
    assert_eq!(outcomes(&events), ["failed"], "{events:?}");
}

#[tokio::test]
async fn app_tools_session_ends_when_the_app_server_is_lost() {
    let lost = |fake: &Fake, step: Value| serving_then(fake, vec![step, json!({"exit":0})]);
    let idle = playing(|fake| vec![prompt("first"), init(fake, &[]), session_result()]);
    lost(&idle, json!({"wait_for_file":"lose", "timeout_ms":60_000}));
    let calling = playing(|fake| {
        vec![
            prompt("first"),
            init(fake, &[]),
            used("toolu_1"),
            call("c1", "toolu_1", "ping"),
            json!({"wait_for_file":"never", "timeout_ms":60_000}),
        ]
    });
    lost(&calling, json!({"expect":{"method":"tools/call"}}));
    for (fake, steps, outcome) in [
        (
            &idle,
            vec![("turn_finished", json!({"touch":"lose"}))],
            "completed",
        ),
        (&calling, vec![], "failed"),
    ] {
        let start = [("awaiting_attestation", send("first"))];
        let steps: Vec<_> = start.into_iter().chain(steps).collect();
        let (finished, events) = chat(fake, &steps).await;
        let session = &finished["session"];
        assert_eq!(session["status"], "failed", "{finished} {events:?}");
        assert_eq!(session["error"]["reason"], "app_server_lost", "{finished}");
        assert_eq!(outcomes(&events), [outcome], "{events:?}");
    }
    // The failure itself ends Claude's open call, ahead of any interrupt.
    let sent = calling.observed();
    let mut replies = sent.iter().map(|row| &row["received"]).filter(|frame| {
        frame["response"]["request_id"] == "c1" || frame["request"]["subtype"] == "interrupt"
    });
    let first = replies.next().expect("an answer");
    let answer = &first["response"]["response"]["mcp_response"];
    assert!(answer["error"].is_object(), "{first}");
}

#[test]
fn app_tools_session_refuses_settings_of_other_profiles() {
    let base = json!({"permissions":"app_tools", "session":"ephemeral", "app_tools":{
        "command":std::env::current_exe().unwrap(), "args":[], "allowed_tools":["ping"]}});
    let parse = |provider, frame: &Value| {
        let mut frame = frame.clone();
        frame["type"] = json!("open_session");
        frame["session_ref"] = json!("chat");
        frame["provider"] = json!("claude");
        frame["cwd"] = json!(".");
        let text = frame.to_string();
        let Inbound::OpenSession(_, Some(frame)) =
            crate::wire::protocol::parse_frame(text.as_bytes(), true)
        else {
            panic!("attributable request");
        };
        session_config(provider, &frame)
    };
    assert!(parse(Provider::Claude, &base).unwrap().is_some());
    assert!(parse(Provider::Codex, &base).is_err());
    for (key, value) in [
        ("resume_session_id", json!(ID)),
        ("title", json!("Synthetic")),
        ("workspace_trusted", json!(true)),
        ("trust_workspace", json!(false)),
        ("approval_mode", json!("ask")),
        ("acknowledge_unrestricted", json!(false)),
        ("approval_policy", json!("app_server")),
        ("approval_timeout_seconds", json!(1.0)),
        ("env_passthrough", json!([])),
        ("native_tools", json!([])),
        ("session", json!("persistent")),
        ("session", Value::Null),
        ("permissions", json!("user_cli")),
        ("app_tools", Value::Null),
    ] {
        let mut frame = base.clone();
        frame[key] = value;
        assert!(parse(Provider::Claude, &frame).is_err(), "{key}");
    }
    let mut native = base.clone();
    native["app_tools"]["native_tools"] = json!(["Read"]);
    assert!(parse(Provider::Claude, &native).is_err());
}

/// More of one record than a run with the test limit accepts.
fn flood(record: &Value) -> Value {
    json!({"stdout":format!("{record}\n"), "repeat":FLOOD_LIMIT + 1})
}

const FLOOD_LIMIT: u32 = 100;

#[tokio::test]
async fn app_tools_run_ends_at_its_limit_of_informational_records() {
    for (kind, status) in [("synthetic", "failed"), ("keep_alive", "succeeded")] {
        let fake = Fake::new(released());
        play(&fake, [init(&fake, &[]), flood(&json!({"type":kind})), result()]);
        let (result, _) = TEST_MAX_IGNORED.scope(FLOOD_LIMIT, fake.run()).await;
        assert_eq!(result["status"], status, "{kind}: {result}");
        if status == "failed" {
            let message = result["error"]["message"].as_str().unwrap();
            assert!(message.contains("too many informational"), "{result}");
        }
    }
}

#[tokio::test]
async fn app_tools_session_accepts_more_informational_records_than_a_run() {
    let fake = playing(|fake| {
        let turn = |text| {
            let floods = [
                flood(&json!({"type":"synthetic", "session_id":ID})),
                flood(&json!({"type":"synthetic_mode", "permissionMode":"dontAsk"})),
                flood(&json!({"type":"keep_alive"})),
            ];
            [
                vec![prompt(text), init(fake, &[])],
                floods.to_vec(),
                vec![session_result()],
            ]
            .concat()
        };
        [turn("first"), turn("second")].concat()
    });
    let steps = [
        ("awaiting_attestation", send("first")),
        ("turn_finished", send("second")),
        ("turn_finished", json!({"type":"close"})),
    ];
    let (finished, events) = TEST_MAX_IGNORED
        .scope(FLOOD_LIMIT, chat(&fake, &steps))
        .await;
    assert_eq!(
        finished["session"]["status"], "closed",
        "{finished} {events:?}"
    );
    assert_eq!(outcomes(&events), ["completed"; 2]);
}

/// Two servers expose ping. Claude deliberately uses the same RPC ID for both.
pub(super) fn named_servers(interactive: bool, lost: bool) -> Fake {
    let second = "other-server";
    let mut script = starting();
    let mut handshake = script[1..7].to_vec();
    for step in &mut handshake {
        if let Some(id) = step["send"]["request_id"].as_str() {
            step["send"]["request_id"] = json!(format!("second-{id}"));
            step["send"]["request"]["server_name"] = json!(second);
        } else {
            step["expect"]["response"]["request_id"] = json!(format!(
                "second-{}",
                step["expect"]["response"]["request_id"].as_str().unwrap()
            ));
        }
    }
    script.splice(7..7, handshake);
    let status = response(json!({"mcpServers":[
        server("connected"),
        {"name":second,"status":"connected","source":"sdk","tools":[{"name":"ping"}]},
    ]}));
    script.extend([status.clone(), prompt(PROMPT)]);
    let mut fake = Fake::new(script);
    let first = fake.request["app_tools"].clone();
    let mut other = first.clone();
    other["args"][0] = json!(fake.directory.join("other.json"));
    fake.request["app_tools"] = json!({"servers":[["app",first],[second,other]]});

    let mut initialized = init(&fake, &[]);
    initialized["send"]["tools"] = json!(["mcp__app__ping", "mcp__other-server__ping"]);
    initialized["send"]["mcp_servers"][0]["name"] = json!("app");
    let mut other_status = initialized["send"]["mcp_servers"][0].clone();
    other_status["name"] = json!(second);
    initialized["send"]["mcp_servers"]
        .as_array_mut()
        .unwrap()
        .push(other_status);
    let mut announce_other = used("two");
    announce_other["send"]["message"]["content"][0]["name"] = json!("mcp__other-server__ping");
    let relay = |control: &str, id: &str, server: &str| {
        let mut frame = call(control, id, "ping");
        frame["send"]["request"]["server_name"] = json!(server);
        frame["send"]["request"]["message"]["id"] = json!(7);
        frame
    };
    let forwarded = |control: &str, code: &str| {
        answer(
            control,
            json!({"id":7,"result":{"content":[{"type":"text","text":code}]}}),
        )
    };
    update(&fake, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        if !interactive {
            script.push(expect("mcp_status"));
        }
        script.extend([
            initialized,
            used("one"),
            relay("cross", "one", second),
            answer("cross", json!({"id":7,"error":{"code":-32602}})),
            relay("one", "one", "app"),
            announce_other,
            relay("two", "two", second),
        ]);
        if lost {
            script.push(waiting_for("never"));
        } else {
            script.extend([
                forwarded("two", "two"),
                forwarded("one", "one"),
                settled("one"),
                settled("two"),
            ]);
            script.push(if interactive {
                session_result()
            } else {
                result()
            });
            if !interactive {
                script.push(status);
            }
        }
    });
    let application = |id, code, mut steps: Vec<Value>| {
        let mut script = serving();
        script.insert(0, json!({"write_pid":format!("{code}.pid")}));
        script.push(json!({"expect":{"id":id,"method":"tools/call","params":{
            "name":"ping","_meta":{"claudecode/toolUseId":code},
        }}, "timeout_ms":PATIENCE_MS}));
        script.append(&mut steps);
        json!({"observe":format!("{code}.jsonl"),"session":{
            "script":script, "eof_timeout_ms":PATIENCE_MS, "allow_unexpected":true,
        }})
    };
    let reply = |id, code| json!({"send":{"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":code}]}}});
    for (name, scenario) in [
        (
            "server.json",
            application(
                3,
                "one",
                vec![
                    json!({"touch":"first-received"}),
                    waiting_for("second-received"),
                    reply(3, "one"),
                ],
            ),
        ),
        (
            "other.json",
            application(
                4,
                "two",
                if lost {
                    vec![waiting_for("first-received"), json!({"exit":1})]
                } else {
                    vec![reply(4, "two")]
                },
            ),
        ),
    ] {
        fs::write(fake.directory.join(name), scenario.to_string()).unwrap();
    }
    // Claude releases the first reply only after receiving the second one.
    if !lost {
        update(&fake, |scenario| {
            let script = scenario["session"]["script"].as_array_mut().unwrap();
            let after_second = script
                .iter()
                .position(|step| step == &forwarded("two", "two"))
                .unwrap()
                + 1;
            script.insert(after_second, json!({"touch":"second-received"}));
        });
    }
    fake
}

/// Both servers started, and no process of either is left.
pub(super) fn assert_named_servers_gone(fake: &Fake) {
    for name in ["one", "two"] {
        let path = fake.directory.join(format!("{name}.pid"));
        assert!(!recorded_process_alive(&path), "{name} is still running");
    }
}

pub(super) fn assert_named_calls(fake: &Fake) {
    for name in ["one", "two"] {
        let log = fake.log(&format!("{name}.jsonl"));
        let ids = log
            .iter()
            .filter(|row| row["received"]["method"] == "tools/call")
            .map(|row| {
                row["received"]["params"]["_meta"]["claudecode/toolUseId"]
                    .as_str()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, [name], "{log:?}");
    }
    assert_named_servers_gone(fake);
}

#[tokio::test]
async fn app_tools_named_servers_run() {
    for lost in [false, true] {
        let fake = named_servers(false, lost);
        let (result, events) = fake.run().await;
        if lost {
            assert_eq!(result["error"]["reason"], "app_server_lost", "{result}");
        } else {
            assert_eq!(
                result["status"],
                "succeeded",
                "{result}, {:?}",
                fake.observed()
            );
            let mut replies = events
                .iter()
                .filter_map(|event| {
                    let call = &event["app_tool"];
                    (call["phase"] == "result").then(|| {
                        (
                            call["server"].as_str().unwrap(),
                            call["name"].as_str().unwrap(),
                        )
                    })
                })
                .collect::<Vec<_>>();
            replies.sort_unstable();
            assert_eq!(replies, [("app", "ping"), ("other-server", "ping")]);
            transcript(&fake);
        }
        assert_named_calls(&fake);
    }
}

#[tokio::test]
async fn app_tools_named_servers_session() {
    for lost in [false, true] {
        let fake = named_servers(true, lost);
        let mut steps = vec![("\"kind\":\"session\"", send(PROMPT))];
        if !lost {
            steps.push(("\"kind\":\"turn_finished\"", json!({"type":"close"})));
        }
        let (finished, events) = chat(&fake, &steps).await;
        if lost {
            assert_eq!(
                finished["session"]["error"]["reason"], "app_server_lost",
                "{finished}"
            );
        } else {
            assert_eq!(outcomes(&events), ["completed"], "{events:?}");
            let mut replies = events
                .iter()
                .filter_map(|event| {
                    let call = &event["data"];
                    (event["kind"] == "tool_call" && call["status"] == "completed").then(|| {
                        (
                            call["server"].as_str().unwrap(),
                            call["tool"].as_str().unwrap(),
                        )
                    })
                })
                .collect::<Vec<_>>();
            replies.sort_unstable();
            assert_eq!(replies, [("app", "ping"), ("other-server", "ping")]);
            transcript(&fake);
        }
        assert_named_calls(&fake);
    }
}

#[tokio::test]
async fn app_tools_long_parallel_calls_survive_their_heartbeats() {
    let beat = |id: &str, server: &str, number: usize| {
        let mut beat = relay::heartbeat(id, "ping", number);
        beat["tool_name"] = json!(format!("mcp__{server}__ping"));
        beat["session_id"] = json!(ID);
        json!({"send":beat})
    };
    for interactive in [false, true] {
        let fake = named_servers(interactive, false);
        update(&fake, |scenario| {
            let script = scenario["session"]["script"].as_array_mut().unwrap();
            let called = script
                .iter()
                .position(|step| step["send"]["request_id"] == "two")
                .unwrap();
            let open = (0..3).flat_map(|number| {
                [beat("one", "app", number), beat("two", "other-server", number)]
            });
            script.splice(called + 1..called + 1, open);
            // The last one crosses the results.
            let end = script.iter().position(|step| step["send"]["type"] == "result");
            script.insert(end.unwrap(), beat("one", "app", 3));
        });
        let (outcome, events) = if interactive {
            let steps = [
                ("awaiting_attestation", send(PROMPT)),
                ("turn_finished", json!({"type":"close"})),
            ];
            let (finished, events) = chat(&fake, &steps).await;
            assert_eq!(outcomes(&events), ["completed"], "{finished}");
            (finished["session"]["status"].clone(), events)
        } else {
            let (result, events) = fake.run().await;
            (result["status"].clone(), events)
        };
        let expected = if interactive { "closed" } else { "succeeded" };
        assert_eq!(outcome, expected, "{events:?}");
        assert!(!json!(events).to_string().contains("heartbeat"), "{events:?}");
        assert_named_calls(&fake);
    }
}

#[tokio::test]
async fn app_tools_named_servers_check_each_inventory_before_the_prompt() {
    let fake = named_servers(false, false);
    update(&fake, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        let reply = script.iter().position(|step| {
            step["send"]["response"]["response"]["mcpServers"].is_array()
        }).unwrap();
        script[reply]["send"]["response"]["response"]["mcpServers"][1]["tools"] =
            json!([{"name":"unlisted"}]);
        script.truncate(reply + 1);
    });
    let (result, _) = fake.run().await;
    assert_eq!(result["error"]["code"], "permission_denied", "{result}");
    assert!(
        transcript(&fake)
            .iter()
            .all(|frame| frame["type"] != "user")
    );
}

#[tokio::test]
async fn session_turn_usage_claude_app_only() {
    let fake = playing(|fake| {
        let mut input = prompt("usage");
        input["capture"] = json!({"prompt":"/uuid"});
        let mut counted = session_result();
        counted["send"]["user_message_uuid"] = json!({"$var":"prompt"});
        counted["send"]["num_turns"] = json!(2);
        counted["send"]["usage"] = json!({"input_tokens":3, "cache_read_input_tokens":20,
            "cache_creation_input_tokens":10, "output_tokens":5});
        vec![input, init(fake, &[]), waiting_for("usage-attested"), counted]
    });
    let (result, events) = chat(&fake, &[
        ("awaiting_attestation", send("usage")),
        (r#""state":"attested""#, json!({"touch":"usage-attested"})),
        ("turn_finished", json!({"type":"close"})),
    ]).await;
    assert_eq!(result["session"]["status"], "closed", "{result}");
    let expected = json!({"input_tokens":3, "cached_input_tokens":20, "cache_write_input_tokens":10,
        "output_tokens":5, "turns":2, "reasoning_tokens":null, "tool_calls":null});
    for kind in ["usage", "turn_finished"] {
        let event = events.iter().find(|event| event["kind"] == kind).expect(kind);
        assert_eq!(event["data"]["usage_summary"], expected, "{event}");
    }
}

#[tokio::test]
async fn session_turn_usage_claude_app_guard_checks_excluded_results() {
    for replay in [false, true] {
        let fake = playing(|fake| {
            let mut rejected = session_result();
            if replay {
                rejected["send"]["isReplay"] = json!(true);
                rejected["send"]["session_id"] = json!("foreign");
            } else {
                rejected["send"]["parent_tool_use_id"] = json!("nested-tool");
            }
            vec![prompt("usage"), init(fake, &[]), rejected]
        });
        let (finished, events) = chat(&fake, &[("awaiting_attestation", send("usage"))]).await;
        let error = &finished["session"]["error"];
        assert_eq!(error["code"], "permission_denied", "{finished}");
        assert_eq!(error["message"], if replay {
            "Claude reported a contradictory app_tools session ID."
        } else {
            "Claude reported an unexpected nested app_tools record."
        });
        assert!(!events.iter().any(|event| event["data"].get("usage_summary").is_some()));
    }
}

fn said(text: &str) -> Value {
    json!({"send":{"type":"assistant", "session_id":ID, "message":{"id":format!("m-{text}"),
        "model":"claude-haiku-4-5", "content":[{"type":"text", "text":text}]}}})
}

#[tokio::test]
async fn app_tools_session_fails_a_refused_command_and_takes_the_next_turn() {
    let fake = playing(|fake| {
        let mut refused = session_result();
        refused["send"]["num_turns"] = json!(0);
        vec![
            prompt("/compact"),
            init(fake, &[]),
            json!({"send":{"$template":"claude.command_refused", "session_id":ID}}),
            said("late"),
            refused,
            prompt("hello"),
            init(fake, &[]),
            said("Ready."),
            session_result(),
        ]
    });
    let (finished, events) = chat(
        &fake,
        &[
            ("awaiting_attestation", send("/compact")),
            ("turn_finished", send("hello")),
            ("turn_finished", json!({"type":"close"})),
        ],
    )
    .await;
    assert_eq!(finished["session"]["status"], "closed", "{finished} {events:?}");
    assert_eq!(outcomes(&events), ["failed", "completed"], "{events:?}");
    let ended: Vec<_> = events.iter().filter(|event| event["kind"] == "turn_finished").collect();
    assert_eq!(ended[0]["data"]["error"]["code"], "invalid_request", "{events:?}");
    let answers = events.iter().filter(|event| matches!(event["kind"].as_str(), Some("answer_snapshot" | "answer_delta")));
    let answers: Vec<_> = answers.map(|event| &event["data"]["text"]).collect();
    assert_eq!(answers, ["Ready."], "only the next turn answers: {events:?}");
}

/// The app relay follows no reset: its next `init` is another session.
#[tokio::test]
async fn a_reset_in_an_app_tools_session_ends_it_as_any_session_change() {
    let fake = playing(|fake| {
        let reset = json!({"send":{"type":"conversation_reset", "trigger":"clear",
            "session_id":ID, "user_message_uuid":{"$var":"prompt"}}});
        let mut other = init(fake, &[]);
        other["send"]["session_id"] = json!("00000000-0000-4000-8000-00000000c2b0");
        let mut first = prompt("/clear");
        first["capture"] = json!({"prompt":"/uuid"});
        vec![first, reset, other, session_result()]
    });
    let (result, events) = chat(&fake, &[("session", send("/clear"))]).await;
    assert_eq!(result["session"]["status"], "failed", "{events:?}");
}

fn context_reply(id: &Value) -> Value {
    json!({"send":{"type":"control_response","response":{"subtype":"success","request_id":id,
        "response":{"totalTokens":41, "maxTokens":1000}}}})
}

/// The guard lets the reply to the connection's own request pass, and only that.
#[tokio::test]
async fn app_tools_session_accepts_only_the_replies_it_asked_for() {
    let asked = || json!({"expect":{"type":"control_request", "request":{"subtype":"get_context_usage"}},
        "capture":{"context":"/request_id"}, "defer":[poll()]});
    for (foreign, status) in [(false, "closed"), (true, "failed")] {
        let fake = playing(|fake| {
            let id = if foreign { json!("context-9") } else { json!({"$var":"context"}) };
            let record = |fields: Value| {
                let mut frame = json!({"type":"system", "session_id":ID});
                frame.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
                json!({"send":frame})
            };
            vec![
                prompt("first"),
                init(fake, &[]),
                record(json!({"subtype":"status", "status":"compacting"})),
                record(json!({"subtype":"status", "status":null, "compact_result":"success"})),
                record(json!({"subtype":"compact_boundary", "uuid":"u1", "compact_metadata":{"trigger":"auto"}})),
                session_result(),
                asked(),
                context_reply(&id),
                // The same reply again is a late one and changes nothing.
                context_reply(&id),
                json!({"touch":"replied"}),
            ]
        });
        // A foreign reply ends the session by itself.
        let mut steps = vec![("awaiting_attestation", send("first"))];
        if !foreign {
            steps.push(("\"context\"", json!({"type":"close"})));
        }
        let (finished, events) = chat_with(&fake, json!({"context_events":true}), &steps).await;
        assert_eq!(finished["session"]["status"], status, "{finished} {events:?}");
        let kinds: Vec<&Value> = events.iter().map(|event| &event["kind"]).collect();
        if foreign {
            assert!(!kinds.contains(&&json!("context")), "{events:?}");
            continue;
        }
        let compactions: Vec<&Value> = events.iter().filter(|event| event["kind"] == "compaction")
            .map(|event| &event["data"]["status"]).collect();
        assert_eq!(compactions, ["started", "completed"], "{events:?}");
        let context = events.iter().find(|event| event["kind"] == "context").expect("reading");
        assert_eq!(context["data"], json!({"used_tokens":41, "window_tokens":1000}));
    }
}

/// A context reply passes the guard's mode and replay checks before it is taken.
#[tokio::test]
async fn app_tools_session_checks_a_context_reply_before_it_takes_it() {
    let asked = || json!({"expect":{"type":"control_request", "request":{"subtype":"get_context_usage"}},
        "capture":{"context":"/request_id"}, "defer":[poll()]});
    for (other_mode, status) in [(false, "closed"), (true, "failed")] {
        let fake = playing(|fake| {
            let id = json!({"$var":"context"});
            let mut first = context_reply(&id);
            if other_mode {
                first["send"]["response"]["response"]["permissionMode"] = json!("bypassPermissions");
            } else {
                // A replay must neither report nor take the open request.
                first["send"]["isReplay"] = json!(true);
                first["send"]["response"]["response"]["totalTokens"] = json!(99);
            }
            vec![prompt("first"), init(fake, &[]), session_result(), asked(), first, context_reply(&id)]
        });
        let mut steps = vec![("awaiting_attestation", send("first"))];
        if !other_mode {
            steps.push(("\"context\"", json!({"type":"close"})));
        }
        let (finished, events) = chat_with(&fake, json!({"context_events":true}), &steps).await;
        assert_eq!(finished["session"]["status"], status, "{finished} {events:?}");
        let read: Vec<&Value> = events.iter().filter(|event| event["kind"] == "context")
            .map(|event| &event["data"]["used_tokens"]).collect();
        let expected: &[u64] = if other_mode { &[] } else { &[41] };
        assert_eq!(json!(read), json!(expected), "{events:?}");
    }
}
