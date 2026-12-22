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
    fence: &'static Fence,
    _stop: process::StopHandle,
}

impl Rig {
    /// A relay whose client has not sent `initialize`.
    fn waiting() -> Self {
        let (_stop, fence) = fence();
        let (sender, jobs) = mpsc::channel(3 * server::MAX_PENDING);
        let catalog = Catalog {
            greeting: json!({}),
            tools: Vec::new(),
            next_id: 3,
        };
        Self {
            relay: Relay::new(config(), fence, catalog, sender),
            calls: Calls::default(),
            jobs,
            events: Writer::new(),
            fence,
            _stop,
        }
    }

    fn new() -> Self {
        let mut rig = Self::waiting();
        for (id, rpc) in [
            ("h1", greeting()),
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
    // None of these refusals spent the ID of the tool that owns it.
    assert!(rig.send(&call("a7", "one", "ping")).unwrap().is_empty());
    assert!(rig.jobs.try_recv().is_ok());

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
    assert!(
        rig.relay
            .reply(reply(), &mut rig.calls, &rig.events)
            .is_some()
    );
    assert!(
        rig.relay
            .reply(reply(), &mut rig.calls, &rig.events)
            .is_none(),
        "stale reply"
    );

    // The app got the first call, so the turn end withdraws it from Claude too.
    assert_eq!(rig.relay.end_turn(&mut rig.calls, &rig.events).len(), 1);
    rig.relay.open_turn(&mut rig.calls);

    // The turn ends between Claude's record and its request.
    rig.announce("late", "ping");
    assert!(rig.relay.end_turn(&mut rig.calls, &rig.events).is_empty());
    rig.refuses("late call", &call("c1", "late", "ping"));
    rig.announce("delayed", "ping");
    rig.relay.open_turn(&mut rig.calls);
    rig.refuses("previous turn", &call("c2", "late", "ping"));
    rig.refuses("delayed pair", &call("c3", "delayed", "ping"));

    rig.announce("open", "ping");
    rig.send(&call("d1", "open", "ping")).unwrap();
    let withdrawn = json!({"type":"control_cancel_request", "request_id":"d1"});
    rig.relay
        .withdraw(&withdrawn, &mut rig.calls, &rig.events)
        .unwrap();
    // Nothing was written, so the app hears of neither the call nor its end.
    assert!(matches!(rig.jobs.try_recv(), Ok(Job::Call { .. })));
    assert!(rig.jobs.try_recv().is_err());
    let last = phases(&rig.events).pop().unwrap();
    assert_eq!(last, ("open".to_owned(), "denied".to_owned()));
    assert!(
        rig.relay.end_turn(&mut rig.calls, &rig.events).is_empty(),
        "answered a withdrawn request"
    );
}

#[test]
fn app_tools_final_answer_withdraws_calls_and_ends_every_write() {
    let mut rig = Rig::new();
    rig.relay.open_turn(&mut rig.calls);
    rig.announce("one", "ping");
    rig.send(&call("c1", "one", "ping")).unwrap();
    assert_eq!(rig.relay.finish(&mut rig.calls, &rig.events).len(), 1);
    assert!(rig.fence.is_over());
}

#[test]
fn app_tools_result_from_claude_withdraws_its_call() {
    let mut rig = Rig::new();
    rig.relay.open_turn(&mut rig.calls);
    for id in ["one", "two"] {
        rig.announce(id, "ping");
        rig.send(&call(id, id, "ping")).unwrap();
    }
    // Claude can settle a call by itself, for example after its own timeout.
    let settled = json!({"type":"user", "message":{"content":[
        {"type":"tool_result", "tool_use_id":"one", "is_error":true, "content":"Synthetic"}]}});
    rig.calls.observe(&settled, config(), &rig.events).unwrap();
    let answers = rig.relay.reconcile(&mut rig.calls, &rig.events);
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["response"]["request_id"], "one");
}

fn pending_call(control: &str, rpc: Value) -> relay::Call {
    relay::Call {
        control: control.into(),
        rpc,
        upstream: 3,
        tool_use: "toolu_1".into(),
        tool: "ping".into(),
    }
}

#[test]
fn app_tools_pending_calls_of_two_servers_may_share_an_rpc_id() {
    let mut pending = Pending::default();
    for (server, control) in [("app", "x1"), ("other", "x2")] {
        assert!(!pending.collides(control, server, Some(&json!(7))));
        pending.insert(server, pending_call(control, json!(7)));
    }
    assert!(pending.collides("x3", "app", Some(&json!(7))));
    assert!(pending.collides("x1", "app", None), "outer ID");
    assert_eq!(pending.cancelled("other", &json!(7)).unwrap().control, "x2");
    assert_eq!(pending.cancelled("app", &json!(7)).unwrap().control, "x1");
}

#[test]
fn app_tools_relay_rejects_active_ids_and_malformed_envelopes() {
    let ping = || json!({"jsonrpc":"2.0", "id":50, "method":"ping"});
    for (case, control, rpc) in [
        ("outer ID", "c1", ping()),
        (
            "outer ID of a notification",
            "c1",
            json!({"jsonrpc":"2.0", "method":"notifications/progress"}),
        ),
        (
            "RPC ID",
            "c2",
            json!({"jsonrpc":"2.0", "id":"c1", "method":"ping"}),
        ),
        ("version", "c2", json!({"id":50, "method":"ping"})),
        (
            "method type",
            "c2",
            json!({"jsonrpc":"2.0", "id":50, "method":1}),
        ),
        (
            "request and reply",
            "c2",
            json!({"jsonrpc":"2.0", "id":50, "method":"ping", "result":{}}),
        ),
        ("neither", "c2", json!({"jsonrpc":"2.0", "id":50})),
        (
            "params type",
            "c2",
            json!({"jsonrpc":"2.0", "id":50, "method":"ping", "params":[]}),
        ),
    ] {
        let mut rig = Rig::new();
        rig.relay.open_turn(&mut rig.calls);
        rig.announce("one", "ping");
        assert!(rig.send(&call("c1", "one", "ping")).unwrap().is_empty());
        assert!(rig.send(&message(control, rpc)).is_err(), "{case}");
        assert_eq!(rig.send(&message("c3", ping())).unwrap().len(), 1, "{case}");
    }
}

#[test]
fn app_tools_relay_negotiates_one_handshake() {
    let hello = |version: &str| {
        json!({"jsonrpc":"2.0", "id":0, "method":"initialize", "params":{
            "protocolVersion":version, "capabilities":{}, "clientInfo":{"name":"claude", "version":"1"}}})
    };
    let latest = server::PROTOCOL_VERSIONS[0];
    for (asked, answered) in [("2024-11-05", "2024-11-05"), ("2999-01-01", latest)] {
        let mut rig = Rig::waiting();
        for missing in ["protocolVersion", "capabilities", "clientInfo"] {
            let mut incomplete = hello(asked);
            incomplete["params"]
                .as_object_mut()
                .unwrap()
                .remove(missing);
            rig.refuses(missing, &message("h0", incomplete));
        }
        let reply = rig.send(&message("h1", hello(asked))).unwrap();
        let greeting = &reply[0]["response"]["response"]["mcp_response"]["result"];
        assert_eq!(greeting["protocolVersion"], answered);
        rig.refuses("repeated initialize", &message("h2", hello(asked)));
        assert!(!rig.relay.ready());
    }
}

/// The pipes of a server actor. Its stdin holds only a few bytes.
struct App {
    link: server::Link,
    lines: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    out: tokio::io::DuplexStream,
    events: Writer,
    task: tokio::task::JoinHandle<Failure>,
}

impl App {
    fn start(fence: &'static Fence) -> Self {
        let (stdin, app_in) = tokio::io::duplex(16);
        let (out, stdout) = tokio::io::duplex(4096);
        let (link, port) = server::channel();
        let events = Writer::new();
        let writer = events.clone();
        let task = tokio::spawn(async move {
            let Err(error) = port.serve(stdin, stdout, fence, config(), &writer).await;
            error.into_failure()
        });
        Self {
            link,
            lines: BufReader::with_capacity(1, app_in).lines(),
            out,
            events,
            task,
        }
    }

