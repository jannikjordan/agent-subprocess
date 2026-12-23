//! Authorization and write ordering without processes.

use super::super::calls::Calls;
use super::super::fence::Fence;
use super::super::relay::{self, Pending, Relay};
use super::super::server::{self, Catalog, Job, Outcome, Reply};
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

fn server_config() -> ServerConfig {
    ServerConfig {
        command: "/synthetic".into(),
        args: Vec::new(),
        allowed_tools: vec!["ping".into(), "lookup".into()],
        native_tools: Vec::new(),
    }
}

fn config() -> &'static Config {
    Box::leak(Box::new(Config::single(server_config())))
}

fn fence() -> (process::StopHandle, &'static Fence) {
    fence_for(Duration::from_millis(PATIENCE_MS))
}

fn fence_for(limit: Duration) -> (process::StopHandle, &'static Fence) {
    let (handle, stop) = process::stop_channel();
    let fence = Fence::new(stop, Instant::now() + limit);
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
            relay: Relay::new(config(), fence, vec![(catalog, sender)]),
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
            .reply((0, reply()), &mut rig.calls, &rig.events)
            .is_some()
    );
    assert!(
        rig.relay
            .reply((0, reply()), &mut rig.calls, &rig.events)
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

/// Synthetic values in the shape that Claude Code sends.
pub(super) fn heartbeat(call: &str, tool: &str, number: usize) -> Value {
    json!({"type":"tool_progress", "tool_use_id":format!("{call}-heartbeat-{number}"),
        "tool_name":format!("mcp__app__{tool}"), "parent_tool_use_id":call,
        "elapsed_time_seconds":30 * (number + 1), "heartbeat":true})
}

#[test]
fn app_tools_heartbeats_neither_open_nor_end_anything() {
    let mut rig = Rig::new();
    rig.relay.open_turn(&mut rig.calls);
    for (id, tool) in [("one", "ping"), ("two", "lookup")] {
        rig.announce(id, tool);
        rig.send(&call(id, id, tool)).unwrap();
        assert!(rig.jobs.try_recv().is_ok());
    }
    rig.announce("denied", "ping");
    rig.calls.refused("denied", "mcp__app__ping", config(), &rig.events);
    // Several per call, for parallel calls in any order and after a refusal.
    for (id, tool, number) in [
        ("one", "ping", 0),
        ("two", "lookup", 0),
        ("two", "lookup", 1),
        ("one", "ping", 1),
        ("denied", "ping", 0),
    ] {
        let beat = heartbeat(id, tool, number);
        rig.calls.observe(&beat, config(), &rig.events).unwrap();
    }
    assert_eq!(phases(&rig.events), [("denied".to_owned(), "denied".to_owned())]);
    // Its own ID was never announced.
    rig.refuses("heartbeat ID", &call("c2", "one-heartbeat-0", "ping"));

    // One that crosses the call's result does not end the turn.
    let settled = json!({"type":"user", "message":{"content":[
        {"type":"tool_result", "tool_use_id":"one", "is_error":true, "content":"Synthetic"}]}});
    rig.calls.observe(&settled, config(), &rig.events).unwrap();
    let beat = heartbeat("one", "ping", 2);
    rig.calls.observe(&beat, config(), &rig.events).unwrap();

    let nested = "Claude reported an unexpected nested app_tools record.";
    for (key, value, message) in [
        ("heartbeat", json!(false), nested),
        ("parent_tool_use_id", json!("other"), nested),
        ("parent_tool_use_id", json!(1), nested),
        ("tool_use_id", json!("one"), nested),
        ("tool_use_id", json!("one-heartbeat-"), nested),
        ("tool_use_id", json!("one-heartbeat-0x"), nested),
        ("tool_use_id", json!("two-heartbeat-0"), nested),
        ("type", json!("assistant"), nested),
        (
            "tool_name",
            json!("mcp__app__lookup"),
            "Claude sent malformed app_tools call metadata.",
        ),
        (
            "tool_name",
            json!("Bash"),
            "Claude attempted a tool outside the app_tools allowlists.",
        ),
    ] {
        let mut changed = beat.clone();
        changed[key] = value;
        let refused = rig.calls.observe(&changed, config(), &rig.events);
        let refused = refused.expect_err(&changed.to_string()).into_failure();
        assert_eq!(refused.message, message, "{changed}");
    }

    // One of an earlier turn is late and does not concern the open turn.
    assert!(!rig.calls.is_late(&beat, true));
    rig.relay.end_turn(&mut rig.calls, &rig.events);
    rig.relay.open_turn(&mut rig.calls);
    assert!(rig.calls.is_late(&beat, true));
}

#[test]
fn app_tools_bounds_waiting_calls_per_server_and_in_total() {
    let (_stop, fence) = fence();
    let servers = 1 + server::MAX_PENDING_TOTAL / server::MAX_PENDING;
    let names: Vec<String> = (0..servers).map(|number| format!("s{number}")).collect();
    let mut config = Config::single(server_config());
    config.named = true;
    config.servers = names
        .iter()
        .map(|name| (name.clone(), server_config()))
        .collect();
    // Keep the queues open. Nobody takes a job, as with servers that hang.
    let (links, _jobs): (Vec<_>, Vec<_>) = names
        .iter()
        .map(|_| {
            let (sender, jobs) = mpsc::channel(3 * server::MAX_PENDING);
            let catalog = Catalog {
                greeting: json!({}),
                tools: Vec::new(),
                next_id: 3,
            };
            ((catalog, sender), jobs)
        })
        .unzip();
    let (mut relay, mut calls, events) =
        (Relay::new(&config, fence, links), Calls::default(), Writer::new());
    let to = |name: &str, mut step: Value| {
        step["send"]["request"]["server_name"] = json!(name);
        step["send"].clone()
    };
    for name in &names {
        for (id, rpc) in [
            ("h1", greeting()),
            ("h2", json!({"jsonrpc":"2.0", "method":"notifications/initialized"})),
            ("h3", json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"})),
        ] {
            relay
                .request(&to(name, message(id, rpc)), &mut calls, &events)
                .unwrap();
        }
    }
    relay.open_turn(&mut calls);
    let mut accepts = |name: &str, number: usize| {
        let id = format!("{name}-{number}");
        let frame = json!({"type":"assistant", "message":{"content":[
            {"type":"tool_use", "id":id, "name":format!("mcp__{name}__ping"), "input":{}}]}});
        calls.observe(&frame, &config, &events).unwrap();
        let replies = relay
            .request(&to(name, call(&id, &id, "ping")), &mut calls, &events)
            .unwrap();
        if let [refusal] = &replies[..] {
            assert_eq!(
                refusal["response"]["response"]["mcp_response"]["error"]["message"],
                "Too many tool calls are waiting for the app."
            );
        }
        replies.is_empty()
    };
    let (last, full) = names.split_last().unwrap();
    for name in full {
        for number in 0..server::MAX_PENDING {
            assert!(accepts(name, number), "{name} call {number}");
        }
        assert!(!accepts(name, server::MAX_PENDING), "{name} over its limit");
    }
    assert!(!accepts(last, 0), "over the total limit");
    drop(accepts);
    // Every accepted call can still be withdrawn.
    assert_eq!(
        relay.end_turn(&mut calls, &events).len(),
        server::MAX_PENDING_TOTAL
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
        server: 0,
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

type Output = Box<dyn AsyncRead + Send + Unpin>;

/// The pipes of a server actor.
struct App {
    fence: &'static Fence,
    link: server::Link,
    lines: tokio::io::Lines<BufReader<Output>>,
    out: tokio::io::DuplexStream,
    events: Writer,
    task: tokio::task::JoinHandle<Failure>,
    /// More than its stdin holds before somebody reads.
    overflow: usize,
}

#[derive(Clone, Copy)]
enum Pipe {
    /// Holds only a few bytes and reports exactly what was read.
    Memory,
    /// The overlapped named pipe of a real child process.
    #[cfg(windows)]
    Named,
}

const PIPES: &[Pipe] = &[
    Pipe::Memory,
    #[cfg(windows)]
    Pipe::Named,
];

impl App {
    fn start(fence: &'static Fence, pipe: Pipe) -> Self {
        match pipe {
            Pipe::Memory => {
                let (stdin, app_in) = tokio::io::duplex(16);
                Self::on(
                    fence,
                    stdin,
                    BufReader::with_capacity(1, Box::new(app_in)),
                    200,
                )
            }
            #[cfg(windows)]
            Pipe::Named => {
                use std::io::Read;
                let (stdin, mut app_in, size) = process::stdin_pipe_for_test().unwrap();
                // The child's end blocks. This copy reads on only when the test does.
                let (mut copy, lines) = tokio::io::duplex(16);
                let runtime = tokio::runtime::Handle::current();
                std::thread::spawn(move || {
                    let mut chunk = [0; 4096];
                    while let Ok(read @ 1..) = app_in.read(&mut chunk) {
                        if runtime.block_on(copy.write_all(&chunk[..read])).is_err() {
                            break;
                        }
                    }
                });
                Self::on(fence, stdin, BufReader::new(Box::new(lines)), 4 * size)
            }
        }
    }

    fn on(
        fence: &'static Fence,
        stdin: impl transport::Input,
        app_in: BufReader<Output>,
        overflow: usize,
    ) -> Self {
        let (out, stdout) = tokio::io::duplex(4096);
        let (link, port) = server::channel();
        let events = Writer::new();
        let writer = events.clone();
        let task = tokio::spawn(async move {
            let Err(error) = port
                .serve(stdin, stdout, fence, &config().servers[0].1, &writer)
                .await;
            error.into_failure()
        });
        Self {
            fence,
            link,
            lines: app_in.lines(),
            out,
            events,
            task,
            overflow,
        }
    }

    fn job(&self, fence: &Fence, id: u64) -> Job {
        fence.permit(id);
        let line = server::encode(&json!({
            "jsonrpc":"2.0", "id":id, "method":"tools/call", "padding":"x".repeat(self.overflow),
        }));
        let event = ToolEvent::handed_over(None, "ping", &format!("toolu_{id}"));
        Job::Call { id, line, event }
    }

    fn call(&self, fence: &Fence, id: u64) {
        self.link.jobs.try_send(self.job(fence, id)).ok().unwrap();
    }

    /// The failure that ended the actor.
    async fn failure(&mut self) -> Failure {
        let ended = tokio::time::timeout(Duration::from_secs(2), &mut self.task).await;
        ended.expect("the actor ends").unwrap()
    }

    /// Start an actor and finish its handshake.
    async fn ready(fence: &'static Fence, pipe: Pipe) -> Self {
        let mut app = Self::start(fence, pipe);
        assert_eq!(app.receive().await["method"], "initialize");
        app.greet().await;
        assert_eq!(app.receive().await["method"], "notifications/initialized");
        assert_eq!(app.receive().await["method"], "tools/list");
        // Neither a request for Claude nor a changed list gets through.
        for frame in [
            json!({"jsonrpc":"2.0", "id":"s", "method":"sampling/createMessage", "params":{}}),
            json!({"jsonrpc":"2.0", "method":"notifications/tools/list_changed"}),
            json!({"jsonrpc":"2.0", "id":99, "result":{}}),
            json!({"jsonrpc":"2.0", "id":2, "result":{"tools":[tool("ping"), tool("lookup"), {"name":"secret"}]}}),
        ] {
            app.send(&frame).await;
        }
        let catalog = before_end(fence, &mut app.link.catalog).await;
        let catalog = catalog.unwrap().unwrap();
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
        let line = before_end(self.fence, self.lines.next_line()).await;
        serde_json::from_str(&line.unwrap().unwrap()).unwrap()
    }

    /// See the start of a frame, then let the actor write until its pipe is full.
    async fn blocked(&mut self) {
        let prefix = self.lines.get_mut().fill_buf();
        let prefix = tokio::time::timeout(Duration::from_secs(2), prefix).await;
        assert!(!prefix.expect("a started frame").unwrap().is_empty());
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

/// An ended fence stops every write but keeps the app's stdin open until the
/// core drops the actor. Nobody does that here, so a test would wait forever.
async fn before_end<T>(fence: &Fence, wait: impl Future<Output = T>) -> T {
    tokio::select! {
        biased;
        value = wait => value,
        () = fence.over() => panic!("the fence ended while the test waited for the core"),
    }
}

#[tokio::test]
#[should_panic(expected = "the fence ended while the test waited for the core")]
async fn app_tools_relay_rig_fails_when_its_fence_ends() {
    let (_stop, fence) = fence_for(Duration::from_millis(50));
    let mut app = App::start(fence, Pipe::Memory);
    loop {
        app.receive().await;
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

#[tokio::test]
async fn app_tools_withdrawing_a_blocked_call_keeps_it_from_the_app() {
    for pipe in PIPES {
        let (_stop, fence) = fence();
        let mut app = App::ready(fence, *pipe).await;
        for id in [10, 11, 12] {
            app.call(fence, id);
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
}

#[tokio::test]
async fn app_tools_session_interrupt_and_close_revoke_calls_at_the_fence() {
    for (pipe, close) in PIPES.iter().flat_map(|pipe| [(pipe, false), (pipe, true)]) {
        let (_handle, stop) = process::stop_channel();
        let (session, _events) = crate::session::ProviderEvents::for_test();
        let fence: &Fence = Box::leak(Box::new(Fence::for_session(stop, Arc::clone(&session))));
        let mut app = App::ready(fence, *pipe).await;
        fence.begin_turn(1);
        app.call(fence, 10);
        app.call(fence, 11);
        app.blocked().await;
        // The session decides alone. Its driver has not told the relay yet.
        if close {
            assert!(session.close_input(|| {}).await.unwrap());
            app.quiet().await;
            assert_eq!(app.phases(), [("toolu_10".to_owned(), "call".to_owned())]);
            continue;
        }
        session.stop_grants(1);
        // The server keeps its pipe for the next turn, so a started frame ends.
        assert_eq!(app.receive().await["id"], 10);
        app.quiet().await;
        fence.begin_turn(2);
        app.call(fence, 12);
        assert_eq!(app.receive().await["id"], 12);
        let call = |id: &str| (id.to_owned(), "call".to_owned());
        assert_eq!(app.phases(), [call("toolu_10"), call("toolu_12")]);
    }
}

#[tokio::test]
async fn app_tools_session_end_never_completes_a_started_frame() {
    for (pipe, settled) in PIPES.iter().flat_map(|pipe| [(pipe, true), (pipe, false)]) {
        let (stop, fence) = fence();
        let mut app = App::ready(fence, *pipe).await;
        app.call(fence, 10);
        app.call(fence, 11);
        app.blocked().await;
        if settled {
            fence.end();
        } else {
            stop.request(process::StopReason::Cancel);
        }
        // The reader drains the pipe and still never sees the end of a frame.
        app.quiet().await;
        // The server keeps its stdin until the core ends it.
        assert!(!app.task.is_finished());
        app.task.abort();
        assert!(app.link.replies.recv().await.is_none());
    }
}

#[tokio::test]
async fn app_tools_rejects_replies_that_violate_mcp() {
    let result = |body: Value| json!({"jsonrpc":"2.0", "id":10, "result":body});
    let error = |body: Value| json!({"jsonrpc":"2.0", "id":10, "error":body});
    let text = json!({"type":"text", "text":"pong"});
    for (frame, accepted) in [
        (result(json!({"content":[]})), true),
        (
            result(json!({"content":[text], "isError":true, "structuredContent":{}})),
            true,
        ),
        (
            result(json!({"content":[{"type":"image", "data":"", "mimeType":"image/png"}]})),
            true,
        ),
        (
            result(json!({"content":[
                {"type":"audio", "data":"", "mimeType":"audio/wav"},
                {"type":"resource_link", "uri":"synthetic:one", "name":"one"},
                {"type":"resource", "resource":{"uri":"synthetic:one", "text":"one"}},
                {"type":"resource", "resource":{"uri":"synthetic:one", "blob":""}},
            ]})),
            true,
        ),
        (
            error(json!({"code":-32000, "message":"Synthetic", "data":1})),
            true,
        ),
        (
            result(json!({"content":[{"type":"image", "data":""}]})),
            false,
        ),
        (
            result(json!({"content":[{"type":"image", "mimeType":"image/png"}]})),
            false,
        ),
        (
            result(json!({"content":[{"type":"audio", "data":1, "mimeType":"audio/wav"}]})),
            false,
        ),
        (
            result(json!({"content":[{"type":"resource_link", "uri":"synthetic:one"}]})),
            false,
        ),
        (result(json!({"content":[{"type":"resource"}]})), false),
        (
            result(json!({"content":[{"type":"resource", "resource":{"uri":"synthetic:one"}}]})),
            false,
        ),
        (
            result(json!({"content":[{"type":"resource", "resource":{"text":"one"}}]})),
            false,
        ),
        (result(json!({"content":[{"type":"synthetic"}]})), false),
        (result(json!({})), false),
        (result(json!({"content":"pong"})), false),
        (result(json!({"content":["pong"]})), false),
        (result(json!({"content":[{"type":"text"}]})), false),
        (result(json!({"content":[], "isError":"no"})), false),
        (result(json!([])), false),
        (error(json!({})), false),
        (error(json!({"code":"x", "message":"Synthetic"})), false),
        (error(json!({"code":1.5, "message":"Synthetic"})), false),
        (error(json!({"code":-32000})), false),
        (json!({"jsonrpc":"2.0", "result":{"content":[]}}), false),
        (
            json!({"jsonrpc":"2.0", "id":null, "error":{"code":-32700, "message":"Synthetic"}}),
            false,
        ),
        (json!({"jsonrpc":"2.0", "id":{}, "method":"ping"}), false),
        (json!({"jsonrpc":"2.0", "id":null, "method":"ping"}), false),
    ] {
        let (_stop, fence) = fence();
        let mut app = App::ready(fence, Pipe::Memory).await;
        app.call(fence, 10);
        assert_eq!(app.receive().await["id"], 10);
        app.send(&frame).await;
        let reply = tokio::time::timeout(Duration::from_secs(2), app.link.replies.recv()).await;
        assert_eq!(reply.expect("an outcome").is_some(), accepted, "{frame}");
        if !accepted {
            assert_eq!(
                app.failure().await.reason(),
                Some("app_server_lost"),
                "{frame}"
            );
        }
    }
}

#[tokio::test]
async fn app_tools_discards_replies_nobody_waits_for() {
    let (_stop, fence) = fence();
    let mut app = App::ready(fence, Pipe::Memory).await;
    app.call(fence, 10);
    assert_eq!(app.receive().await["id"], 10);
    for id in [json!("10"), json!(-10), json!(99), json!(10)] {
        app.send(&json!({"jsonrpc":"2.0", "id":id, "result":{"content":[]}}))
            .await;
    }
    let reply = tokio::time::timeout(Duration::from_secs(2), app.link.replies.recv()).await;
    assert_eq!(reply.unwrap().expect("the matching reply").id, 10);
}

#[tokio::test]
async fn app_tools_rejects_malformed_catalog_pages() {
    let both = json!([tool("ping"), tool("lookup")]);
    for (page, accepted) in [
        (json!({"tools":both, "nextCursor":null}), true),
        (json!({"tools":both, "nextCursor":7}), false),
        (json!({"tools":both, "nextCursor":{"page":2}}), false),
        (json!({"tools":[{"name":"ping"}, tool("lookup")]}), false),
        (
            json!({"tools":[{"name":"ping", "inputSchema":[]}, tool("lookup")]}),
            false,
        ),
        (json!({"tools":{}}), false),
    ] {
        let (_stop, fence) = fence();
        let mut app = App::start(fence, Pipe::Memory);
        app.receive().await;
        app.greet().await;
        app.receive().await;
        app.receive().await;
        app.send(&json!({"jsonrpc":"2.0", "id":2, "result":page}))
            .await;
        let catalog = tokio::time::timeout(Duration::from_secs(2), &mut app.link.catalog).await;
        let catalog = catalog.expect("an outcome").unwrap();
        assert_eq!(catalog.is_ok(), accepted, "{page}");
    }
}

#[tokio::test]
async fn app_tools_refuses_a_reply_to_an_unwritten_request() {
    let (_stop, fence) = fence();
    let mut app = App::start(fence, Pipe::Memory);
    app.blocked().await;
    app.greet().await;
    assert_eq!(app.failure().await.code, "provider_error");
    assert!(app.link.catalog.await.unwrap().is_err());
}

#[tokio::test]
async fn app_tools_bounds_the_allowlisted_definitions_of_all_pages() {
    for (name, accepted) in [("lookup", false), ("secret", true)] {
        let (_stop, fence) = fence();
        let mut app = App::start(fence, Pipe::Memory);
        app.receive().await;
        app.greet().await;
        app.receive().await;
        // Each page fits into a frame. Unlisted tools do not count.
        let padding = "x".repeat(server::MAX_FRAME / 2 + 1);
        for (id, tool) in [(2, "ping"), (3, name)] {
            assert_eq!(app.receive().await["id"], id);
            app.send(
                &json!({"jsonrpc":"2.0", "id":id, "result":{"nextCursor":"more",
                "tools":[{"name":tool, "description":padding, "inputSchema":{"type":"object"}}]}}),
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
    let mut app = App::ready(fence, Pipe::Memory).await;
    for id in 10..20 {
        app.call(fence, id);
        assert_eq!(app.receive().await["id"], id);
    }
    let padding = "x".repeat(4000);
    let flood = async {
        for id in 10..20 {
            app.send(&json!({"jsonrpc":"2.0", "id":id, "result":{"content":[{"type":"text", "text":padding}]}}))
                .await;
        }
    };
    // Nobody reads the replies, so the server's own writes must block.
    let waited = tokio::time::timeout(Duration::from_millis(200), flood).await;
    assert!(waited.is_err(), "the core collected every reply");
}
