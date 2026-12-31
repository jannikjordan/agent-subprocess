use super::*;
use crate::system::platform::TemporaryDirectory;
use crate::wire::protocol::Inbound;
use std::fs;
use std::path::PathBuf;

mod auth_source;
mod local_only;
mod relay;
mod servers;
mod session;
mod status;
mod system_prompt;
mod window;

const PROMPT: &str = "Synthetic app_tools prompt";
const BASE_RUN: Needs = Needs {
    route: Route::Run,
    named: false,
    system_prompt: false,
};
const ID: &str = "00000000-0000-4000-8000-00000000c1a0";

/// How long a fake process waits for its next frame or for the end of its
/// input. It must outlive every run: one that gives up earlier is really gone,
/// and the core reports that instead of the expected outcome.
const PATIENCE_MS: u64 = 60_000;
/// How long a test waits for something that has to happen.
const PATIENCE: Duration = Duration::from_millis(PATIENCE_MS);
/// Only for tests in which the startup deadline itself has to pass.
const SHORT_STARTUP: Duration = Duration::from_secs(2);

struct Fake {
    _root: TemporaryDirectory,
    directory: PathBuf,
    store: PathBuf,
    workspace: PathBuf,
    request: Value,
    startup: Duration,
}

impl Fake {
    fn new(script: Vec<Value>) -> Self {
        let root = TemporaryDirectory::for_test();
        let directory = crate::system::platform::resolve(root.path()).unwrap();
        let workspace = directory.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let binary = crate::system::platform::resolve(crate::rules::evidence::schema_fake_cli()).unwrap();
        let scenario = directory.join("scenario.json");
        fs::write(&scenario, json!({
            "version": "2.1.400 (Claude Code)",
            "observe": "observations.jsonl",
            "account": {"result": {
                "loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "pro",
                    "configDirectory": directory.join("credentials"),
            }},
            "session": {"script": script, "eof_timeout_ms": PATIENCE_MS, "allow_unexpected": true},
        }).to_string()).unwrap();
        fs::create_dir(directory.join("credentials")).unwrap();
        fs::write(
            directory.join("server.json"),
            json!({
                "observe": "server.jsonl",
                "session": {"script": serving(), "eof_timeout_ms": PATIENCE_MS, "allow_unexpected": true},
            })
            .to_string(),
        )
        .unwrap();
        let request = json!({
            "type": "run", "run_id": "app-tools", "provider": "claude", "cwd": workspace,
            "prompt": PROMPT, "permissions": "app_tools", "deadline_seconds": 60.0,
            "model":"haiku", "executable": [binary, scenario],
            "app_tools": {"command": binary, "args": [directory.join("server.json"), "--input-format", "stream-json", "literal argv", ""], "allowed_tools": ["ping"]},
            "tool_inventory": true, "run_usage": true,
        });
        Self {
            _root: root,
            store: directory.join("credentials"),
            directory,
            workspace,
            request,
            startup: CONTROL_TIMEOUT,
        }
    }

    async fn run(&self) -> (Value, Vec<Value>) {
        self.run_with(|_| async {}).await
    }

    async fn run_with<F: std::future::Future<Output = ()>>(
        &self,
        trigger: impl FnOnce(process::StopHandle) -> F,
    ) -> (Value, Vec<Value>) {
        process::start_test_spawner();
        update(self, |scenario| {
            let script = &mut scenario["session"]["script"];
            *script = with_notices(script.as_array().unwrap()).into();
        });
        let Inbound::Run(request) =
            crate::wire::protocol::parse_frame(self.request.to_string().as_bytes(), true)
        else {
            panic!("run frame");
        };
        let writer = Writer::new();
        let (ready, receive) = tokio::sync::oneshot::channel();
        let serve = crate::serve(|_, sender, _, stop| {
            assert!(ready.send(stop).is_ok());
            sender.try_send(Inbound::Run(request)).unwrap();
            Ok((writer.clone(), move || drop(sender)))
        });
        let (code, ()) = tokio::join!(
            crate::rules::evidence::APP_TOOLS_TEST_MINIMUM.scope(
                [2, 1, 353],
                process::CHILD_ENVIRONMENT.scope(
                    self.environment(),
                    TEST_STARTUP_BUDGET.scope(self.startup, serve)
                ),
            ),
            async { trigger(receive.await.unwrap()).await },
        );
        assert_eq!(code, 0);
        let mut events = Vec::new();
        while let Some(event) = writer.take_event_for_one_turn_test() {
            events.push(event);
        }
        (
            writer.take_finished_for_test().unwrap()["result"].clone(),
            events,
        )
    }

    fn environment(&self) -> Vec<(OsString, OsString)> {
        let mut environment: Vec<(OsString, OsString)> = vec![
            ("CLAUDE_CONFIG_DIR".into(), self.store.clone().into()),
            (
                if cfg!(windows) { "USERPROFILE" } else { "HOME" }.into(),
                self.directory.clone().into(),
            ),
        ];
        for name in ["PATH", "SYSTEMROOT"] {
            environment.extend(std::env::var_os(name).map(|value| (name.into(), value)));
        }
        environment
    }

    fn observed(&self) -> Vec<Value> {
        self.log("observations.jsonl")
    }

    /// Requests and notifications that reached the app itself.
    fn app_methods(&self) -> Vec<String> {
        self.log("server.jsonl")
            .iter()
            .filter_map(|row| row["received"]["method"].as_str().map(str::to_owned))
            .collect()
    }

