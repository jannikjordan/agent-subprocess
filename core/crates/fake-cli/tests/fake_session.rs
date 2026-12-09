//! Drive the fake CLI's interactive session modes the way the core will:
//! Claude stream-json and the Codex App Server, both line by line.

mod common;

use common::{errors, private_directory, registry, validator};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

const FAKE: &str = env!("CARGO_BIN_EXE_fake-cli");
const CLAUDE_ARGS: [&str; 6] = [
    "--print",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
];
const CODEX_ARGS: [&str; 3] = ["app-server", "--listen", "stdio://"];
const READ_LIMIT: Duration = Duration::from_secs(10);

/// A running fake with its stdout read line by line on a thread.
struct Conversation {
    directory: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Value>,
}

impl Conversation {
    /// Start the fake on a scenario, after checking the scenario against its schema.
    fn start(scenario: Value, args: &[&str]) -> Self {
        let registry = registry();
        let problems = errors(
            &validator(&registry, "fake-cli-scenario.schema.json"),
            &scenario,
        );
        assert!(problems.is_empty(), "{}", problems.join("\n"));
        let directory = private_directory();
        let path = directory.join("scenario.json");
        fs::write(&path, scenario.to_string()).unwrap();
        let mut command = Command::new(FAKE);
        command
            .arg(&path)
            .args(args)
            .current_dir(&directory)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(root) = std::env::var_os("SYSTEMROOT") {
            command.env("SYSTEMROOT", root);
        }
        let mut child = command.spawn().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = sender.send(serde_json::from_str(&line).unwrap());
            }
        });
        let stdin = child.stdin.take();
        Self {
            directory,
            child,
            stdin,
            lines,
        }
    }

    fn send(&mut self, frame: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{frame}").unwrap();
        stdin.flush().unwrap();
    }

    fn read(&self) -> Value {
        self.lines.recv_timeout(READ_LIMIT).expect("a frame")
    }

    /// Read until a frame whose `field` equals `value`, returning all read.
    fn read_until(&self, pointer: &str, value: Value) -> Vec<Value> {
        let mut frames = vec![self.read()];
        while frames.last().unwrap().pointer(pointer) != Some(&value) {
            frames.push(self.read());
        }
        frames
    }

    /// Assert that nothing is written for a while.
    fn quiet(&self) {
        let early = self.lines.recv_timeout(Duration::from_millis(300));
        assert!(early.is_err(), "unexpected frame {early:?}");
    }

    /// Close stdin and return the exit code and the observations.
    fn finish(mut self) -> (i32, Vec<Value>) {
        drop(self.stdin.take());
        let code = self.child.wait().unwrap().code().unwrap_or(-1);
        let observations = fs::read_to_string(self.directory.join("observations.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (code, observations)
    }

    /// The working directory the fake reported at launch, which its `cwd`
    /// default holds. Call it after the first frame, when the record exists.
    fn cwd(&self) -> String {
        let launch = fs::read_to_string(self.directory.join("observations.jsonl")).unwrap();
        let launch: Value = serde_json::from_str(launch.lines().next().unwrap()).unwrap();
        launch["cwd"].as_str().unwrap().to_owned()
    }
}

impl Drop for Conversation {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn received(observations: &[Value]) -> Vec<&Value> {
    observations
        .iter()
        .filter_map(|entry| entry.get("received"))
        .collect()
}

fn user(text: &str) -> Value {
    json!({ "type": "user", "message": { "role": "user", "content": text } })
}

fn control(id: &str, subtype: &str) -> Value {
    json!({ "type": "control_request", "request_id": id, "request": { "subtype": subtype } })
}

fn claude_handshake() -> Vec<Value> {
    vec![
        json!({ "expect": { "type": "control_request", "request": { "subtype": "initialize" } },
                "capture": { "request_id": "/request_id" } }),
        json!({ "send": { "$template": "claude.initialize_response" } }),
    ]
}

fn claude_session(script: Vec<Value>, vars: Value) -> Value {
    let script: Vec<Value> = claude_handshake().into_iter().chain(script).collect();
    json!({ "session": {
        "select_argv": { "contains": ["--permission-prompts"] },
        "vars": vars, "script": script,
    } })
}

fn start_claude(script: Vec<Value>, vars: Value) -> Conversation {
    let mut args = CLAUDE_ARGS.to_vec();
    args.extend(["--permission-prompts", "host"]);
    let mut conversation = Conversation::start(claude_session(script, vars), &args);
    conversation.send(control("init-1", "initialize"));
    conversation
}

#[test]
fn claude_session_runs_turns_and_reports_init_only_after_a_user_frame() {
    let turn = |text: &str| {
        vec![
            json!({ "expect": { "type": "user" } }),
            json!({ "sleep_ms": 20 }),
            json!({ "send": { "$template": "claude.system_init" } }),
            json!({ "send": { "$template": "claude.stream_event", "event": { "delta": { "text": text } } } }),
            json!({ "send": { "$template": "claude.assistant" } }),
            json!({ "send": { "$template": "claude.result", "result": text } }),
        ]
    };
    let script = [turn("one"), turn("two")].concat();
    let mut conversation = start_claude(script, json!({ "permission_mode": "plan" }));
    let ready = conversation.read();
    assert_eq!(ready["response"]["request_id"], "init-1");
    assert_eq!(
        ready["response"]["response"]["current_permission_mode"],
        "plan"
    );
    conversation.quiet();
    for text in ["one", "two"] {
        conversation.send(user(text));
        let frames = conversation.read_until("/type", json!("result"));
        let kinds: Vec<&Value> = frames.iter().map(|frame| &frame["type"]).collect();
        assert_eq!(kinds, ["system", "stream_event", "assistant", "result"]);
        assert_eq!(frames[0]["permissionMode"], "plan");
        assert_eq!(frames[0]["cwd"], conversation.cwd());
        assert_eq!(frames[1]["event"]["delta"]["text"], text);
        assert_eq!(frames[3]["result"], text);
    }
    let (code, observations) = conversation.finish();
    assert_eq!(code, 0);
    let frames = received(&observations);
    assert_eq!(frames.len(), 3, "{observations:?}");
    assert_eq!(*frames[2], user("two"));
    assert!(observations.iter().any(|entry| entry["stdin_eof"] == true));
}

#[test]
fn claude_initialize_can_omit_the_permission_mode() {
    let mut conversation = Conversation::start(
        json!({ "session": { "script": [
            { "expect": { "request": { "subtype": "initialize" } }, "capture": { "request_id": "/request_id" } },
            { "send": { "$template": "claude.initialize_response",
                        "response": { "response": { "current_permission_mode": null } } } },
        ] } }),
        &CLAUDE_ARGS,
    );
    conversation.send(control("a", "initialize"));
    let response = &conversation.read()["response"]["response"];
    assert!(response.get("current_permission_mode").is_none());
    assert_eq!(response["claude_code_version"], "2.1.340");
    assert_eq!(conversation.finish().0, 0);
}

#[test]
fn claude_approvals_carry_the_recorded_request_keys() {
    let reply = |id: &str| {
        json!({ "expect": { "type": "control_response", "response": { "request_id": id } },
                "capture": { (id): "/response/response" } })
    };
    let script = vec![
        json!({ "expect": { "type": "user" } }),
        json!({ "send": { "$template": "claude.system_init" } }),
        json!({ "send": { "$template": "claude.can_use_tool" } }),
        reply("fake-approval-1"),
        json!({ "send": { "$template": "claude.ask_user_question", "request_id": "ask" } }),
        reply("ask"),
        json!({ "send": { "$template": "claude.exit_plan_mode", "request_id": "plan" } }),
        json!({ "send": { "$template": "claude.control_cancel_request", "request_id": "plan" } }),
        json!({ "send": { "$template": "claude.tool_result" } }),
        json!({ "send": { "$template": "claude.result" } }),
    ];
    let mut conversation = start_claude(script, json!({}));
    conversation.read();
    conversation.send(user("write"));
    let write = &conversation.read_until("/type", json!("control_request"))[1];
    let mut keys: Vec<&String> = write["request"].as_object().unwrap().keys().collect();
    keys.sort();
    let recorded = [
        "description",
        "display_name",
        "input",
        "permission_suggestions",
        "subtype",
        "tool_name",
        "tool_use_id",
    ];
    assert_eq!(keys, recorded);
    assert_eq!(
        write["request"]["input"]["file_path"],
        format!("{}/notes.txt", conversation.cwd())
    );
    let allow = |id: &str| {
        json!({ "type": "control_response", "response": {
            "subtype": "success", "request_id": id, "response": { "behavior": "allow" } } })
    };
    conversation.send(allow("fake-approval-1"));
    let question = conversation.read();
    assert_eq!(question["request"]["tool_name"], "AskUserQuestion");
    assert_eq!(
        question["request"]["input"]["questions"][0]["options"][1]["label"],
        "Blue"
    );
    conversation.send(allow("ask"));
    let plan = conversation.read();
    assert_eq!(plan["request"]["tool_name"], "ExitPlanMode");
    assert_eq!(plan["request"]["requires_user_interaction"], true);
    assert!(plan["request"].get("permission_suggestions").is_none());
    assert_eq!(conversation.read()["type"], "control_cancel_request");
    let rest = conversation.read_until("/type", json!("result"));
    assert_eq!(
        rest[0]["message"]["content"][0]["tool_use_id"],
        "toolu_fake_1"
    );
    let (code, observations) = conversation.finish();
    assert_eq!(code, 0);
    let captured = observations
        .iter()
        .filter(|entry| entry.get("captured").is_some());
    assert_eq!(captured.count(), 3);
}

#[test]
fn claude_interrupt_ends_the_turn_and_a_mid_turn_frame_stays_queued() {
    let script = vec![
        json!({ "expect": { "type": "user", "message": { "content": "long" } } }),
        json!({ "send": { "$template": "claude.system_init" } }),
        json!({ "expect": { "request": { "subtype": "interrupt" } }, "capture": { "request_id": "/request_id" } }),
        json!({ "send": { "$template": "claude.control_success" } }),
        json!({ "send": { "$template": "claude.result_interrupted" } }),
        json!({ "expect": { "type": "user", "message": { "content": "next" } } }),
        json!({ "send": { "$template": "claude.result", "result": "MIDTURN" } }),
    ];
    let mut conversation = start_claude(script, json!({}));
    conversation.read();
    conversation.send(user("long"));
    conversation.read();
    conversation.send(user("next"));
    conversation.quiet();
    conversation.send(control("stop", "interrupt"));
    assert_eq!(conversation.read()["response"]["request_id"], "stop");
    let ended = conversation.read();
    assert_eq!(ended["subtype"], "error_during_execution");
    assert_eq!(ended["terminal_reason"], "aborted_tools");
    assert_eq!(conversation.read()["result"], "MIDTURN");
    assert_eq!(conversation.finish().0, 0);
}

#[test]
fn claude_rename_reports_the_title_without_a_model_turn() {
    let script = vec![
        json!({ "expect": { "type": "user", "message": { "content": "/rename Fake title" } } }),
        json!({ "send": { "$template": "claude.session_title_changed" } }),
        json!({ "send": { "$template": "claude.system_status" } }),
        json!({ "send": { "$template": "claude.assistant", "message": { "model": "<synthetic>" } } }),
        json!({ "send": { "$template": "claude.result_renamed" } }),
    ];
    let mut conversation = start_claude(script, json!({ "title": "Fake title" }));
    conversation.read();
    conversation.send(user("/rename Fake title"));
    let frames = conversation.read_until("/type", json!("result"));
    assert_eq!(frames[0]["subtype"], "session_title_changed");
    assert_eq!(frames[0]["title"], "Fake title");
    assert_eq!(frames[1]["subtype"], "status");
    assert_eq!(frames[2]["message"]["model"], "<synthetic>");
    assert_eq!(frames[3]["num_turns"], 0);
    assert_eq!(frames[3]["result"], "Session renamed to: Fake title");
    assert_eq!(conversation.finish().0, 0);
}

#[test]
fn claude_agents_lists_live_sessions_and_probes_keep_their_sections() {
    let agent = json!([{ "sessionId": "00000000-0000-4000-8000-00000000c1a0", "pid": 7, "cwd": "/w",
                         "kind": "print", "name": "n", "startedAt": 1, "status": "running" }]);
    let scenario = json!({
        "agents": { "result": agent, "expect_argv": { "equals": ["agents", "--json"] } },
        "usage": { "result": { "five_hour": null } },
        "session": { "select_argv": { "contains": ["--permission-prompts"] }, "script": [] },
    });
    let conversation = Conversation::start(scenario.clone(), &["agents", "--json"]);
    assert_eq!(conversation.read(), agent);
    assert_eq!(conversation.finish().0, 0);
    // Without --permission-prompts the stream-json invocation is the usage probe.
    let mut probe = Conversation::start(scenario, &CLAUDE_ARGS);
    probe.send(control("i", "initialize"));
    assert_eq!(probe.read()["response"]["subtype"], "success");
    probe.send(json!({ "type": "control_request", "request_id": "u",
                       "request": { "subtype": "get_usage", "skip_behaviors": true } }));
    assert_eq!(
        probe.read()["response"]["response"],
        json!({ "five_hour": null })
    );
    let (code, observations) = probe.finish();
    assert_eq!((code, &observations[0]["kind"]), (0, &json!("usage")));
}

fn rpc(id: u64, method: &str, params: Value) -> Value {
    json!({ "id": id, "method": method, "params": params })
}

fn codex_handshake(after: Vec<Value>) -> Value {
    let mut script = vec![
        json!({ "expect": { "method": "initialize" }, "capture": { "rpc_id": "/id" } }),
        json!({ "send": { "$template": "codex.initialize_response" } }),
        json!({ "expect": { "method": "initialized" } }),
    ];
    script.extend(after);
    json!({ "session": { "script": script } })
}

fn start_codex(after: Vec<Value>) -> Conversation {
    let mut conversation = Conversation::start(codex_handshake(after), &CODEX_ARGS);
    conversation.send(rpc(
        0,
        "initialize",
        json!({ "clientInfo": { "name": "t", "version": "0" } }),
    ));
    assert_eq!(
        conversation.read()["result"]["userAgent"],
        "fake-codex/0.175.0"
    );
    conversation.send(json!({ "method": "initialized" }));
    conversation
}

fn answer(method: &str, template: &str) -> [Value; 2] {
    [
        json!({ "expect": { "method": method }, "capture": { "rpc_id": "/id" } }),
        json!({ "send": { "$template": template } }),
    ]
}

#[test]
fn codex_session_runs_a_turn_with_a_command_approval() {
    let script = [
        answer("thread/start", "codex.thread_response").to_vec(),
        answer("thread/name/set", "codex.result").to_vec(),
        vec![json!({ "send": { "$template": "codex.thread_name_updated" } })],
        answer("turn/start", "codex.turn_response").to_vec(),
        vec![
            json!({ "send": { "$template": "codex.turn_started" } }),
            json!({ "send": { "$template": "codex.agent_message_delta" }, "repeat": 3 }),
            json!({ "send": { "$template": "codex.command_approval", "id": 5 } }),
            json!({ "expect": { "id": 5, "result": { "decision": "decline" } } }),
            json!({ "send": { "$template": "codex.server_request_resolved", "params": { "requestId": 5 } } }),
        ],
        answer("turn/interrupt", "codex.result").to_vec(),
        vec![json!({ "send": { "$template": "codex.turn_completed",
                               "params": { "turn": { "status": "interrupted" } } } })],
    ]
    .concat();
    let mut conversation = start_codex(script);
    let cwd = conversation.cwd();
    conversation.send(rpc(
        1,
        "thread/start",
        json!({ "cwd": cwd, "sandbox": "workspace-write" }),
    ));
    let started = conversation.read();
    assert_eq!(started["id"], 1);
    for (key, value) in [
        ("approvalPolicy", "on-request"),
        ("approvalsReviewer", "user"),
    ] {
        assert_eq!(started["result"][key], value);
    }
    assert_eq!(started["result"]["thread"]["cwd"], cwd);
    assert_eq!(started["result"]["thread"]["source"], "vscode");
    conversation.send(rpc(
        2,
        "thread/name/set",
        json!({ "name": "Synthetic title" }),
    ));
    assert_eq!(conversation.read(), json!({ "id": 2, "result": {} }));
    assert_eq!(
        conversation.read()["params"]["threadName"],
        "Synthetic title"
    );
    conversation.send(rpc(3, "turn/start", json!({ "input": [] })));
    assert_eq!(
        conversation.read()["result"]["turn"]["status"],
        "inProgress"
    );
    let frames = conversation.read_until("/method", json!("item/commandExecution/requestApproval"));
    assert_eq!(frames.len(), 5);
    let request = &frames[4]["params"];
    assert_eq!(request["environmentId"], "local");
    assert!(request["proposedExecpolicyAmendment"].is_array());
    conversation.send(json!({ "id": 5, "result": { "decision": "decline" } }));
    assert_eq!(conversation.read()["params"]["requestId"], 5);
    conversation.send(rpc(4, "turn/interrupt", json!({})));
    assert_eq!(conversation.read()["id"], 4);
    assert_eq!(
        conversation.read()["params"]["turn"]["status"],
        "interrupted"
    );
    let (code, observations) = conversation.finish();
    assert_eq!(code, 0);
    assert_eq!(received(&observations).len(), 7);
}

#[test]
fn codex_file_change_items_carry_timestamps_and_the_approval_waits() {
    let script = vec![
        json!({ "send": { "$template": "codex.file_change_started" } }),
        json!({ "send": { "$template": "codex.file_change_approval" } }),
        json!({ "expect": { "id": 0, "result": { "decision": "accept" } } }),
        json!({ "send": { "$template": "codex.file_change_completed" } }),
        json!({ "send": { "$template": "codex.turn_completed" } }),
    ];
    let mut conversation = start_codex(script);
    let started = conversation.read();
    assert_eq!(
        started["params"]["item"]["changes"][0]["kind"]["type"],
        "add"
    );
    assert!(started["params"]["item"]["startedAtMs"].is_u64());
    let approval = conversation.read();
    assert_eq!(approval["params"]["grantRoot"], Value::Null);
    conversation.quiet();
    conversation.send(json!({ "id": 0, "result": { "decision": "accept" } }));
    assert!(conversation.read()["params"]["item"]["completedAtMs"].is_u64());
    assert_eq!(conversation.read()["params"]["turn"]["status"], "completed");
    assert_eq!(conversation.finish().0, 0);
}

#[test]
fn codex_records_requests_and_refuses_any_it_never_expected() {
    let refused = || answer("thread/resume", "codex.writer_lock_error").to_vec();
    let mut conversation = start_codex(refused());
    conversation.send(rpc(1, "thread/resume", json!({ "threadId": "t" })));
    let error = conversation.read()["error"].clone();
    assert_eq!(error["code"], -32600);
    assert_eq!(
        error["message"],
        "thread 00000000-0000-7000-8000-00000000c0de already has an active writer"
    );
    let (code, observations) = conversation.finish();
    assert_eq!(code, 0);
    let methods: Vec<&Value> = received(&observations)
        .iter()
        .map(|frame| &frame["method"])
        .collect();
    assert_eq!(methods, ["initialize", "initialized", "thread/resume"]);
    // A turn/start after the refusal is recorded and fails the run.
    let mut conversation = start_codex(refused());
    conversation.send(rpc(1, "thread/resume", json!({})));
    conversation.read();
    conversation.send(rpc(2, "turn/start", json!({})));
    let (code, observations) = conversation.finish();
    assert_eq!(code, 99);
    assert!(
        observations
            .iter()
            .any(|entry| entry["received"]["method"] == "turn/start")
    );
    assert!(
        observations
            .iter()
            .any(|entry| entry.get("assertion_failed").is_some())
    );
}

#[test]
fn a_provider_that_stops_reading_blocks_its_writer() {
    let mut conversation = Conversation::start(
        json!({ "session": { "script": [
            { "expect": { "type": "user" } },
            { "stop_reading": true },
            { "send": { "$template": "claude.system_init" } },
            { "wait_for_file": "release", "timeout_ms": 30000 },
            { "exit": 0 },
        ] } }),
        &CLAUDE_ARGS,
    );
    conversation.send(user("first"));
    conversation.read();
    let mut stdin = conversation.stdin.take().unwrap();
    let (sender, written) = mpsc::channel();
    thread::spawn(move || {
        // Far more than any pipe buffer; one more line may still be read.
        let line = format!("{}\n", user(&"x".repeat(1024)));
        let complete = (0..4096).all(|_| stdin.write_all(line.as_bytes()).is_ok());
        let _ = sender.send(complete);
    });
    assert!(
        written.recv_timeout(Duration::from_millis(500)).is_err(),
        "the writer was not blocked"
    );
    fs::write(conversation.directory.join("release"), "").unwrap();
    assert_eq!(written.recv_timeout(READ_LIMIT), Ok(false));
    let (code, observations) = conversation.finish();
    assert_eq!(code, 0);
    assert!(
        observations
            .iter()
            .any(|entry| entry["stopped_reading"] == true)
    );
    assert!(received(&observations).len() <= 2);
}

#[test]
fn a_provider_can_exit_during_draining_or_ask_for_approval_while_closing() {
    let mut exits = start_claude(
        vec![
            json!({ "expect": { "request": { "subtype": "interrupt" } } }),
            json!({ "exit": 7 }),
        ],
        json!({}),
    );
    exits.read();
    exits.send(control("drain", "interrupt"));
    assert!(
        exits.lines.recv_timeout(READ_LIMIT).is_err(),
        "no answer before the exit"
    );
    assert_eq!(exits.finish().0, 7);

    let script = vec![
        json!({ "expect": { "request": { "subtype": "interrupt" } }, "capture": { "request_id": "/request_id" } }),
        json!({ "send": { "$template": "claude.control_success" } }),
        json!({ "send": { "$template": "claude.can_use_tool" } }),
        json!({ "expect": { "response": { "request_id": "fake-approval-1",
                                          "response": { "behavior": "deny" } } } }),
        json!({ "expect_eof": true, "timeout_ms": 5000 }),
    ];
    let mut closing = start_claude(script, json!({}));
    closing.read();
    closing.send(control("drain", "interrupt"));
    closing.read();
    assert_eq!(closing.read()["request"]["subtype"], "can_use_tool");
    closing.send(json!({ "type": "control_response", "response": { "subtype": "success",
        "request_id": "fake-approval-1", "response": { "behavior": "deny", "message": "closing" } } }));
    assert_eq!(closing.finish().0, 0);
}

#[test]
fn script_mistakes_fail_with_an_assertion() {
    let unknown = start_claude(
        vec![json!({ "send": { "$template": "claude.nothing" } })],
        json!({}),
    );
    unknown.read();
    let (code, observations) = unknown.finish();
    assert_eq!(code, 99);
    let failure = observations
        .iter()
        .find_map(|entry| entry.get("assertion_failed"))
        .unwrap();
    assert!(
        failure.as_str().unwrap().contains("no template"),
        "{failure}"
    );

    let late = start_claude(
        vec![json!({ "expect": { "type": "user" }, "timeout_ms": 100 })],
        json!({}),
    );
    late.read();
    let (code, observations) = late.finish();
    assert_eq!(code, 99);
    assert!(
        observations
            .iter()
            .any(|entry| entry.get("assertion_failed").is_some())
    );
}

#[test]
fn the_schema_refuses_malformed_session_scripts() {
    let registry = registry();
    let validator = validator(&registry, "fake-cli-scenario.schema.json");
    let invalid = [
        json!({ "session": { "script": [{ "bogus": 1 }] } }),
        json!({ "session": { "script": [{ "expect": {}, "capture": { "id": "no-slash" } }] } }),
        json!({ "session": { "script": [{ "expect_eof": false }] } }),
        json!({ "session": { "script": [{ "send": {}, "timeout_ms": 1 }] } }),
        json!({ "session": { "vars": [] } }),
        json!({ "agents": { "exit_code": 0 } }),
    ];
    for instance in invalid {
        assert!(!validator.is_valid(&instance), "accepted {instance}");
    }
}
