//! Authorization and write ordering without processes.

use super::super::fence::Fence;
use super::super::relay::{self, Pending, Relay};
use super::super::server::{self, Catalog, Job, Outcome, Reply};
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

fn config() -> &'static Config {
    Box::leak(Box::new(Config {
        command: "/synthetic".into(),
        args: Vec::new(),
        allowed_tools: vec!["ping".into(), "lookup".into()],
        native_tools: Vec::new(),
    }))
}

fn fence() -> (process::StopHandle, &'static Fence) {
    let (handle, stop) = process::stop_channel();
    let fence = Fence::new(stop, Instant::now() + Duration::from_secs(20));
    (handle, Box::leak(Box::new(fence)))
}

struct Rig {
    relay: Relay<'static>,
    calls: Calls,
    jobs: mpsc::Receiver<Job>,
    events: Writer,
    _stop: process::StopHandle,
}

impl Rig {
    fn new() -> Self {
        let (_stop, fence) = fence();
        let (sender, jobs) = mpsc::channel(3 * server::MAX_PENDING);
        let catalog = Catalog {
            greeting: json!({}),
            tools: Vec::new(),
            next_id: 3,
        };
        let mut rig = Self {
            relay: Relay::new(config(), fence, catalog, sender),
            calls: Calls::default(),
            jobs,
            events: Writer::new(),
            _stop,
        };
        for (id, rpc) in [
            (
                "h1",
                json!({"jsonrpc":"2.0", "id":0, "method":"initialize"}),
            ),
            (
                "h2",
                json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
            ),
            (
                "h3",
                json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"}),
            ),
        ] {
            rig.send(&message(id, rpc)).unwrap();
        }
        assert!(rig.relay.ready());
        rig
    }

    fn send(&mut self, step: &Value) -> Result<Vec<Value>> {
        self.relay
            .request(&step["send"], &mut self.calls, &self.events)
    }

    fn announce(&mut self, id: &str, name: &str) {
        let frame = json!({"type":"assistant", "message":{"content":[
            {"type":"tool_use", "id":id, "name":format!("mcp__app__{name}"), "input":{}}]}});
        self.calls.observe(&frame, config(), &self.events).unwrap();
    }

    fn refuses(&mut self, case: &str, step: &Value) {
        let replies = self.send(step).unwrap();
        assert_eq!(replies.len(), 1, "{case}");
        let error = &replies[0]["response"]["response"]["mcp_response"]["error"];
        assert!(error["code"].is_i64(), "{case}: {replies:?}");
        assert!(self.jobs.try_recv().is_err(), "{case} reached the app");
    }
}

#[test]
fn app_tools_relay_binds_each_call_to_its_tool_turn_and_first_use() {
    let mut rig = Rig::new();
    rig.announce("early", "ping");
    rig.refuses("before init", &call("a1", "early", "ping"));
    rig.relay.open_turn(&mut rig.calls);
    rig.refuses("announced before init", &call("a2", "early", "ping"));
    rig.refuses("unknown ID", &call("a3", "unknown", "ping"));
    rig.announce("one", "ping");
    rig.refuses("other tool", &call("a4", "one", "lookup"));
    rig.announce("hidden", "secret");
    rig.refuses("refused tool", &call("a5", "hidden", "secret"));
    let mut foreign = call("a6", "one", "ping");
    foreign["send"]["request"]["server_name"] = json!("other");
    rig.refuses("other server", &foreign);

    rig.announce("two", "ping");
    assert!(rig.send(&call("b1", "two", "ping")).unwrap().is_empty());
    let Ok(Job::Call { id, .. }) = rig.jobs.try_recv() else {
        panic!("forwarded call")
    };
    rig.refuses("reused ID", &call("b2", "two", "ping"));
    rig.announce("three", "ping");
    assert!(
        rig.send(&call("b1", "three", "ping")).is_err(),
        "pending RPC ID"
    );
    let reply = || Reply {
        id,
        outcome: Outcome::Result(json!({"content":[]})),
    };
    assert!(rig.relay.reply(reply(), &rig.calls, &rig.events).is_some());
    assert!(
        rig.relay.reply(reply(), &rig.calls, &rig.events).is_none(),
        "stale reply"
    );

    // The turn ends between Claude's record and its request.
    rig.announce("late", "ping");
    assert!(rig.relay.end_turn(&rig.calls, &rig.events).is_empty());
    rig.refuses("late call", &call("c1", "late", "ping"));
    rig.announce("delayed", "ping");
    rig.relay.open_turn(&mut rig.calls);
    rig.refuses("previous turn", &call("c2", "late", "ping"));
    rig.refuses("delayed pair", &call("c3", "delayed", "ping"));

    rig.announce("open", "ping");
    rig.send(&call("d1", "open", "ping")).unwrap();
    let withdrawn = json!({"type":"control_cancel_request", "request_id":"d1"});
    rig.relay
        .withdraw(&withdrawn, &rig.calls, &rig.events)
        .unwrap();
    assert!(matches!(rig.jobs.try_recv(), Ok(Job::Call { .. })));
    assert!(matches!(rig.jobs.try_recv(), Ok(Job::Cancel(_))));
    assert!(
        rig.relay.end_turn(&rig.calls, &rig.events).is_empty(),
        "answered a withdrawn request"
    );
}