    fn log(&self, name: &str) -> Vec<Value> {
        fs::read_to_string(self.directory.join(name))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn expect(subtype: &str) -> Value {
    json!({"expect":{"type":"control_request", "request":{"subtype":subtype}}, "capture":{"id":"/request_id"}})
}

fn response(body: Value) -> Value {
    json!({"send":{"type":"control_response","response":{"request_id":{"$var":"id"},"subtype":"success","response":body}}})
}

/// The app's side of the handshake. It offers one tool more than allowed.
fn serving() -> Vec<Value> {
    vec![
        json!({"expect":{"id":1, "method":"initialize"}}),
        json!({"send":{"jsonrpc":"2.0", "id":1, "result":{"protocolVersion":"2025-06-18",
            "capabilities":{"tools":{"listChanged":true}, "prompts":{}}, "serverInfo":{"name":"synthetic", "version":"1"}}}}),
        json!({"expect":{"method":"notifications/initialized"}}),
        json!({"expect":{"id":2, "method":"tools/list"}}),
        json!({"send":{"jsonrpc":"2.0", "id":2, "result":{"tools":[tool("ping"), {"name":"unlisted"}]}}}),
    ]
}

fn tool(name: &str) -> Value {
    json!({"name":name, "inputSchema":{"type":"object"}})
}

fn message(control: &str, rpc: Value) -> Value {
    json!({"send":{"type":"control_request", "request_id":control, "request":{
        "subtype":"mcp_message", "server_name":"app", "message":rpc}}})
}

fn answer(control: &str, rpc: Value) -> Value {
    json!({"expect":{"type":"control_response", "response":{
        "subtype":"success", "request_id":control, "response":{"mcp_response":rpc}}},
        "defer":[expect("mcp_status")["expect"]]})
}

fn call(control: &str, tool_use: &str, name: &str) -> Value {
    message(
        control,
        json!({"jsonrpc":"2.0", "id":control, "method":"tools/call", "params":{
        "name":name, "arguments":{"n":1}, "_meta":{"claudecode/toolUseId":tool_use}}}),
    )
}

/// Add the informational records of a live session where Claude sent them, and
/// one type that no CLI knows.
fn with_notices(script: &[Value]) -> Vec<Value> {
    let system = |subtype| json!({"send":{"type":"system", "subtype":subtype, "session_id":ID}});
    let lifecycle = |state| json!({"send":{"type":"command_lifecycle", "state":state,
        "command_uuid":{"$var":"prompt"}, "session_id":ID}});
    script
        .iter()
        .flat_map(|step| {
            let mut step = step.clone();
            if step["expect"]["type"] == "user" {
                step["capture"]["prompt"] = json!("/uuid");
            }
            let sent = &step["send"];
            let notices = match (sent["type"].as_str(), step["expect"]["type"].as_str()) {
                _ if sent["request"]["message"]["method"] == "initialize" => {
                    vec![
                        system("ui_invalidate"),
                        json!({"send":{"type":"keep_alive"}}),
                    ]
                }
                (_, Some("user")) => {
                    vec![lifecycle("queued"), lifecycle("started"), system("status")]
                }
                (Some("system"), _) if sent["subtype"] == "init" => vec![system("status")],
                (Some("assistant" | "user"), _) => vec![
                    json!({"send":{"type":"rate_limit_event", "session_id":ID}}),
                    system("status"),
                    json!({"send":{"type":"synthetic_notice", "parent_tool_use_id":"toolu_1"}}),
                ],
                (Some("result"), _) => vec![lifecycle("completed")],
                _ => Vec::new(),
            };
            std::iter::once(step).chain(notices).collect::<Vec<_>>()
        })
        .collect()
}

fn starting() -> Vec<Value> {
    vec![
        expect("initialize"),
        message("m1", greeting()),
        answer(
            "m1",
            json!({"id":0, "result":{"capabilities":{"tools":{}}, "serverInfo":{"name":"synthetic"}}}),
        ),
        message(
            "m2",
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
        ),
        answer("m2", json!({"result":{}})),
        message(
            "m3",
            json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"}),
        ),
        answer("m3", json!({"id":1, "result":{"tools":[{"name":"ping"}]}})),
        response(json!({})),
        expect("mcp_status"),
    ]
}

fn greeting() -> Value {
    json!({"jsonrpc":"2.0", "id":0, "method":"initialize", "params":{"protocolVersion":"2025-06-18",
        "capabilities":{}, "clientInfo":{"name":"claude-code", "version":"1"}}})
}

/// Release the prompt and keep the next status poll open during the turn.
fn released() -> Vec<Value> {
    let mut script = starting();
    let poll = expect("mcp_status");
    script.extend([
        response(json!({"mcpServers":[]})),
        poll.clone(),
        response(json!({"mcpServers":[server("connected")]})),
        json!({"expect":{"type":"user","message":{"content":PROMPT}}, "defer":[poll["expect"]]}),
        poll,
    ]);
    script
}

/// Add a turn and answer the status request that [`released`] holds open only
/// after it. The core sends one every [`POLL`] and waits for the reply, so a
/// turn without a held request must not take longer than that.
fn play(fake: &Fake, turn: impl IntoIterator<Item = Value>) {
    update(fake, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.extend(turn);
        script.push(response(json!({"mcpServers":[server("connected")]})));
    });
}

/// Let the app server answer one call.
fn answering(fake: &Fake) {
    rewrite(fake, "server.json", |scenario| {
        scenario["session"]["script"].as_array_mut().unwrap().extend([
            json!({"expect":{"method":"tools/call", "params":{"name":"ping", "arguments":{"n":1},
                "_meta":{"claudecode/toolUseId":"toolu_1"}}}, "capture":{"rpc":"/id"}}),
            json!({"send":{"jsonrpc":"2.0", "id":{"$var":"rpc"}, "result":{"content":[{"type":"text","text":"pong"}]}}}),
        ])
    });
}

fn server(status: &str) -> Value {
    json!({"name":"app", "source":"sdk", "scope":"dynamic", "transport":"sdk", "status":status,
        "tools":[{"name":"ping"}]})
}

fn init(fake: &Fake, native: &[&str]) -> Value {
    let tools: Vec<&str> = std::iter::once("mcp__app__ping")
        .chain(native.iter().copied())
        .collect();
    json!({"send":{"type":"system","subtype":"init","cwd":fake.workspace,"model":"claude-haiku-4-5",
        "permissionMode":"dontAsk","apiKeySource":"none","session_id":ID,"tools":tools,
        "mcp_servers":[{"name":"app","source":"sdk","status":"connected"}],
        "slash_commands":[],"skills":[],"agents":["general-purpose"],"plugins":[]}})
}

fn result() -> Value {
    json!({"send":{"type":"result","subtype":"success","session_id":ID,"is_error":false,
        "result":"Synthetic answer","usage":{"input_tokens":3},"num_turns":1}})
}

fn update(fake: &Fake, edit: impl FnOnce(&mut Value)) {
    rewrite(fake, "scenario.json", edit);
}

fn rewrite(fake: &Fake, name: &str, edit: impl FnOnce(&mut Value)) {
    let path = fake.directory.join(name);
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edit(&mut scenario);
    fs::write(path, scenario.to_string()).unwrap();
}

fn transcript(fake: &Fake) -> Vec<Value> {
    let seen = fake.observed();
    let failed = seen.iter().find(|row| row.get("assertion_failed").is_some());
    assert!(failed.is_none(), "{failed:?} {seen:?}");
    assert!(
        seen.iter().all(|row| row.get("received_invalid").is_none()),
        "{seen:?}"
    );
    seen.iter()
        .filter_map(|row| row.get("received").cloned())
        .collect()
}

#[tokio::test]
async fn app_tools_status_gate_refusals_write_zero_prompt_bytes() {
    let mut scenarios = vec![
        (
            "missing initialize",
            vec![expect("initialize")],
            "provider_error",
        ),
        (
            "wrong id",
            vec![
                expect("initialize"),
                json!({"send":{"type":"control_response","response":{"subtype":"success","request_id":"other","response":{}}}}),
            ],
            "protocol_error",
        ),
        (
            "initialize mode",
            vec![
                expect("initialize"),
                response(json!({"permissionMode":"default"})),
            ],
            "permission_denied",
        ),
        ("missing status", starting(), "provider_error"),
        (
            "late initialize",
            vec![
                expect("initialize"),
                json!({"wait_for_file":"never", "timeout_ms":PATIENCE_MS}),
            ],
            "unsupported_setting",
        ),
    ];
    let mut late = starting();
    late.push(json!({"wait_for_file":"never", "timeout_ms":PATIENCE_MS}));
    scenarios.push(("late status", late, "unsupported_setting"));
    let mut refused = vec![
        (
            "extra server",
            json!({"mcpServers":[server("connected"), {"name":"other","source":"sdk","status":"connected"}]}),
            "permission_denied",
        ),
        (
            "provenance",
            json!({"mcpServers":[{"name":"app","source":"user","status":"connected","tools":[{"name":"ping"}]}]}),
            "permission_denied",
        ),
        (
            "extra tool",
            json!({"mcpServers":[{"name":"app","source":"sdk","status":"connected","tools":[{"name":"ping"},{"name":"lookup"}]}]}),
            "permission_denied",
        ),
        (
            "missing tool",
            json!({"mcpServers":[{"name":"app","source":"sdk","status":"connected","tools":[]}]}),
            "permission_denied",
        ),
        (
            "duplicate tool",
            json!({"mcpServers":[{"name":"app","source":"sdk","status":"connected","tools":[{"name":"ping"},{"name":"ping"}]}]}),
            "protocol_error",
        ),
        (
            "missing tools field",
            json!({"mcpServers":[{"name":"app","source":"sdk","status":"connected"}]}),
            "protocol_error",
        ),
        (
            "wrong launch type",
            json!({"mcpServers":[{"name":"app","source":"sdk","status":"connected",
                "config":{"type":"stdio"}, "tools":[{"name":"ping"}]}]}),
            "permission_denied",
        ),
        (
            "malformed status",
            json!({"mcpServers":"connected"}),
            "protocol_error",
        ),
    ];
    refused.push((
        "contradictory config transport",
        json!({
            "mcpServers":[{
                "name":"app", "source":"sdk", "status":"connected",
                "config":{"type":"http"}, "tools":[{"name":"ping"}],
            }]
        }),
        "permission_denied",
    ));
    for status in ["failed", "needs-auth", "disconnected"] {
        refused.push((
            status,
            json!({"mcpServers":[server(status)]}),
            "provider_error",
        ));
    }
    let mut absent = starting();
    for _ in 0..3 {
        absent.extend([response(json!({"mcpServers":[]})), expect("mcp_status")]);
    }
    scenarios.push(("absent app", absent, "unsupported_setting"));
    for (name, body, code) in refused {
        let mut script = starting();
        script.push(response(body));
        scenarios.push((name, script, code));
    }
    let mut unsupported = starting();
    unsupported.push(json!({"send":{"type":"control_response","response":{"subtype":"error","request_id":{"$var":"id"},"error":"unsupported"}}}));
    scenarios.push(("unsupported", unsupported, "unsupported_setting"));
    let mut contradiction = starting();
    contradiction.push(json!({"stdout":format!("{}\n{}\n", json!({"type":"control_response","response":{"subtype":"success","request_id":"app-tools-2","response":{"mcpServers":[server("connected")]}}}), json!({"type":"system","subtype":"status","permissionMode":"default"}))}));
    scenarios.push(("contradiction", contradiction, "permission_denied"));
    let mut duplicate = starting();
    let reply = json!({"type":"control_response","response":{"subtype":"success","request_id":"app-tools-2","response":{"mcpServers":[server("connected")]}}});
    duplicate.push(json!({"stdout":format!("{reply}\n{reply}\n")}));
    scenarios.push(("duplicate", duplicate, "protocol_error"));

    for (name, mut script, code) in scenarios {
        if matches!(name, "missing initialize" | "missing status") {
            script.push(json!({"exit":0}));
        }
        let mut fake = Fake::new(script);
        if matches!(name, "late initialize" | "late status" | "absent app") {
            fake.startup = SHORT_STARTUP;
        }
        let bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (result, _) = transport::TEST_PROMPT_BYTES
            .scope(Arc::clone(&bytes), fake.run())
            .await;
        assert_eq!(
            bytes.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "{name}"
        );
        assert_eq!(
            result["error"]["code"],
            code,
            "{name}: {result:?}, {:?}",
            fake.observed()
        );
        let wire = transcript(&fake);
        assert!(!wire.is_empty(), "{name}");
        assert!(
            wire.iter().all(|frame| frame["type"] != "user"),
            "{name}: {wire:?}"
        );
    }
}

#[tokio::test]
async fn app_tools_cancel_before_release_writes_zero_prompt_bytes() {
    let fake = Fake::new(vec![
        expect("initialize"),
        json!({"touch":"initialize-seen"}),
        json!({"wait_for_file":"never"}),
    ]);
    let seen = fake.directory.join("initialize-seen");
    let (result, _) = fake
        .run_with(|stop| async move {
            let by = Instant::now() + PATIENCE;
            while !seen.exists() {
                assert!(Instant::now() < by);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            stop.request(process::StopReason::Cancel);
        })
        .await;
    assert_eq!(result["status"], "cancelled");
    assert_eq!(transcript(&fake).len(), 1);
}

#[tokio::test]
async fn app_tools_relays_only_authorized_calls() {
    for native in [vec![], vec!["Read", "Grep", "Glob"]] {
        let mut script = released();
        // The CLI first reports the server as pending.
        let first = script.len() - 3;
        script.splice(
            first..first,
            [
                response(json!({"mcpServers":[server("pending")]})),
                expect("mcp_status"),
            ],
        );
        let mut fake = Fake::new(script);
        fake.request["app_tools"]["native_tools"] = json!(native);
        let used = |id: &str, name: &str| {
            json!({"send":{"type":"assistant","message":{"content":[
            {"type":"tool_use","id":id,"name":name,"input":{"n":1}}]}}})
        };
        let settled = |id: &str, error: bool| {
            json!({"send":{"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":id,"is_error":error,"content":"Synthetic"}]}}})
        };
        update(&fake, |scenario| {
            scenario["session"]["script"]
                .as_array_mut()
                .unwrap()
                .extend([
                    init(&fake, &native),
                    used("toolu_1", "mcp__app__ping"),
                    call("c1", "toolu_1", "ping"),
                    answer(
                        "c1",
                        json!({"id":"c1", "result":{"content":[{"type":"text","text":"pong"}]}}),
                    ),
                    call("c2", "toolu_1", "ping"),
                    answer("c2", json!({"id":"c2", "error":{"code":-32602}})),
                    settled("toolu_1", false),
                    // The server offers this tool, but the request did not allow it.
                    used("toolu_2", "mcp__app__unlisted"),
                    call("c3", "toolu_2", "unlisted"),
                    answer("c3", json!({"id":"c3", "error":{"code":-32602}})),
                    settled("toolu_2", true),
                    result(),
                    response(json!({"mcpServers":[server("connected")]})),
                ])
        });
        answering(&fake);
        let (result, events) = fake.run().await;
        assert_eq!(
            result["status"],
            "succeeded",
            "{result:?}, {:?}",
            fake.observed()
        );
        transcript(&fake);
        assert_eq!(result["text"], "Synthetic answer");
        assert_eq!(result["usage_summary"]["input_tokens"], 3);
        assert_eq!(result["tool_inventory"]["native_tools"], json!(native));
        assert_eq!(
            events
                .iter()
                .filter(|event| event["kind"] == "tool_inventory")
                .count(),
            2
        );
        let calls: Vec<_> = events
            .iter()
            .filter_map(|event| {
                let call = event.get("app_tool")?;
                Some((call["name"].as_str()?, call["phase"].as_str()?))
            })
            .collect();
        assert_eq!(
            calls,
            [
                ("ping", "call"),
                ("ping", "result"),
                ("ping", "denied"),
                ("unlisted", "denied")
            ]
        );
        assert_eq!(
            fake.app_methods(),
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/call"
            ]
        );
        let app = fake.log("server.jsonl");
        assert_eq!(
            app[0]["argv"],
            json!(["--input-format", "stream-json", "literal argv", ""])
        );
        let seen = fake.observed();
        let argv = seen
            .iter()
            .find(|row| row["kind"] == "session" && row.get("argv").is_some())
            .unwrap();
        let mcp = json!({"mcpServers":{"app":{"type":"sdk", "name":"app"}}}).to_string();
        let tools = native.join(",");
        assert_eq!(
            argv["argv"],
            json!([
                "--print",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--no-session-persistence",
                "--restricted",
                "--no-chrome",
                "--disable-slash-commands",
                "--setting-sources",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                mcp,
                "--settings",
                r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true,"fastMode":false,"autoMemoryEnabled":false}"#,
                "--permission-prompts",
                "none",
                "--permission-mode",
                "dontAsk",
                "--tools",
                tools,
                "--allowedTools",
                "mcp__app__ping",
                "--model",
                "haiku"
            ])
        );
    }
}