    /// Start an actor and finish its handshake.
    async fn ready(fence: &'static Fence) -> Self {
        let mut app = Self::start(fence);
        assert_eq!(app.receive().await["method"], "initialize");
        app.greet().await;
        assert_eq!(app.receive().await["method"], "notifications/initialized");
        assert_eq!(app.receive().await["method"], "tools/list");
        // Neither a request for Claude nor a changed list gets through.
        for frame in [
            json!({"jsonrpc":"2.0", "id":"s", "method":"sampling/createMessage", "params":{}}),
            json!({"jsonrpc":"2.0", "method":"notifications/tools/list_changed"}),
            json!({"jsonrpc":"2.0", "id":99, "result":{}}),
            json!({"jsonrpc":"2.0", "id":2, "result":{"tools":[{"name":"ping"}, {"name":"lookup"}, {"name":"secret"}]}}),
        ] {
            app.send(&frame).await;
        }
        let catalog = (&mut app.link.catalog).await.unwrap().unwrap();
        assert_eq!(catalog.tools.len(), 2);
        assert_eq!(app.receive().await["error"]["code"], -32601);
        app
    }

    async fn greet(&mut self) {
        self.send(&json!({"jsonrpc":"2.0", "id":1, "result":{
            "protocolVersion":"2025-06-18", "capabilities":{"tools":{}},
            "serverInfo":{"name":"a", "version":"1"}}}))
            .await;
    }