fn pending_call(control: &str, rpc: Value) -> relay::Call {
    relay::Call {
        control: control.into(),
        rpc,
        upstream: 3,
        tool_use: "toolu_1".into(),
    }
}

#[test]
fn app_tools_pending_calls_of_two_servers_may_share_an_rpc_id() {
    let mut pending = Pending::default();
    for (server, control) in [("app", "x1"), ("other", "x2")] {
        assert!(pending.insert(server, pending_call(control, json!(7))));
    }
    assert!(!pending.insert("app", pending_call("x3", json!(7))));
    assert_eq!(pending.cancelled("other", &json!(7)).unwrap().control, "x2");
    assert_eq!(pending.cancelled("app", &json!(7)).unwrap().control, "x1");
}

/// Start the server actor on pipes that hold only a few bytes.
async fn actor(
    fence: &'static Fence,
) -> (
    server::Link,
    tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    tokio::io::DuplexStream,
) {
    let (stdin, app_in) = tokio::io::duplex(16);
    let (mut app_out, stdout) = tokio::io::duplex(4096);
    let (mut link, port) = server::channel();
    tokio::spawn(async move { drop(port.serve(stdin, stdout, fence, config()).await) });
    let mut lines = BufReader::with_capacity(1, app_in).lines();
    let mut next = async |method: &str| {
        let line = lines.next_line().await.unwrap().unwrap();
        assert!(line.contains(method), "{line}");
    };
    next("initialize").await;
    let hello = json!({"jsonrpc":"2.0", "id":1, "result":{"protocolVersion":"1", "capabilities":{"tools":{}}, "serverInfo":{"name":"a","version":"1"}}});
    app_out
        .write_all(format!("{hello}\n").as_bytes())
        .await
        .unwrap();
    next("notifications/initialized").await;
    next("tools/list").await;
    // Neither a request for Claude nor a changed list gets through.
    let noise = [
        json!({"jsonrpc":"2.0", "id":"s", "method":"sampling/createMessage", "params":{}}),
        json!({"jsonrpc":"2.0", "method":"notifications/tools/list_changed"}),
        json!({"jsonrpc":"2.0", "id":99, "result":{}}),
        json!({"jsonrpc":"2.0", "id":2, "result":{"tools":[{"name":"ping"}, {"name":"lookup"}, {"name":"secret"}]}}),
    ];
    for frame in noise {
        app_out
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }
    let catalog = (&mut link.catalog).await.unwrap().unwrap();
    assert_eq!(catalog.tools.len(), 2);
    next("-32601").await;
    (link, lines, app_out)
}

fn job(id: u64) -> Job {
    let line = server::encode(
        &json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "padding":"x".repeat(200)}),
    );
    Job::Call { id, turn: 1, line }
}

#[tokio::test]
async fn app_tools_revocation_beats_blocked_writes_in_both_orders() {
    for acknowledged_first in [true, false] {
        let (_stop, fence) = fence();
        let (link, mut lines, _out) = actor(fence).await;
        fence.open(1);
        link.jobs.try_send(job(10)).ok().unwrap();
        link.jobs.try_send(job(11)).ok().unwrap();
        // The first call fills the pipe. The second waits behind it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        fence.close();
        let cancel = || [10, 11].map(|id| link.jobs.try_send(Job::Cancel(id)).ok().unwrap());
        if acknowledged_first {
            cancel();
        }
        let started: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(started["id"], 10);
        if !acknowledged_first {
            cancel();
        }
        let next: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(next["method"], "notifications/cancelled");
        assert_eq!(next["params"]["requestId"], 10);
        fence.open(2);
        link.jobs.try_send(job(12)).ok().unwrap();
        link.jobs.try_send(Job::Cancel(11)).ok().unwrap();
        let quiet = tokio::time::timeout(Duration::from_millis(100), lines.next_line()).await;
        assert!(quiet.is_err(), "a revoked call reached the app: {quiet:?}");
    }
}

#[tokio::test]
async fn app_tools_session_end_never_completes_a_started_frame() {
    let (stop, fence) = fence();
    let (mut link, lines, _out) = actor(fence).await;
    fence.open(1);
    link.jobs.try_send(job(10)).ok().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    stop.request(process::StopReason::Cancel);
    let mut rest = Vec::new();
    lines.into_inner().read_to_end(&mut rest).await.unwrap();
    assert!(!rest.is_empty() && !rest.contains(&b'\n'));
    assert!(link.replies.recv().await.is_none());
}