#[tokio::test]
async fn app_tools_post_prompt_init_refusals_accept_no_output() {
    let fields = [
        ("tools", json!(["mcp__app__ping", "Bash"])),
        (
            "mcp_servers",
            json!([{"name":"app","source":"user","status":"connected"}]),
        ),
        ("permissionMode", json!("default")),
        ("cwd", json!("/")),
        ("apiKeySource", json!("api_key")),
        ("session_id", json!("noncanonical")),
        ("model", json!("unexpected")),
        ("skills", json!(["synthetic"])),
    ];
    for (field, wrong) in fields.into_iter().chain([("missing", Value::Null)]) {
        let mut script = starting();
        script.extend([
            response(json!({"mcpServers":[server("connected")]})),
            json!({"expect":{"type":"user"}}),
        ]);
        let fake = Fake::new(script);
        update(&fake, |scenario| {
            let steps = scenario["session"]["script"].as_array_mut().unwrap();
            let output = json!({"type":"stream_event","event":{
                "type":"content_block_delta","delta":{"type":"text_delta","text":"Never deliver"}
            }});
            if field == "missing" {
                steps.push(json!({"send":output}));
            } else {
                let mut init = init(&fake, &[]);
                init["send"][field] = wrong;
                steps.push(json!({"stdout":format!("{}\n{output}\n", init["send"])}));
            }
        });
        let (result, events) = fake.run().await;
        assert_eq!(result["status"], "failed", "{field}: {result:?}");
        assert!(
            events
                .iter()
                .all(|event| matches!(event["kind"].as_str(), Some("started" | "tool_inventory"))),
            "{field}: {events:?}"
        );
        assert!(
            transcript(&fake)
                .iter()
                .any(|frame| frame["type"] == "user"),
            "{field}"
        );
    }
}

