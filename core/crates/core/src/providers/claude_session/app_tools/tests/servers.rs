//! Several app servers: failures and withdrawn calls beside a running peer.

use super::session::{
    aborted, assert_named_calls, assert_named_servers_gone, chat, chat_with, interrupted,
    named_servers, outcomes, refused, send, waiting_for,
};
use super::*;

const FILES: [(&str, &str); 2] = [("server.json", "one"), ("other.json", "two")];
const NO_TOOL: &str = "The app MCP server does not offer every allowlisted tool.";
const NOT_STARTED: &str = "The app MCP server could not be started.";

fn hanging() -> Vec<Value> {
    vec![json!({"wait_for_file":"never", "timeout_ms":60_000})]
}

/// Fail with a message of its own, but only after the other server started.
fn without_tool(other: &str) -> Vec<Value> {
    let mut script = serving();
    script.insert(0, waiting_for(&format!("{other}.pid")));
    script.last_mut().unwrap()["send"]["result"]["tools"] = json!([]);
    script
}

fn starting_with(one: Vec<Value>, two: Vec<Value>, interactive: bool) -> Fake {
    let fake = named_servers(interactive, false);
    for ((file, code), script) in FILES.into_iter().zip([one, two]) {
        rewrite(&fake, file, |scenario| {
            let mut steps = vec![json!({"write_pid":format!("{code}.pid")})];
            steps.extend(script);
            scenario["session"]["script"] = steps.into();
        });
    }
    fake
}

/// Let both servers receive their call and then play `steps`, and let Claude
/// play `claude` once it has sent both calls.
fn in_flight(interactive: bool, steps: impl Fn(&str) -> Vec<Value>, claude: Vec<Value>) -> Fake {
    let fake = named_servers(interactive, true);
    update(&fake, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.pop();
        script.extend(claude);
    });
    for (file, code) in FILES {
        rewrite(&fake, file, |scenario| {
            let script = scenario["session"]["script"].as_array_mut().unwrap();
            let called = script
                .iter()
                .position(|step| step["expect"]["method"] == "tools/call")
                .unwrap();
            script.truncate(called + 1);
            script.push(json!({"touch":format!("{code}-received")}));
            script.extend(steps(code));
        });
    }
    fake
}

#[tokio::test]
async fn app_tools_delivers_a_buffered_reply_before_the_loss_of_its_server() {
    let (first, one) = mpsc::channel(1);
    let (second, two) = mpsc::channel(1);
    let mut replies = server::Replies(vec![one, two]);
    let reply = |id| server::Reply {
        id,
        outcome: server::Outcome::Result(json!({"content":[]})),
    };
    first.try_send(reply(3)).unwrap();
    second.try_send(reply(4)).unwrap();
    // The second server answers and exits. The first one keeps running.
    drop(second);
    assert!(replies.is_closed());
    let mut received = Vec::new();
    while let Some((server, reply)) = replies.recv().await {
        received.push((server, reply.id));
    }
    assert_eq!(received, [(0, 3), (1, 4)]);
}

#[tokio::test]
async fn app_tools_reports_the_server_that_failed_to_start_and_stops_its_peer() {
    for interactive in [false, true] {
        for (case, one, two) in [
            ("hanging first", hanging(), without_tool("one")),
            ("hanging second", without_tool("two"), hanging()),
            ("healthy first", serving(), without_tool("one")),
        ] {
            let fake = starting_with(one, two, interactive);
            let error = if interactive {
                chat(&fake, &[]).await.0["session"]["error"].clone()
            } else {
                fake.run().await.0["error"].clone()
            };
            assert_eq!(error["reason"], "app_server_startup", "{case}: {error}");
            assert_eq!(error["message"], NO_TOOL, "{case}");
            assert_eq!(transcript(&fake), Vec::<Value>::new(), "{case}");
            assert_named_servers_gone(&fake);
        }
    }
}

#[tokio::test]
async fn app_tools_stops_a_healthy_server_when_its_peer_never_starts() {
    let fake = starting_with(serving(), hanging(), false);
    let (result, _) = fake.run().await;
    assert_eq!(result["error"]["reason"], "app_server_startup", "{result}");
    assert_eq!(result["error"]["message"], NOT_STARTED);
    assert_named_servers_gone(&fake);

    let fake = starting_with(serving(), hanging(), true);
    let limit = json!({"startup_timeout_seconds":2.0});
    let (finished, _) = chat_with(&fake, limit, &[]).await;
    assert_eq!(finished["session"]["status"], "timed_out", "{finished}");
    assert_named_servers_gone(&fake);

    let mut fake = starting_with(serving(), hanging(), false);
    let missing = fake.directory.join("missing-server");
    fake.request["app_tools"]["servers"][1][1]["command"] = json!(missing);
    // The core never starts this one, so only the healthy server has a process.
    fs::write(fake.directory.join("two.pid"), i32::MAX.to_string()).unwrap();
    let (result, _) = fake.run().await;
    assert_eq!(result["error"]["reason"], "app_server_startup", "{result}");
    assert_eq!(result["error"]["message"], NOT_STARTED);
}