    async fn send(&mut self, frame: &Value) {
        self.out
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn receive(&mut self) -> Value {
        serde_json::from_str(&self.lines.next_line().await.unwrap().unwrap()).unwrap()
    }

    /// Let the actor write until its pipe is full.
    async fn blocked(&self) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    async fn quiet(&mut self) {
        let read = self.lines.next_line();
        let quiet = tokio::time::timeout(Duration::from_millis(100), read).await;
        assert!(quiet.is_err(), "the app received {quiet:?}");
    }

    fn phases(&self) -> Vec<(String, String)> {
        phases(&self.events)
    }
}

fn phases(events: &Writer) -> Vec<(String, String)> {
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    std::iter::from_fn(|| events.take_event_for_one_turn_test())
        .map(|event| {
            let tool = &event["app_tool"];
            (text(&tool["call_id"]), text(&tool["phase"]))
        })
        .collect()
}

fn job(fence: &Fence, id: u64) -> Job {
    fence.permit(id);
    let line = server::encode(
        &json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "padding":"x".repeat(200)}),
    );
    let event = ToolEvent::handed_over("ping", &format!("toolu_{id}"));
    Job::Call { id, line, event }
}

#[tokio::test]
async fn app_tools_withdrawing_a_blocked_call_keeps_it_from_the_app() {
    let (_stop, fence) = fence();
    let mut app = App::ready(fence).await;
    for id in [10, 11, 12] {
        app.link.jobs.try_send(job(fence, id)).ok().unwrap();
    }
    // The first call fills the pipe. The others wait behind it.
    app.blocked().await;
    assert!(!fence.revoke(10), "already handed over");
    assert!(fence.revoke(11), "still unwritten");
    app.link.jobs.try_send(Job::Cancel(10)).ok().unwrap();
    assert_eq!(app.receive().await["id"], 10);
    // The withdrawn call disappears. Its neighbor is unaffected.
    assert_eq!(app.receive().await["id"], 12);
    let cancelled = app.receive().await;
    assert_eq!(cancelled["method"], "notifications/cancelled");
    assert_eq!(cancelled["params"]["requestId"], 10);
    app.quiet().await;
    let call = |id: &str| (id.to_owned(), "call".to_owned());
    assert_eq!(app.phases(), [call("toolu_10"), call("toolu_12")]);
}

#[tokio::test]
async fn app_tools_session_end_never_completes_a_started_frame() {
    for settled in [true, false] {
        let (stop, fence) = fence();
        let mut app = App::ready(fence).await;
        app.link.jobs.try_send(job(fence, 10)).ok().unwrap();
        app.link.jobs.try_send(job(fence, 11)).ok().unwrap();
        app.blocked().await;
        if settled {
            fence.end();
        } else {
            stop.request(process::StopReason::Cancel);
        }
        app.quiet().await;
        // The server keeps its stdin until the core ends it.
        assert!(!app.task.is_finished());
        app.task.abort();
        let mut rest = Vec::new();
        app.lines.into_inner().read_to_end(&mut rest).await.unwrap();
        assert!(!rest.contains(&b'\n'));
        assert!(app.link.replies.recv().await.is_none());
    }
}

#[tokio::test]
async fn app_tools_refuses_a_reply_to_an_unwritten_request() {
    let (_stop, fence) = fence();
    let mut app = App::start(fence);
    app.blocked().await;
    app.greet().await;
    let ended = tokio::time::timeout(Duration::from_secs(2), app.task).await;
    assert_eq!(ended.unwrap().unwrap().code, "provider_error");
    assert!(app.link.catalog.await.unwrap().is_err());
}

#[tokio::test]
async fn app_tools_bounds_the_allowlisted_definitions_of_all_pages() {
    for (name, accepted) in [("lookup", false), ("secret", true)] {
        let (_stop, fence) = fence();
        let mut app = App::start(fence);
        app.receive().await;
        app.greet().await;
        app.receive().await;
        // Each page fits into a frame. Unlisted tools do not count.
        let padding = "x".repeat(server::MAX_FRAME / 2 + 1);
        for (id, tool) in [(2, "ping"), (3, name)] {
            assert_eq!(app.receive().await["id"], id);
            app.send(
                &json!({"jsonrpc":"2.0", "id":id, "result":{"nextCursor":"more",
                "tools":[{"name":tool, "description":padding}]}}),
            )
            .await;
        }
        if accepted {
            assert_eq!(app.receive().await["id"], 4);
            continue;
        }
        let refused = tokio::time::timeout(Duration::from_secs(2), app.link.catalog).await;
        let refused = refused.expect("the size limit").unwrap().err().unwrap();
        assert!(refused.message.contains("too large"));
    }
}

#[tokio::test]
async fn app_tools_holds_a_server_back_while_its_replies_wait() {
    let (_stop, fence) = fence();
    let mut app = App::ready(fence).await;
    for id in 10..20 {
        app.link.jobs.try_send(job(fence, id)).ok().unwrap();
        assert_eq!(app.receive().await["id"], id);
    }
    let padding = "x".repeat(4000);
    let flood = async {
        for id in 10..20 {
            app.send(&json!({"jsonrpc":"2.0", "id":id, "result":{"text":padding}}))
                .await;
        }
    };
    // Nobody reads the replies, so the server's own writes must block.
    let waited = tokio::time::timeout(Duration::from_millis(200), flood).await;
    assert!(waited.is_err(), "the core collected every reply");
}