#[test]
fn app_tools_calls_ignore_unknown_stream_events() {
    let config: Config = Config::single(
        serde_json::from_value(json!({"command":"app", "allowed_tools":["ping"]})).unwrap(),
    );
    let writer = crate::wire::protocol::Writer::new();
    let observe = |event: Value| {
        calls::Calls::default().observe(
            &json!({"type":"stream_event", "event":event}),
            &config,
            &writer,
        )
    };
    for kind in ["ping", "synthetic_event"] {
        assert!(observe(json!({"type":kind})).is_ok(), "{kind}");
    }
    for event in [json!({}), json!({"type":1})] {
        assert!(observe(event.clone()).is_err(), "{event}");
    }
}

#[test]
fn app_tools_every_background_task_record_is_turn_data() {
    for subtype in [
        "task_started",
        "task_progress",
        "task_updated",
        "task_notification",
    ] {
        let record = json!({"type":"system", "subtype":subtype});
        assert!(carries_turn("system", &record), "{subtype}");
    }
}

#[tokio::test]
async fn app_tools_heartbeats_do_not_count_as_informational_records() {
    let mut ignored = MAX_IGNORED;
    count_informational("keep_alive", &mut ignored).unwrap();
    assert_eq!(ignored, MAX_IGNORED);

    let fake = Fake::new(released());
    let heartbeat = json!({"send":{"type":"keep_alive"}});
    play(&fake, [init(&fake, &[]), heartbeat, result()]);
    let (result, _) = fake.run().await;
    assert_eq!(result["status"], "succeeded", "{result:?}");
}

#[test]
fn app_tools_rejects_informational_records_over_the_limit() {
    let mut ignored = MAX_IGNORED - 1;
    count_informational("synthetic", &mut ignored).unwrap();
    let error = count_informational("synthetic", &mut ignored).unwrap_err();
    assert_eq!(error.code(), Some("protocol_error"));
    assert!(error.into_failure().message.contains("too many informational"));
}