#[tokio::test]
async fn app_tools_reports_a_server_that_exits_after_its_startup_beside_a_starting_peer() {
    let mut leaving = serving();
    leaving.extend([waiting_for("two.pid"), json!({"exit":0})]);
    let fake = starting_with(leaving, hanging(), true);
    // Waiting for the peer would end as `timed_out` instead.
    let limit = json!({"startup_timeout_seconds":15.0});
    let (finished, _) = chat_with(&fake, limit, &[]).await;
    assert_eq!(finished["session"]["status"], "failed", "{finished}");
    let error = &finished["session"]["error"];
    assert_eq!(error["reason"], "app_server_startup", "{finished}");
    assert_eq!(transcript(&fake), Vec::<Value>::new());
    assert_named_servers_gone(&fake);
}

#[tokio::test]
async fn app_tools_ending_a_run_stops_both_servers_with_calls_in_flight() {
    let received = || vec![waiting_for("one-received"), waiting_for("two-received")];
    for (case, status, last) in [
        ("cancel", "cancelled", hanging()),
        ("timeout", "timed_out", hanging()),
        ("claude exits", "failed", vec![json!({"exit":1})]),
    ] {
        // Neither server notices the end of its stdin.
        let mut fake = in_flight(false, |_| hanging(), [received(), last].concat());
        if case == "timeout" {
            fake.request["deadline_seconds"] = json!(5.0);
        }
        let seen = ["one-received", "two-received"].map(|name| fake.directory.join(name));
        let (result, events) = fake
            .run_with(|stop| async move {
                if case != "cancel" {
                    return;
                }
                let by = Instant::now() + Duration::from_secs(20);
                while !seen.iter().all(|path| path.exists()) {
                    assert!(Instant::now() < by, "the calls did not arrive");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                stop.request(process::StopReason::Cancel);
            })
            .await;
        assert_eq!(result["status"], status, "{case}: {result}");
        let phases = |phase: &str| {
            let mut servers: Vec<String> = events
                .iter()
                .filter(|event| event["app_tool"]["phase"] == phase)
                .map(|event| event["app_tool"]["server"].as_str().unwrap().to_owned())
                .collect();
            servers.sort_unstable();
            servers
        };
        assert_eq!(phases("call"), ["app", "other-server"], "{case}");
        assert_named_calls(&fake);
    }
}

#[tokio::test]
async fn app_tools_session_interrupt_withdraws_the_open_calls_of_both_servers() {
    // The core settles both calls in any order.
    let mut either = refused("one");
    let other = refused("two");
    either["defer"]
        .as_array_mut()
        .unwrap()
        .push(other["expect"].clone());
    let claude = vec![
        interrupted(),
        either,
        other,
        waiting_for("one-cancelled"),
        waiting_for("two-cancelled"),
        aborted(),
        response(json!({})),
    ];
    let withdrawn = |code: &str| {
        let id = if code == "one" { 3 } else { 4 };
        vec![
            json!({"expect":{"method":"notifications/cancelled", "params":{"requestId":id}}}),
            json!({"touch":format!("{code}-cancelled")}),
        ]
    };
    let fake = in_flight(true, withdrawn, claude);
    let (finished, events) = chat(
        &fake,
        &[
            ("\"kind\":\"session\"", send(PROMPT)),
            ("file:one-received", json!({"touch":"one-seen"})),
            ("file:two-received", json!({"type":"interrupt"})),
            ("turn_finished", json!({"type":"close"})),
        ],
    )
    .await;
    assert_eq!(finished["session"]["status"], "closed", "{finished} {events:?}");
    assert_eq!(outcomes(&events), ["interrupted"]);
    let mut failed: Vec<&str> = events
        .iter()
        .filter(|event| event["kind"] == "tool_call" && event["data"]["status"] == "failed")
        .map(|event| event["data"]["server"].as_str().unwrap())
        .collect();
    failed.sort_unstable();
    assert_eq!(failed, ["app", "other-server"], "{events:?}");
    transcript(&fake);
    assert_named_calls(&fake);
}

#[tokio::test]
async fn app_tools_accepts_incomplete_metadata_of_a_pending_server() {
    let mut script = released();
    let first = script
        .iter()
        .position(|step| step["send"]["response"]["response"]["mcpServers"].is_array())
        .unwrap();
    let mut pending = server("pending");
    pending["scope"] = Value::Null;
    script[first] = response(json!({"mcpServers":[pending]}));
    let fake = Fake::new(script);
    update(&fake, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.extend([
            init(&fake, &[]),
            response(json!({"mcpServers":[server("connected")]})),
            result(),
        ]);
    });
    let (result, _) = fake.run().await;
    assert_eq!(result["status"], "succeeded", "{result}");
}
