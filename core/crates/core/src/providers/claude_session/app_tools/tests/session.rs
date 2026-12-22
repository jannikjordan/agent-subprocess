//! App-only sessions through the session dispatcher and fake processes.

use super::*;

/// Run a session on `script`. Send each step's command once its event arrived.
async fn chat(fake: &Fake, steps: &[(&str, Value)]) -> (Value, Vec<Value>) {
    process::start_test_spawner();
    let mut request = fake.request.clone();
    for key in ["run_id", "prompt", "deadline_seconds", "tool_inventory", "run_usage"] {
        request.as_object_mut().unwrap().remove(key);
    }
    request["type"] = json!("open_session");
    request["session_ref"] = json!("chat");
    request["session"] = json!("ephemeral");
    let opened = crate::protocol::parse_frame(request.to_string().as_bytes(), true);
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
            let limit = Instant::now() + Duration::from_secs(8);
            while Instant::now() < limit {
                let Some(event) = writer.take_session_event() else {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    continue;
                };
                let found = event.to_string().contains(awaited);
                events.push(event);
                if found {
                    break;
                }
            }
            let id = format!("c{number}");
            if command["type"] == "close" {
                // The stdin reader passes a close on this way, ahead of the queue.
                close.send_replace(Some(id));
                break;
            }
            let command = command.as_object().unwrap().clone();
            let _ = sender.send(Inbound::Command(id, command)).await;
        }
        (events, sender, close)
    };
    let (code, (mut events, _sender, _close)) = tokio::join!(
        crate::evidence::APP_TOOLS_TEST_MINIMUM.scope(
            [2, 1, 353],
            process::CHILD_ENVIRONMENT.scope(
                fake.environment(),
                TEST_STARTUP_BUDGET.scope(Duration::from_secs(2), serve)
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

fn poll() -> Value {
    expect("mcp_status")["expect"].clone()
}

fn prompt(text: &str) -> Value {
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

fn send(text: &str) -> Value {
    json!({"type":"send", "text":text})
}

/// Attest a session, then play the turns.
fn playing(turns: impl FnOnce(&Fake) -> Vec<Value>) -> Fake {
    let mut script = starting();
    script.push(response(json!({"mcpServers":[server("connected")]})));
    let fake = Fake::new(script);
    let turns = turns(&fake);
    update(&fake, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.extend(turns);
        *script = with_notices(script);
    });
    fake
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
                result(),
            ]);
        }
        script.extend([
            prompt("third"),
            init(fake, &[]),
            // The first turn's record arrives again and must not announce its ID.
            used("toolu_1"),
            call("stale", "toolu_1", "ping"),
            answer("stale", json!({"error":{}})),
            result(),
        ]);
        script
    });
    rewrite(&fake, "server.json", |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        for _ in 0..2 {
            script.extend([
                json!({"expect":{"method":"tools/call"}, "capture":{"rpc":"/id"}}),
                json!({"send":{"jsonrpc":"2.0", "id":{"$var":"rpc"}, "result":{"content":[{"type":"text","text":"pong"}]}}}),
            ]);
        }
    });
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
    assert_eq!(finished["session"]["status"], "closed", "{finished} {events:?}");
    transcript(&fake);
    let completed = |event: &&Value| {
        event["kind"] == "turn_finished" && event["data"]["outcome"] == "completed"
    };
    assert_eq!(events.iter().filter(completed).count(), 3, "{events:?}");
    let calls = fake.app_methods();
    assert_eq!(calls.iter().filter(|method| *method == "tools/call").count(), 2);
}

#[tokio::test]
async fn app_tools_session_accepts_both_orders_of_result_and_interrupt_reply() {
    for result_first in [true, false] {
        let fake = playing(|fake| {
            let reply = response(json!({}));
            let mut aborted = result();
            aborted["send"]["subtype"] = json!("error_during_execution");
            aborted["send"]["terminal_reason"] = json!("aborted_streaming");
            aborted["send"]["is_error"] = json!(true);
            let end = if result_first { [aborted, reply] } else { [reply, aborted] };
            let mut script = vec![
                prompt("first"),
                init(fake, &[]),
                json!({"expect":{"type":"control_request", "request":{"subtype":"interrupt"}},
                    "capture":{"id":"/request_id"}, "defer":[poll()]}),
            ];
            script.extend(end);
            script.extend([prompt("second"), init(fake, &[]), result()]);
            script
        });
        let (finished, events) = chat(
            &fake,
            &[
                ("awaiting_attestation", send("first")),
                ("turn_started", json!({"type":"interrupt"})),
                ("turn_finished", send("second")),
                ("turn_finished", json!({"type":"close"})),
            ],
        )
        .await;
        assert_eq!(finished["session"]["status"], "closed", "{result_first} {finished} {events:?}");
        transcript(&fake);
        let ended = events.iter().filter(|event| event["kind"] == "turn_finished");
        let outcomes: Vec<_> = ended.map(|event| &event["data"]["outcome"]).collect();
        assert_eq!(outcomes, ["interrupted", "completed"], "{result_first}");
    }
}