#[test]
fn app_tools_raw_frame_rejects_duplicate_and_unknown_config_members() {
    let fake = Fake::new(vec![]);
    let mut frame = fake.request.clone();
    frame.as_object_mut().unwrap().remove("app_tools");
    let base = frame.to_string();
    let command = fake.request["app_tools"]["command"].to_string();
    // The launch limit counts text, not its longest JSON spelling.
    for (length, accepted) in [(7000, true), (8192, false)] {
        let escaped = r"\u0001".repeat(length);
        let text = format!(
            r#"{},"app_tools":{{"command":{command},"allowed_tools":["ping"],"args":["{escaped}"]}}}}"#,
            &base[..base.len() - 1]
        );
        let Inbound::Run(parsed) = crate::wire::protocol::parse_frame(text.as_bytes(), true) else {
            panic!("attributable request");
        };
        assert_eq!(parsed.selector_failure.is_none(), accepted, "{length}");
    }
    for config in [
        format!(r#"{{"command":{command},"command":{command},"allowed_tools":["ping"]}}"#),
        format!(r#"{{"command":{command},"allowed_tools":["ping"],"env":{{}}}}"#),
        format!(r#"{{"command":{command},"allowed_tools":["ping","ping"]}}"#),
        format!(r#"{{"command":{command},"allowed_tools":["ping"],"args":["${{HOME}}"]}}"#),
    ] {
        let text = format!(r#"{},"app_tools":{config}}}"#, &base[..base.len() - 1]);
        let Inbound::Run(parsed) = crate::wire::protocol::parse_frame(text.as_bytes(), true) else {
            panic!("{text}");
        };
        assert_eq!(parsed.selector_failure.unwrap().code, "invalid_request");
    }
}

#[tokio::test]
async fn app_tools_turn_refuses_conflicting_calls_pending_eof_and_live_drift() {
    for case in [
        "input_conflict",
        "result_conflict",
        "denial_after_success",
        "partial_settlement",
        "wrong_prompt_uuid",
        "wrong_assistant_model",
        "wrong_stream_model",
        "unrequested_success",
        "unanswered_success",
        "pending",
        "drift",
        "vanished",
        "mode",
        "control",
        "background",
        "synthetic",
        "timeout",
    ] {
        let fake = Fake::new(released());
        let mut tool =
            json!({"type":"tool_use","id":"toolu_1","name":"mcp__app__ping","input":{"n":1}});
        let mut settlement =
            json!({"type":"tool_result","tool_use_id":"toolu_1","is_error":false,"content":"One"});
        let wrap = |kind, block| json!({"send":{"type":kind,"message":{"content":[block]}}});
        let mut steps = vec![init(&fake, &[]), wrap("assistant", tool.clone())];
        match case {
            "input_conflict" => {
                tool["input"]["n"] = json!(2);
                steps.push(wrap("assistant", tool));
            }
            "unrequested_success" => steps.extend([wrap("user", settlement), result()]),
            "unanswered_success" => steps.extend([
                call("c1", "toolu_1", "ping"),
                wrap("user", settlement),
                result(),
            ]),
            "result_conflict" => {
                settlement["is_error"] = json!(true);
                steps.push(wrap("user", settlement.clone()));
                settlement["content"] = json!("Two");
                steps.push(wrap("user", settlement));
            }
            "denial_after_success" => {
                steps.extend([
                    call("c1", "toolu_1", "ping"),
                    answer("c1", json!({"id":"c1", "result":{}})),
                    wrap("user", settlement.clone()),
                ]);
                let mut terminal = result();
                terminal["send"]["permission_denials"] =
                    json!([{"tool_name":"mcp__app__ping","tool_use_id":"toolu_1"}]);
                steps.push(terminal);
            }
            "partial_settlement" => {
                steps.push(json!({"send":{"type":"stream_event","event":{
                    "type":"content_block_start","content_block":settlement
                }}}));
                steps.push(result());
            }
            "wrong_prompt_uuid" => {
                settlement["is_error"] = json!(true);
                steps.push(wrap("user", settlement));
                let mut terminal = result();
                terminal["send"]["user_message_uuid"] = json!(ID);
                steps.push(terminal);
            }
            "wrong_assistant_model" => {
                steps.push(json!({"send":{"type":"assistant","message":{
                    "model":"claude-opus-4-7","content":[{"type":"text","text":"Never deliver"}]
                }}}))
            }
            "wrong_stream_model" => steps.push(json!({"send":{"type":"stream_event","event":{
                "type":"message_start","message":{"model":"claude-opus-4-7","content":[]}
            }}})),
            "pending" => steps.push(result()),
            "drift" => {
                steps.push(response(json!({"mcpServers":[server("disconnected")]})))
            }
            "vanished" => steps.push(response(json!({"mcpServers":[]}))),
            "control" => steps.push(json!({"send":{"type":"control_request",
                "request_id":"c9", "request":{"subtype":"synthetic"}}})),
            "background" => steps.push(
                json!({"send":{"type":"system","subtype":"task_started","session_id":ID}}),
            ),
            // The CLI reports an API error in its own words.
            "synthetic" => {
                settlement["is_error"] = json!(true);
                steps.push(wrap("user", settlement));
                steps.push(json!({"send":{"type":"assistant","message":{
                    "model":"<synthetic>","content":[{"type":"text","text":"Synthetic"}]
                }}}));
                let mut terminal = result();
                terminal["send"]["is_error"] = json!(true);
                steps.push(terminal);
            }
            "mode" => steps.push(
                json!({"send":{"type":"system","subtype":"status","permissionMode":"default"}}),
            ),
            "timeout" => {
                let mut terminal = result();
                terminal["send"]["subtype"] = json!("error_mcp_timeout");
                terminal["send"]["is_error"] = json!(true);
                steps.push(terminal);
            }
            _ => unreachable!(),
        }
        play(&fake, steps);
        if case == "denial_after_success" {
            answering(&fake);
        }
        let (result, _) = fake.run().await;
        assert_eq!(result["status"], "failed", "{case}: {result:?}");
        if let Some(message) = match case {
            "unrequested_success" | "unanswered_success" => Some("the app did not complete"),
            "denial_after_success" => Some("after reporting its success"),
            _ => None,
        } {
            let error = result["error"]["message"].as_str().unwrap();
            assert!(error.contains(message), "{case}: {result:?}");
        }
        assert_eq!(
            result["error"]["code"],
            match case {
                "drift" | "timeout" | "synthetic" => "provider_error",
                "mode"
                | "control"
                | "background"
                | "vanished"
                | "wrong_prompt_uuid"
                | "wrong_assistant_model"
                | "wrong_stream_model" => "permission_denied",
                _ => "protocol_error",
            },
            "{case}: {result:?}"
        );
    }
}

#[tokio::test]
async fn app_tools_rejects_unqualified_version_and_missing_capability_before_session() {
    for case in ["old", "unknown", "missing_option", "wrong_auth_store"] {
        let fake = Fake::new(vec![]);
        update(&fake, |scenario| match case {
            "old" => scenario["version"] = json!("2.1.352 (Claude Code)"),
            "unknown" => scenario["version"] = json!("unrecognized build"),
            "missing_option" => scenario["help"] = json!({"omit":["--setting-sources"]}),
            "wrong_auth_store" => scenario["account"]["result"]["configDirectory"] = json!("/"),
            _ => unreachable!(),
        });
        let (result, _) = fake.run().await;
        assert_eq!(result["status"], "failed", "{case}: {result:?}");
        assert!(
            fake.observed().iter().all(|row| row["kind"] != "session"),
            "{case}: {:?}",
            fake.observed()
        );
    }
}

#[tokio::test]
async fn app_tools_cancellation_after_attestation_keeps_the_writer_closed() {
    let mut script = starting();
    script.extend([
        response(json!({"mcpServers":[server("connected")]})),
        json!({"expect_eof": true}),
    ]);
    let fake = Fake::new(script);
    let hold = Arc::new(transport::ApprovalHold::default());
    let bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (result, events) = transport::TEST_PROMPT_HOLD
        .scope(
            Arc::clone(&hold),
            transport::TEST_PROMPT_BYTES.scope(
                Arc::clone(&bytes),
                fake.run_with(|stop| async move {
                    tokio::time::timeout(PATIENCE, hold.entered.notified())
                        .await
                        .unwrap();
                    stop.request(process::StopReason::Cancel);
                    hold.resume.notify_one();
                }),
            ),
        )
        .await;
    assert_eq!(result["status"], "cancelled", "{result}");
    assert!(events.iter().any(|event| event["kind"] == "tool_inventory"));
    assert_eq!(bytes.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert!(
        transcript(&fake)
            .iter()
            .all(|frame| frame["type"] != "user")
    );
    assert!(fake.observed().iter().any(|row| row["stdin_eof"] == true));
}

#[tokio::test]
async fn app_tools_discovery_probes_without_a_session() {
    process::start_test_spawner();
    let fake = Fake::new(vec![]);
    update(&fake, |scenario| {
        scenario["record_env"] = json!(["ANTHROPIC_CONFIG_DIR"])
    });
    let argv: Vec<String> = serde_json::from_value(fake.request["executable"].clone()).unwrap();
    let (_handle, stop) = process::stop_channel();
    let query = || {
        crate::rules::evidence::APP_TOOLS_TEST_MINIMUM.scope(
            [2, 1, 353],
            process::CHILD_ENVIRONMENT.scope(
                fake.environment(),
                discovery(
                    Provider::Claude,
                    BASE_RUN,
                    platform::current().unwrap(),
                    Some(&argv),
                    HelpCache::default(),
                    &stop,
                    Instant::now() + PATIENCE,
                ),
            ),
        )
    };
    let facts = query().await;
    assert!(facts["problem"].is_null(), "{facts}");
    let probes = fake.observed();
    assert!(!probes.is_empty());
    assert!(
        probes
            .iter()
            .filter(|row| row.get("argv").is_some())
            .all(|row| {
                row["kind"] != "session" && row["env"]["ANTHROPIC_CONFIG_DIR"].is_string()
            }),
        "{probes:?}"
    );
    update(&fake, |scenario| {
        scenario["version"] = json!("2.1.352 (Claude Code)")
    });
    assert!(query().await["problem"].is_string());
}

#[tokio::test]
async fn app_tools_server_startup_failures_never_start_claude() {
    let greeting = |result: Value| json!({"send":{"jsonrpc":"2.0", "id":1, "result":result}});
    let mut missing = serving();
    missing[4]["send"]["result"]["tools"] = json!([{"name":"unlisted"}]);
    // The reply to `tools/list` arrives together with the greeting.
    let mut early = serving();
    let greeted = format!("{}\n{}\n", early[1]["send"], early[4]["send"]);
    early.splice(
        1..,
        [json!({"stdout":greeted}), json!({"wait_for_file":"never"})],
    );
    let mut unknown = serving();
    unknown[1]["send"]["result"]["protocolVersion"] = json!("1999-01-01");
    let page = |id: u64, tool: Value| {
        [
            json!({"expect":{"id":id, "method":"tools/list"}}),
            json!({"send":{"jsonrpc":"2.0", "id":id, "result":{"tools":[tool], "nextCursor":"more"}}}),
        ]
    };
    let mut endless = serving()[..3].to_vec();
    endless.extend((2..18).flat_map(|id| page(id, json!({"name":format!("tool-{id}")}))));
    endless.push(json!({"wait_for_file":"never"}));
    for (case, script) in [
        ("no program", vec![]),
        ("early exit", vec![json!({"exit":0})]),
        ("no answer", vec![json!({"wait_for_file":"never"})]),
        ("not a server", vec![json!({"stdout":"synthetic banner\n"})]),
        (
            "bad greeting",
            vec![
                serving()[0].clone(),
                greeting(json!({"protocolVersion":"2025-06-18"})),
            ],
        ),
        ("missing tool", missing),
        ("early answer", early),
        ("unknown revision", unknown),
        ("endless catalog", endless),
    ] {
        let mut fake = Fake::new(vec![]);
        rewrite(&fake, "server.json", |scenario| {
            scenario["session"]["script"] = json!(script)
        });
        if case == "no program" {
            fake.request["app_tools"]["command"] = json!(fake.directory.join("absent"));
        }
        if case == "no answer" {
            fake.startup = SHORT_STARTUP;
        }
        let (result, _) = fake.run().await;
        assert_eq!(
            result["error"]["reason"], "app_server_startup",
            "{case}: {result:?}"
        );
        let message = result["error"]["message"].as_str().unwrap();
        let cause = match case {
            "missing tool" => "every allowlisted tool",
            "early answer" => "before receiving it",
            "unknown revision" | "bad greeting" => "invalid initialize result",
            "endless catalog" => "too many tool list pages",
            _ => "",
        };
        assert!(message.contains(cause), "{case}: {result:?}");
        assert!(
            fake.observed().iter().all(|row| row["kind"] != "session"),
            "{case}"
        );
    }
}

/// A run whose app server has received a call and then performs `steps`.
fn calling(steps: Vec<Value>) -> Fake {
    let fake = Fake::new(released());
    update(&fake, |scenario| {
        scenario["session"]["script"]
            .as_array_mut()
            .unwrap()
            .extend([
                init(&fake, &[]),
                json!({"send":{"type":"assistant","message":{"content":[
                {"type":"tool_use","id":"toolu_1","name":"mcp__app__ping","input":{"n":1}}]}}}),
                call("c1", "toolu_1", "ping"),
                json!({"write_pid":"claude.pid"}),
                json!({"wait_for_file":"never"}),
            ])
    });
    rewrite(&fake, "server.json", |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.push(json!({"expect":{"method":"tools/call"}}));
        script.extend(steps);
    });
    fake
}

#[tokio::test]
async fn app_tools_loses_a_server_that_exits_or_breaks_the_protocol() {
    for step in [
        vec![json!({"exit":0})],
        // The descendant keeps stdout open, so only the exit itself shows the loss.
        vec![stubborn().remove(0), json!({"exit":0})],
        vec![json!({"stdout":"not json\n"})],
        vec![json!({"stdout":"x", "repeat":server::MAX_FRAME + 1})],
    ] {
        let fake = calling(step.clone());
        let (result, _) = fake.run().await;
        assert_eq!(
            result["error"]["reason"], "app_server_lost",
            "{step:?}: {result:?}"
        );
    }
}

#[tokio::test]
async fn app_tools_keeps_a_server_loss_after_the_final_answer() {
    for consequence in [
        response(json!({"mcpServers":[server("connected")]})),
        // Claude itself then breaks off with a less useful error.
        result(),
        json!({"exit":3}),
    ] {
        let fake = Fake::new(released());
        update(&fake, |scenario| {
            scenario["session"]["script"]
                .as_array_mut()
                .unwrap()
                .extend([
                    init(&fake, &[]),
                    result(),
                    json!({"touch":"answered"}),
                    json!({"wait_for_file":"left"}),
                    json!({"sleep_ms":300}),
                    consequence.clone(),
                ])
        });
        rewrite(&fake, "server.json", |scenario| {
            scenario["session"]["script"]
                .as_array_mut()
                .unwrap()
                .extend([
                    json!({"wait_for_file":"answered"}),
                    json!({"touch":"left"}),
                    json!({"exit":0}),
                ])
        });
        let (result, _) = fake.run().await;
        assert_eq!(
            result["error"]["reason"], "app_server_lost",
            "{consequence}: {result:?}"
        );
        assert!(result["text"].is_null());
    }
}

#[tokio::test]
async fn app_tools_keeps_claudes_failure_before_a_server_loss() {
    let fake = Fake::new(released());
    update(&fake, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.extend([init(&fake, &[]), init(&fake, &[])]);
    });
    rewrite(&fake, "server.json", |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.extend([
            json!({"write_pid":"server.pid"}),
            json!({"wait_for_file":"leave"}),
            json!({"exit":0}),
        ]);
    });
    // The server exits while Claude is cleaned up after its own failure.
    let hold = process::test_cleanup::Scope::new(&fake.workspace);
    let (result, _) = fake
        .run_with(|_| async {
            hold.gate.entered.notified().await;
            let server = pid(fake.directory.join("server.pid")).await;
            assert!(alive(server));
            fs::write(fake.directory.join("leave"), "").unwrap();
            while alive(server) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            hold.gate.release.notify_one();
        })
        .await;
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("repeated or late"), "{result:?}");
}

#[tokio::test]
async fn app_tools_tells_an_exited_server_from_an_intended_stop() {
    for leaves in [true, false] {
        process::start_test_spawner();
        let fake = Fake::new(vec![]);
        rewrite(
            &fake,
            "server.json",
            |scenario| {
                scenario["session"]["script"] =
                    json!([{"write_pid":"server.pid"}, {"wait_for_file":"leave"}, {"touch":"leaving"}, {"exit":0}])
            },
        );
        let binary = crate::rules::evidence::schema_fake_cli();
        let spec = Spec {
            argv: vec![
                binary.into(),
                fake.directory.join("server.json").into(),
                "--input-format".into(),
                "stream-json".into(),
            ],
            cwd: fake.directory.clone(),
            env: fake.environment(),
            label: hook_label!("app-server"),
        };
        let (handle, stop) = process::stop_channel();
        let startup = Instant::now() + PATIENCE;
        let running = tokio::sync::Notify::new();
        let served = process::with_server_child((spec, crate::system::process::StartGate::off()), &stop, startup, |input, output| async {
            let _open = (input, output);
            running.notify_one();
            std::future::pending().await
        });
        let stopping = async {
            // A stop during startup is a cancelled start.
            running.notified().await;
            let server = pid(fake.directory.join("server.pid")).await;
            if leaves {
                fs::write(fake.directory.join("leave"), "").unwrap();
                // Block the runtime, so the exit and the stop become ready together.
                let started = Instant::now();
                while !fake.directory.join("leaving").is_file() {
                    assert!(started.elapsed() < PATIENCE);
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(700));
            }
            assert!(leaves || alive(server));
            handle.request(process::StopReason::Cancel);
        };
        let (served, ()) = tokio::join!(served, stopping);
        assert_eq!(served.is_err(), leaves, "{served:?}");
    }
}

#[tokio::test]
async fn app_tools_needs_a_status_requested_after_the_handshake() {
    let mut script = starting();
    // Ask for the status first, then run the handshake, then answer.
    let status = script.pop().unwrap();
    let initialized = script.pop().unwrap();
    script.splice(1..1, [initialized, status]);
    let connected = response(json!({"mcpServers":[server("connected")]}));
    script.extend([
        connected.clone(),
        expect("mcp_status"),
        connected,
        json!({"expect":{"type":"user"}}),
        json!({"exit":0}),
    ]);
    let fake = Fake::new(script);
    fake.run().await;
    let order: Vec<_> = transcript(&fake)
        .iter()
        .filter_map(|frame| match frame["type"].as_str() {
            Some("user") => Some("prompt".to_owned()),
            _ => frame["request"]["subtype"].as_str().map(str::to_owned),
        })
        .collect();
    // Further polls can follow until Claude has left.
    assert_eq!(order[..4], ["initialize", "mcp_status", "mcp_status", "prompt"]);
    assert!(order[4..].iter().all(|kind| kind == "mcp_status"), "{order:?}");
}

/// Change the credential store once the core starts the app server.
async fn run_with_store_change(fake: &Fake, change: impl Fn() + 'static) -> Value {
    run_with_spawn_hook(fake, move |label| {
        if label == "app-server" {
            change();
        }
    })
    .await
}

async fn run_with_spawn_hook(fake: &Fake, hook: impl Fn(&str) + 'static) -> Value {
    let hook = Box::new(move |spec: &Spec| {
        hook(spec.label);
        Ok(())
    });
    crate::run_test_hooks::BEFORE_SPAWN
        .scope(hook, fake.run())
        .await
        .0
}

#[tokio::test]
async fn app_tools_store_change_after_the_login_check_never_starts_claude() {
    let fake = Fake::new(vec![]);
    let store = fake.directory.join("credentials");
    let moved = fake.directory.join("moved");
    let result = run_with_store_change(&fake, move || {
        fs::rename(&store, &moved).unwrap();
        fs::create_dir(&store).unwrap();
    })
    .await;
    assert_eq!(result["error"]["code"], "core_error", "{result:?}");
    assert!(fake.observed().iter().all(|row| row["kind"] != "session"));
}

#[tokio::test]
async fn app_tools_accepts_a_missing_store_that_claude_creates() {
    // macOS keeps the login in the Keychain, so the directory can be absent.
    let fake = Fake::new(released());
    play(&fake, [init(&fake, &[]), result()]);
    let store = fake.directory.join("credentials");
    fs::remove_dir(&store).unwrap();
    let result = run_with_store_change(&fake, move || fs::create_dir(&store).unwrap()).await;
    assert_eq!(result["status"], "succeeded", "{result:?}");
}

#[tokio::test]
async fn app_tools_replacing_a_created_store_withholds_the_prompt() {
    let fake = Fake::new(released());
    let store = fake.directory.join("credentials");
    let moved = fake.directory.join("moved");
    fs::remove_dir(&store).unwrap();
    let result = run_with_spawn_hook(&fake, move |label| match label {
        "app-server" => fs::create_dir(&store).unwrap(),
        "run" => {
            fs::rename(&store, &moved).unwrap();
            fs::create_dir(&store).unwrap();
        }
        _ => {}
    })
    .await;
    assert_eq!(result["error"]["code"], "core_error", "{result:?}");
    assert!(
        fake.observed()
            .iter()
            .all(|row| row["received"]["type"] != "user")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn app_tools_redirected_missing_store_never_starts_claude() {
    let mut fake = Fake::new(vec![]);
    let link = fake.directory.join("link");
    for name in ["first", "second"] {
        fs::create_dir(fake.directory.join(name)).unwrap();
    }
    std::os::unix::fs::symlink(fake.directory.join("first"), &link).unwrap();
    fake.store = link.join("credentials");
    update(&fake, |scenario| {
        scenario["account"]["result"]["configDirectory"] = json!(fake.store)
    });
    let second = fake.directory.join("second");
    let result = run_with_store_change(&fake, move || {
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();
    })
    .await;
    assert_eq!(result["error"]["code"], "core_error", "{result:?}");
    assert!(fake.observed().iter().all(|row| row["kind"] != "session"));
}

#[tokio::test]
async fn app_tools_cancel_during_final_settlement_never_reports_success() {
    use crate::run_test_hooks::{SETTLEMENT, SettlementGate};
    let fake = Fake::new(released());
    play(&fake, [init(&fake, &[]), result()]);
    let (entered, settling) = tokio::sync::oneshot::channel();
    let (resume, held) = tokio::sync::oneshot::channel();
    let gate = std::cell::RefCell::new(Some(SettlementGate {
        entered,
        resume: held,
    }));
    let run = fake.run_with(|stop| async move {
        settling.await.unwrap();
        stop.request(process::StopReason::Cancel);
        resume.send(()).unwrap();
    });
    // A run that skips the gate would leave the trigger waiting forever.
    let (result, _) = tokio::time::timeout(PATIENCE, SETTLEMENT.scope(gate, run))
        .await
        .expect("the run never settled");
    assert_eq!(result["status"], "cancelled", "{result:?}");
    assert!(result["text"].is_null());
}

#[cfg(unix)]
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(windows)]
fn alive(pid: i32) -> bool {
    windows_process_alive(pid, None)
}

#[cfg(windows)]
fn windows_process_alive(pid: i32, latest_creation: Option<u64>) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };
    // SAFETY: the handle is checked, polled without waiting and closed here.
    unsafe {
        let access = if latest_creation.is_some() {
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION
        } else {
            PROCESS_SYNCHRONIZE
        };
        let process = OpenProcess(access, 0, pid as u32);
        if process.is_null() {
            return latest_creation.is_some() && GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let wait = WaitForSingleObject(process, 0);
        let mut running = if latest_creation.is_some() {
            wait != WAIT_OBJECT_0
        } else {
            wait == WAIT_TIMEOUT
        };
        if running && let Some(latest) = latest_creation {
            let (mut creation, mut exit, mut kernel, mut user) = (
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
            );
            if GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
                let created = (u64::from(creation.dwHighDateTime) << 32)
                    | u64::from(creation.dwLowDateTime);
                running = created <= latest;
            }
        }
        CloseHandle(process);
        running
    }
}

/// Check the recorded process immediately, accounting for PID reuse on Windows.
fn recorded_process_alive(path: &std::path::Path) -> bool {
    let pid = fs::read_to_string(path).unwrap().parse().unwrap();
    #[cfg(unix)]
    return alive(pid);
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Both timestamps use 100 ns units since 1601. The server is created
        // before writing its own PID file; 50 ms covers coarse system clock ticks.
        let written = fs::metadata(path).unwrap().last_write_time();
        windows_process_alive(pid, Some(written.saturating_add(500_000)))
    }
}

async fn pid(path: PathBuf) -> i32 {
    let by = Instant::now() + PATIENCE;
    loop {
        if let Some(pid) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| text.parse().ok())
        {
            return pid;
        }
        assert!(Instant::now() < by, "{} did not appear", path.display());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Wait longer than any deadline without reading stdin or honoring its end.
fn stubborn() -> Vec<Value> {
    let hold = json!({"wait_for_file":"never", "timeout_ms":60_000});
    vec![
        json!({"spawn":{"steps":[{"write_pid":"descendant.pid"}, hold]}}),
        json!({"write_pid":"server.pid"}),
        hold,
    ]
}

#[tokio::test]
async fn app_tools_cancel_reaps_a_server_that_ignores_eof_and_its_descendant() {
    let fake = calling(stubborn());
    let paths = ["server.pid", "descendant.pid"].map(|name| fake.directory.join(name));
    let waiting = paths.clone();
    let (result, _) = fake
        .run_with(|stop| async move {
            for path in waiting {
                pid(path).await;
            }
            stop.request(process::StopReason::Cancel);
        })
        .await;
    assert_eq!(result["status"], "cancelled", "{result:?}");
    for path in paths {
        assert!(!recorded_process_alive(&path), "{}", path.display());
    }
    assert_eq!(fake.app_methods().last().unwrap(), "tools/call");
}

/// Once the fence ends, the relay keeps each server's pipes open and waits.
/// Only the run's own stop and deadline end it then.
#[tokio::test]
async fn app_tools_stop_and_deadline_end_a_run_whose_relay_only_waits() {
    tokio::join!(
        end_a_waiting_run("handshake", None, "cancelled"),
        end_a_waiting_run("blocked call", None, "cancelled"),
        end_a_waiting_run("blocked answer", None, "cancelled"),
        // Each run has to reach its waiting state first, also under load.
        end_a_waiting_run("handshake", Some(20.0), "failed"),
        end_a_waiting_run("blocked call", Some(20.0), "timed_out"),
        end_a_waiting_run("blocked answer", Some(20.0), "timed_out"),
    );
}

/// Without a deadline, stop the run once its relay waits.
async fn end_a_waiting_run(case: &str, deadline: Option<f64>, expected: &str) {
    let hold = || json!({"wait_for_file":"never", "timeout_ms":PATIENCE_MS});
    let used = |id: &str| {
        json!({"send":{"type":"assistant","message":{"content":[
            {"type":"tool_use","id":id,"name":"mcp__app__ping","input":{}}]}}})
    };
    let mut fake = Fake::new(released());
    let mut claude = vec![init(&fake, &[]), used("toolu_1"), used("toolu_2")];
    let mut app = serving();
    match case {
        // The tool list never comes.
        "handshake" => {
            app.truncate(4);
            app.push(json!({"touch":"waiting"}));
        }
        // The server can still take one line. Another call fills its pipe.
        "blocked call" => {
            let large = |control, tool_use| {
                let mut call = call(control, tool_use, "ping");
                call["send"]["request"]["message"]["params"]["arguments"] =
                    json!({"text":"x".repeat(1 << 20)});
                call
            };
            claude.extend([
                large("c1", "toolu_1"),
                large("c2", "toolu_2"),
                // The refusal shows that the core has read both calls.
                call("c3", "toolu_3", "ping"),
                answer("c3", json!({"id":"c3", "error":{"code":-32602}})),
                json!({"touch":"waiting"}),
            ]);
            app.push(json!({"stop_reading":true}));
        }
        // Claude does not read the answer to its call.
        _ => {
            claude.extend([json!({"stop_reading":true}), call("c1", "toolu_1", "ping")]);
            app.extend([
                json!({"expect":{"method":"tools/call"}, "capture":{"rpc":"/id"}}),
                json!({"send":{"jsonrpc":"2.0", "id":{"$var":"rpc"}, "result":{
                    "content":[{"type":"text","text":"x".repeat(1 << 20)}]}}}),
                json!({"touch":"waiting"}),
            ]);
        }
    }
    claude.push(hold());
    app.splice(0..0, [json!({"write_pid":"server.pid"})]);
    app.push(hold());
    update(&fake, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.extend(claude);
    });
    rewrite(&fake, "server.json", |scenario| {
        scenario["session"]["script"] = app.into();
    });
    if let Some(deadline) = deadline {
        fake.request["deadline_seconds"] = json!(deadline);
    }
    let waiting = fake.directory.join("waiting");
    let reached = waiting.clone();
    let ended = fake.run_with(|stop| async move {
        if deadline.is_some() {
            return;
        }
        while !reached.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stop.request(process::StopReason::Cancel);
    });
    // Both processes would hold on for a minute.
    let ended = tokio::time::timeout(PATIENCE * 3 / 4, ended).await;
    let (result, _) = ended.unwrap_or_else(|_| panic!("{case} outlived its run"));
    assert!(waiting.exists(), "{case} ended before the relay waited");
    assert_eq!(result["status"], expected, "{case}: {result}");
    assert!(!recorded_process_alive(&fake.directory.join("server.pid")), "{case}");
    let calls = fake.app_methods();
    let calls = calls.iter().filter(|method| *method == "tools/call");
    assert!(calls.count() < 2, "{case}: the second call was not blocked");
}

const KILLED_CORE: &str = "AGENT_SUBPROCESS_TEST_KILLED_CORE";

#[tokio::test]
async fn app_tools_core_kill_leaves_only_the_documented_residual() {
    if let Some(fixture) = std::env::var_os(KILLED_CORE) {
        let fake = calling(stubborn());
        let started = async {
            for name in ["server.pid", "descendant.pid", "claude.pid"] {
                pid(fake.directory.join(name)).await;
            }
            let pending = PathBuf::from(&fixture).with_extension("part");
            fs::write(&pending, json!(fake.directory).to_string()).unwrap();
            fs::rename(pending, fixture).unwrap();
        };
        tokio::join!(fake.run(), started);
        return;
    }
    let root = TemporaryDirectory::for_test();
    let fixture = root.path().join("fixture");
    let mut core = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "providers::claude_session::app_tools::tests::app_tools_core_kill_leaves_only_the_documented_residual"])
        .env(KILLED_CORE, &fixture)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let by = Instant::now() + PATIENCE;
    while !fixture.exists() {
        assert!(Instant::now() < by, "the fixture did not start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let directory: PathBuf = serde_json::from_slice(&fs::read(&fixture).unwrap()).unwrap();
    let server = pid(directory.join("server.pid")).await;
    let descendant = pid(directory.join("descendant.pid")).await;
    let claude = pid(directory.join("claude.pid")).await;
    core.kill().unwrap();
    core.wait().unwrap();
    // A Windows job closes with the core and ends the whole tree. Linux kills
    // the direct child. macOS has no equivalent, and nothing reaches a
    // descendant on either of the two.
    let by = Instant::now() + PATIENCE;
    let gone: &[i32] = if cfg!(windows) {
        &[server, descendant, claude]
    } else if cfg!(target_os = "linux") {
        &[server]
    } else {
        &[]
    };
    while gone.iter().any(|pid| alive(*pid)) {
        assert!(Instant::now() < by, "a process outlived the core");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(alive(descendant), cfg!(unix));
    assert_eq!(alive(server), cfg!(target_os = "macos"));
    // The fixture's processes write into the directory until they are gone.
    for pid in [server, descendant, claude] {
        // SAFETY: each process belongs to this test's fixture.
        #[cfg(unix)]
        unsafe {
            libc::kill(pid, libc::SIGKILL)
        };
        while alive(pid) {
            assert!(Instant::now() < by, "a fixture process survived");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn app_tools_revoked_writer_drains_only_control_bytes_through_eof() {
    use tokio::io::AsyncReadExt;
    let (pipe, mut witness) = tokio::io::duplex(16);
    let hold = Arc::new(transport::ApprovalHold::default());
    let mut writer = transport::TEST_PROMPT_HOLD
        .scope(Arc::clone(&hold), async {
            transport::Writer::new(pipe, CONTROL_QUEUE, "Claude", "claude-approval-write")
        })
        .await;
    let gate = Arc::new(transport::PromptGate::new(None));
    // Use a pipe with a live writer so stdout reaches Drained instead of EOF.
    let (_provider, from_provider) = tokio::io::duplex(16);
    let mut stdout = transport::Reader::<_, Value>::new(BufReader::new(from_provider));
    let frame = codec::control("init", "initialize");
    let expected = transport::encode(frame.clone()).unwrap();
    let mut transcript = vec![0; expected.len()];
    writer.send(frame).unwrap();
    witness.read_exact(&mut transcript).await.unwrap();
    gate.attest(transport::Attestation::Verified, None);
    gate.set_deadline(Instant::now() + PATIENCE);
    poll_fn(|cx| {
        assert!(gate.poll_stdout(&mut stdout, cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let (cancel, stop) = process::stop_channel();
    let mut receipt = writer
        .guarded_prompt_with(
            codec::user(PROMPT.to_owned(), None, ID),
            gate,
            move |write| stop.with_reason(|stop| stop.is_none().then(write)),
        )
        .unwrap();
    hold.entered.notified().await;
    cancel.request(process::StopReason::Cancel);
    hold.resume.notify_one();
    assert!(!poll_fn(|cx| receipt.started(cx)).await);
    let (finished, read) = tokio::join!(writer.finish(), witness.read_to_end(&mut transcript));
    assert!(finished.is_ok());
    assert_eq!(read.unwrap(), 0);
    assert_eq!(transcript, expected);
    drop(receipt);
}

#[test]
fn unqualified_platforms_are_refused_for_runs_and_sessions() {
    use platform::Platform::{Darwin, Linux, Win32};
    for (platform, machine) in [(Darwin, "x64"), (Linux, "arm64"), (Win32, "arm64")] {
        for (route, message) in [
            (
                Route::Run,
                "Claude app_tools is pending live qualification on this worker platform.",
            ),
            (
                Route::Session,
                "Claude app_tools sessions are pending live qualification on this worker platform.",
            ),
        ] {
            let base = Needs { route, ..BASE_RUN };
            let named = Needs { named: true, ..base };
            let prompt = Needs { system_prompt: true, ..base };
            for (needs, message) in [
                (base, message),
                (named, "Claude app_tools_multi_server is pending live qualification on this worker platform."),
                (prompt, "Claude app_tools_system_prompt is pending live qualification on this worker platform."),
            ] {
                let failure = minimum(Provider::Claude, platform, machine, needs).unwrap_err();
                assert_eq!(failure.code, "unsupported_setting");
                assert_eq!(failure.message, message);
            }
        }
    }
    for (platform, machine) in [(Darwin, "arm64"), (Linux, "x64"), (Win32, "x64")] {
        for route in [Route::Run, Route::Session] {
            let needs = Needs { route, ..BASE_RUN };
            assert!(minimum(Provider::Claude, platform, machine, needs).is_ok());
        }
    }
}

/// Each part needs its own row, and the newest minimum of all needed rows applies.
#[test]
fn each_part_of_a_route_opens_only_with_its_own_evidence() {
    use platform::Platform::{Darwin, Linux, Win32};
    let evidence: Value =
        serde_json::from_str(include_str!("../../../../../../../protocol/run-evidence.json")).unwrap();
    for (platform, machine) in [(Darwin, "arm64"), (Linux, "x64"), (Win32, "x64")] {
        let recorded = |registry: &str| -> Option<[u32; 3]> {
            let rows = evidence[registry].as_array().unwrap();
            let row = rows
                .iter()
                .find(|row| row["os"] == platform.name() && row["arch"] == machine)?;
            let version = row["minimum"].as_str().unwrap().split('.');
            let numbers: Vec<u32> = version.map(|part| part.parse().unwrap()).collect();
            Some(numbers.try_into().unwrap())
        };
        for (route, base, multi_server, prompt) in [
            (
                Route::Run,
                "app_tools_routes",
                "app_tools_multi_server_routes",
                "app_tools_system_prompt_routes",
            ),
            (
                Route::Session,
                "app_tools_session_routes",
                "app_tools_multi_server_session_routes",
                "app_tools_system_prompt_session_routes",
            ),
        ] {
            for (named, system_prompt) in [(true, false), (false, true), (true, true)] {
                let needed = [(true, base), (named, multi_server), (system_prompt, prompt)];
                let expected = needed
                    .into_iter()
                    .filter(|(needed, _)| *needed)
                    .map(|(_, registry)| recorded(registry))
                    .collect::<Option<Vec<_>>>()
                    .and_then(|versions| versions.into_iter().max());
                let needs = Needs { route, named, system_prompt };
                let actual = minimum(Provider::Claude, platform, machine, needs).ok();
                assert_eq!(actual, expected, "{base} {machine} {named} {system_prompt}");
            }
        }
    }
}

#[tokio::test]
async fn app_tools_run_fails_a_refused_command() {
    let mut script = released();
    for step in &mut script {
        if step["expect"]["message"]["content"] == PROMPT {
            step["expect"]["message"]["content"] = json!("/compact");
        }
    }
    let mut fake = Fake::new(script);
    fake.request["prompt"] = json!("/compact");
    let refused = json!({"send":{"$template":"claude.command_refused", "session_id":ID}});
    let mut ended = result();
    ended["send"]["num_turns"] = json!(0);
    ended["send"]["result"] = json!("/compact isn't available in this environment.");
    play(&fake, [init(&fake, &[]), refused, ended]);
    let (finished, events) = fake.run().await;
    assert_eq!(finished["error"]["code"], "invalid_request", "{finished}");
    assert!(finished["text"].is_null(), "{finished}");
    assert!(
        events.iter().all(|event| !matches!(event["kind"].as_str(), Some("answer_snapshot" | "answer_delta"))),
        "{events:?}"
    );
}
