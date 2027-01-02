//! Drive the fake CLI's interactive session modes the way the core will:
//! Claude stream-json and the Codex App Server, both line by line.

mod common;

use common::{errors, private_directory, registry, validator};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

const FAKE: &str = env!("CARGO_BIN_EXE_fake-cli");
const CLAUDE_ARGS: [&str; 8] = [
    "--print",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--permission-prompts",
    "host",
];
const CODEX_ARGS: [&str; 3] = ["app-server", "--listen", "stdio://"];
/// Budget for any single wait in these tests.
const LIMIT: Duration = Duration::from_secs(10);
const THREAD: &str = "00000000-0000-7000-8000-00000000c0de";
const TURN: &str = "00000000-0000-7000-8000-0000000000a1";
const TITLE: &str = "Synthetic title";

/// A running fake with its stdout read line by line on a thread.
struct Conversation {
    directory: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Value>,
}

impl Conversation {
    /// Start the fake on a scenario, after checking it against its schema.
    fn start(scenario: Value, args: &[&str]) -> Self {
        let registry = registry();
        let validator = validator(&registry, "fake-cli-scenario.schema.json");
        let problems = errors(&validator, &scenario);
        assert!(problems.is_empty(), "{}", problems.join("\n"));
        Self::spawn(&scenario, args, true)
    }

    /// Start the fake on any scenario; without `read`, stdout is closed at once.
    fn spawn(scenario: &Value, args: &[&str], read: bool) -> Self {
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
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        if read {
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    let _ = sender.send(serde_json::from_str(&line).unwrap());
                }
            });
        }
        let stdin = child.stdin.take();
        Self {
            directory,
            child,
            stdin,
            lines,
        }
    }

    fn send(&mut self, frame: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{frame}").unwrap();
        stdin.flush().unwrap();
    }

    /// Send several frames in one write.
    fn send_all(&mut self, frames: &[Value]) {
        let text: String = frames.iter().map(|frame| format!("{frame}\n")).collect();
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(text.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn read(&self) -> Value {
        self.lines.recv_timeout(LIMIT).expect("a frame")
    }

    fn read_many(&self, count: usize) -> Vec<Value> {
        (0..count).map(|_| self.read()).collect()
    }

    /// Assert that nothing is written for a while and stdout stays open.
    fn quiet(&self) {
        match self.lines.recv_timeout(Duration::from_millis(300)) {
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => panic!("stdout closed"),
            Ok(frame) => panic!("unexpected frame {frame}"),
        }
    }

    /// Wait for the fake to exit, with or without closing stdin first, and
    /// return its exit code and observations. A stuck fake fails the test.
    fn settle(mut self, close_stdin: bool) -> (i32, Vec<Value>) {
        if close_stdin {
            drop(self.stdin.take());
        }
        let started = Instant::now();
        let code = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status.code().unwrap_or(-1);
            }
            assert!(started.elapsed() < LIMIT, "the fake did not exit");
            thread::sleep(Duration::from_millis(10));
        };
        (code, self.observations())
    }

    fn finish(self) -> (i32, Vec<Value>) {
        self.settle(true)
    }

    /// Close stdin and require a completed script with exit code 0.
    fn finish_ok(self) -> Vec<Value> {
        let (code, observations) = self.finish();
        assert_eq!(code, 0, "{observations:?}");
        assert_completed(&observations, 0);
        observations
    }

    fn observations(&self) -> Vec<Value> {
        fs::read_to_string(self.directory.join("observations.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The working directory the fake reported at launch, which its `cwd`
    /// default holds. Call it after the first frame, when the record exists.
    fn cwd(&self) -> String {
        self.observations()[0]["cwd"].as_str().unwrap().to_owned()
    }
}

impl Drop for Conversation {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn assert_completed(observations: &[Value], code: i32) {
    let completed = observations
        .iter()
        .filter(|entry| entry["completed"] == true);
    let codes: Vec<&Value> = completed.map(|entry| &entry["exit_code"]).collect();
    assert_eq!(codes, [&json!(code)], "{observations:?}");
}

/// Require a failed assertion naming `cause`, and no completion record.
fn assert_failed((code, observations): (i32, Vec<Value>), cause: &str) {
    assert_eq!(code, 99, "{observations:?}");
    let failure = observations
        .iter()
        .find_map(|entry| entry["assertion_failed"].as_str())
        .unwrap_or_else(|| panic!("no failure in {observations:?}"));
    assert!(failure.contains(cause), "{failure}");
    assert!(
        observations
            .iter()
            .all(|entry| entry.get("completed").is_none())
    );
}

fn received(observations: &[Value]) -> Vec<&Value> {
    observations
        .iter()
        .filter_map(|entry| entry.get("received"))
        .collect()
}

fn template(name: &str) -> Value {
    json!({ "send": { "$template": name } })
}

fn expect(pattern: Value) -> Value {
    json!({ "expect": pattern })
}

fn exact(frame: Value) -> Value {
    json!({ "expect": frame, "exact": true })
}

fn user(text: &str) -> Value {
    json!({ "type": "user", "message": { "role": "user", "content": text } })
}

fn control(id: &str, subtype: &str) -> Value {
    json!({ "type": "control_request", "request_id": id, "request": { "subtype": subtype } })
}

fn claude_session(script: Vec<Value>, vars: Value) -> Value {
    let handshake = [
        json!({ "expect": { "type": "control_request", "request": { "subtype": "initialize" } },
                "capture": { "request_id": "/request_id" } }),
        template("claude.initialize_response"),
    ];
    let script: Vec<Value> = handshake.into_iter().chain(script).collect();
    json!({ "session": {
        "select_argv": { "contains": ["--permission-prompts"] },
        "vars": vars, "script": script,
    } })
}

/// Start a Claude session and complete the initialize handshake.
fn start_claude(script: Vec<Value>, vars: Value) -> Conversation {
    let mut conversation = Conversation::start(claude_session(script, vars), &CLAUDE_ARGS);
    conversation.send(&control("init-1", "initialize"));
    assert_eq!(conversation.read()["response"]["request_id"], "init-1");
    conversation
}

/// A turn opening: the user frame, a configurable pause, then `system/init`.
fn claude_turn(text: &str) -> Vec<Value> {
    vec![
        expect(json!({ "type": "user", "message": { "content": text } })),
        json!({ "sleep_ms": 20 }),
        template("claude.system_init"),
    ]
}

#[test]
fn claude_session_runs_turns_and_reports_init_only_after_a_user_frame() {
    let delta = json!({ "send": { "$template": "claude.stream_event",
                                  "event": { "delta": { "text": "one" } } } });
    let first = vec![
        delta,
        template("claude.assistant"),
        json!({ "send": { "$template": "claude.result", "result": "one" } }),
    ];
    let script = [
        claude_turn("one"),
        first,
        claude_turn("two"),
        vec![template("claude.system_status"), template("claude.result")],
    ]
    .concat();
    let mut conversation = Conversation::start(
        claude_session(script, json!({ "permission_mode": "plan" })),
        &CLAUDE_ARGS,
    );
    conversation.send(&control("init-1", "initialize"));
    let ready = conversation.read();
    assert_eq!(
        ready["response"]["response"]["current_permission_mode"],
        "plan"
    );
    conversation.quiet();
    conversation.send(&user("one"));
    let frames = conversation.read_many(4);
    let kinds: Vec<&Value> = frames.iter().map(|frame| &frame["type"]).collect();
    assert_eq!(kinds, ["system", "stream_event", "assistant", "result"]);
    assert_eq!(frames[0]["subtype"], "init");
    assert_eq!(frames[0]["permissionMode"], "plan");
    assert_eq!(frames[0]["cwd"], conversation.cwd());
    assert_eq!(frames[1]["event"]["delta"]["text"], "one");
    assert_eq!(frames[3]["result"], "one");
    conversation.send(&user("two"));
    let frames = conversation.read_many(3);
    let subtypes: Vec<&Value> = frames.iter().map(|frame| &frame["subtype"]).collect();
    assert_eq!(subtypes, ["init", "status", "success"]);
    assert_eq!(frames[1]["status"], "compacting");
    let observations = conversation.finish_ok();
    assert_eq!(received(&observations).len(), 3, "{observations:?}");
    assert!(observations.iter().any(|entry| entry["stdin_eof"] == true));
}

#[test]
fn claude_initialize_can_omit_the_permission_mode() {
    let mut conversation = Conversation::start(
        json!({ "session": { "script": [
            { "expect": { "request": { "subtype": "initialize" } },
              "capture": { "request_id": "/request_id" } },
            { "send": { "$template": "claude.initialize_response",
                        "response": { "response": { "current_permission_mode": null } } } },
        ] } }),
        &CLAUDE_ARGS,
    );
    conversation.send(&control("a", "initialize"));
    let response = &conversation.read()["response"]["response"];
    assert!(response.get("current_permission_mode").is_none());
    assert_eq!(response["claude_code_version"], "2.1.340");
    conversation.finish_ok();
}

fn claude_reply(id: &str, response: Value) -> Value {
    json!({ "type": "control_response",
            "response": { "subtype": "success", "request_id": id, "response": response } })
}

/// Each Claude approval request with the reply P7 requires and wrong
/// replies. `path` is the Write target: a `$concat` in the scenario, the
/// real path in the reply the test sends.
fn claude_approvals(path: &Value) -> Vec<(&'static str, Value, Vec<Value>)> {
    let write = json!({ "file_path": path, "content": "Synthetic content.\n" });
    let questions = json!([{ "header": "Color", "question": "Which color?", "multiSelect": false,
        "options": [{ "label": "Red", "description": "Warm" },
                    { "label": "Blue", "description": "Cool" }] }]);
    let answered = |answer: &str| {
        json!({ "behavior": "allow", "updatedInput": {
            "questions": questions, "answers": { "Which color?": answer } } })
    };
    let plan_exit = json!({ "behavior": "deny", "interrupt": true, "message":
        "The user approved the plan. This turn ends; work continues in a new turn in ask." });
    vec![
        (
            "claude.can_use_tool",
            json!({ "behavior": "allow", "updatedInput": write }),
            vec![
                json!({ "behavior": "allow" }),
                json!({ "behavior": "allow", "updatedInput": { "file_path": path, "content": "x" } }),
            ],
        ),
        (
            "claude.ask_user_question",
            answered("Blue"),
            vec![answered("Red"), json!({ "behavior": "allow" })],
        ),
        (
            "claude.exit_plan_mode",
            plan_exit,
            vec![json!({ "behavior": "allow", "updatedInput": {} })],
        ),
    ]
}

/// The request keys S1 recorded (C2, C10), the input the request must carry
/// and the frames that end the turn after the reply, per request template.
fn claude_request_shape(name: &str, cwd: &str) -> (&'static str, Value, Vec<Value>) {
    let finished = vec![template("claude.tool_result"), template("claude.result")];
    match name {
        "claude.can_use_tool" => (
            "description display_name input permission_suggestions subtype tool_name tool_use_id",
            json!({ "file_path": format!("{cwd}/notes.txt"), "content": "Synthetic content.\n" }),
            finished,
        ),
        "claude.ask_user_question" => (
            "description display_name input subtype tool_name tool_use_id",
            json!({ "questions": [{ "header": "Color", "question": "Which color?",
                "multiSelect": false, "options": [{ "label": "Red", "description": "Warm" },
                                                  { "label": "Blue", "description": "Cool" }] }] }),
            finished,
        ),
        _ => (
            "auto_mode_offered description display_name input requires_user_interaction subtype \
             tool_name tool_use_id",
            json!({ "plan": "1. Synthetic step.", "planFilePath": format!("{cwd}/plan.md") }),
            // C10: deny with interrupt ends the turn as aborted.
            vec![template("claude.result_interrupted")],
        ),
    }
}

#[test]
fn claude_approval_replies_must_be_exact() {
    let in_cwd = json!({ "$concat": [{ "$var": "cwd" }, "/notes.txt"] });
    let scripted = claude_approvals(&in_cwd);
    for (index, (name, expected, _)) in scripted.into_iter().enumerate() {
        let mut script = vec![
            expect(json!({ "type": "user" })),
            template("claude.system_init"),
            template(name),
            exact(claude_reply("fake-approval-1", expected)),
        ];
        script.extend(claude_request_shape(name, "").2);
        let attempt = |pick: &dyn Fn(Vec<Value>, Value) -> Value| {
            let mut conversation = start_claude(script.clone(), json!({}));
            conversation.send(&user("go"));
            assert_eq!(conversation.read()["subtype"], "init");
            let request = conversation.read();
            let cwd = conversation.cwd();
            let (keys, input, _) = claude_request_shape(name, &cwd);
            let mut actual: Vec<&String> = request["request"].as_object().unwrap().keys().collect();
            actual.sort_unstable();
            assert_eq!(actual, keys.split_whitespace().collect::<Vec<_>>());
            assert_eq!(request["request_id"], "fake-approval-1");
            assert_eq!(request["request"]["input"], input);
            let path = json!(format!("{cwd}/notes.txt"));
            let (_, good, bad) = claude_approvals(&path).swap_remove(index);
            conversation.send(&claude_reply("fake-approval-1", pick(bad, good)));
            conversation
        };
        let conversation = attempt(&|_, good| good);
        if name == "claude.exit_plan_mode" {
            let ended = conversation.read();
            assert_eq!(ended["subtype"], "error_during_execution");
            assert_eq!(ended["terminal_reason"], "aborted_tools");
        } else {
            let rest = conversation.read_many(2);
            assert!(rest[0]["tool_use_result"].is_object());
            assert!(rest[0]["tool_result_meta"].is_object());
            assert_eq!(rest[1]["subtype"], "success");
        }
        conversation.finish_ok();
        let wrong = claude_approvals(&json!("")).swap_remove(index).2.len();
        for choice in 0..wrong {
            let conversation = attempt(&|bad, _| bad[choice].clone());
            assert_failed(conversation.finish(), "expected a frame like");
        }
    }
}

#[test]
fn claude_withdrawn_approval_takes_no_reply() {
    let script = vec![
        expect(json!({ "type": "user" })),
        template("claude.system_init"),
        template("claude.can_use_tool"),
        template("claude.control_cancel_request"),
        template("claude.result_interrupted"),
    ];
    let mut conversation = start_claude(script.clone(), json!({}));
    conversation.send(&user("go"));
    let frames = conversation.read_many(4);
    assert_eq!(
        frames[2],
        json!({ "type": "control_cancel_request", "request_id": "fake-approval-1" })
    );
    conversation.finish_ok();
    // A reply to the withdrawn request is input the script never consumed.
    let mut late = start_claude(script, json!({}));
    late.send(&user("go"));
    late.read_many(4);
    late.send(&claude_reply(
        "fake-approval-1",
        json!({ "behavior": "deny", "message": "no" }),
    ));
    assert_failed(late.finish(), "unexpected frame");
}

#[test]
fn claude_interrupt_ends_the_turn_and_a_mid_turn_frame_stays_queued() {
    let user_frame = json!({ "type": "user" });
    let script = [
        claude_turn("long"),
        vec![
            json!({ "expect": { "request": { "subtype": "interrupt" } }, "defer": [user_frame],
                    "capture": { "request_id": "/request_id" } }),
            template("claude.control_success"),
            template("claude.result_interrupted"),
        ],
        claude_turn("next"),
        vec![json!({ "send": { "$template": "claude.result", "result": "MIDTURN" } })],
    ]
    .concat();
    let mut conversation = start_claude(script, json!({}));
    conversation.send(&user("long"));
    conversation.read();
    conversation.send(&user("next"));
    conversation.quiet();
    conversation.send(&control("stop", "interrupt"));
    assert_eq!(conversation.read()["response"]["request_id"], "stop");
    let ended = conversation.read();
    assert_eq!(ended["subtype"], "error_during_execution");
    assert_eq!(ended["terminal_reason"], "aborted_tools");
    assert_eq!(conversation.read()["subtype"], "init");
    assert_eq!(conversation.read()["result"], "MIDTURN");
    conversation.finish_ok();
}

#[test]
fn claude_rename_reports_the_title_without_a_model_turn() {
    let script = vec![
        expect(json!({ "type": "user", "message": { "content": "/rename Fake title" } })),
        template("claude.session_title_changed"),
        template("claude.system_init"),
        json!({ "send": { "$template": "claude.assistant",
                          "message": { "model": "<synthetic>" } } }),
        template("claude.result_renamed"),
    ];
    let mut conversation = start_claude(script, json!({ "title": "Fake title" }));
    conversation.send(&user("/rename Fake title"));
    let frames = conversation.read_many(4);
    assert_eq!(frames[0]["subtype"], "session_title_changed");
    assert_eq!(frames[0]["title"], "Fake title");
    assert_eq!(frames[1]["subtype"], "init");
    assert_eq!(frames[2]["message"]["model"], "<synthetic>");
    assert_eq!(frames[3]["num_turns"], 0);
    assert_eq!(frames[3]["duration_api_ms"], 0);
    assert_eq!(frames[3]["result"], "Session renamed to: Fake title");
    conversation.finish_ok();
}

#[test]
fn claude_agents_lists_live_sessions_and_probes_keep_their_sections() {
    let agent = json!([{ "sessionId": "00000000-0000-4000-8000-00000000c1a0", "pid": 7,
                         "cwd": "/w", "kind": "print", "name": "n", "startedAt": 1,
                         "status": "running" }]);
    let scenario = json!({
        "agents": { "result": agent, "expect_argv": { "equals": ["agents", "--json"] } },
        "usage": { "result": { "five_hour": null } },
        "session": { "select_argv": { "contains": ["--permission-prompts"] }, "script": [] },
    });
    let conversation = Conversation::start(scenario.clone(), &["agents", "--json"]);
    assert_eq!(conversation.read(), agent);
    assert_eq!(conversation.finish().0, 0);
    // Without --permission-prompts the stream-json invocation is the usage probe.
    let mut probe = Conversation::start(scenario, &CLAUDE_ARGS[..6]);
    probe.send(&control("i", "initialize"));
    assert_eq!(probe.read()["response"]["subtype"], "success");
    probe.send(&json!({ "type": "control_request", "request_id": "u",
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

fn codex_session(after: Vec<Value>) -> Value {
    let mut script = vec![
        json!({ "expect": { "method": "initialize" }, "capture": { "rpc_id": "/id" } }),
        template("codex.initialize_response"),
        exact(json!({ "method": "initialized" })),
    ];
    script.extend(after);
    json!({ "session": { "script": script } })
}

fn start_codex(after: Vec<Value>) -> Conversation {
    let mut conversation = Conversation::start(codex_session(after), &CODEX_ARGS);
    conversation.send(&rpc(
        0,
        "initialize",
        json!({ "clientInfo": { "name": "t", "version": "0" } }),
    ));
    let ready = conversation.read();
    assert_eq!(ready["result"]["platformFamily"], "unix");
    conversation.send(&json!({ "method": "initialized" }));
    conversation
}

/// Expect a request with these parameters and answer it with a template.
fn answer(method: &str, params: Value, template: &str) -> [Value; 2] {
    [
        json!({ "expect": { "method": method, "params": params }, "capture": { "rpc_id": "/id" } }),
        json!({ "send": { "$template": template } }),
    ]
}

fn attested_start() -> Value {
    json!({ "cwd": { "$var": "cwd" }, "sandbox": "workspace-write",
            "approvalPolicy": "on-request", "approvalsReviewer": "user" })
}

fn codex_turn_script() -> Vec<Value> {
    let thread = json!({ "$var": "thread_id" });
    [
        answer("thread/start", attested_start(), "codex.thread_response").to_vec(),
        answer(
            "thread/name/set",
            json!({ "threadId": thread, "name": TITLE }),
            "codex.result",
        )
        .to_vec(),
        vec![template("codex.thread_name_updated")],
        answer(
            "turn/start",
            json!({ "threadId": thread, "input": [{ "type": "text", "text": "go" }] }),
            "codex.turn_response",
        )
        .to_vec(),
        vec![
            template("codex.turn_started"),
            json!({ "send": { "$template": "codex.agent_message_delta" }, "repeat": 3 }),
            json!({ "send": { "$template": "codex.command_approval", "id": 5 } }),
            exact(json!({ "id": 5, "result": { "decision": "decline" } })),
            json!({ "send": { "$template": "codex.server_request_resolved",
                              "params": { "requestId": 5 } } }),
        ],
        answer(
            "turn/interrupt",
            json!({ "threadId": thread, "turnId": { "$var": "turn_id" } }),
            "codex.result",
        )
        .to_vec(),
        vec![json!({ "send": { "$template": "codex.turn_completed",
                               "params": { "turn": { "status": "interrupted" } } } })],
    ]
    .concat()
}

/// A complete `turn/start` text input (`UserInput` of 0.175.0).
fn text_input() -> Value {
    json!([{ "type": "text", "text": "go", "text_elements": [] }])
}

fn thread_start(cwd: &str) -> Value {
    rpc(
        1,
        "thread/start",
        json!({ "cwd": cwd, "sandbox": "workspace-write",
        "approvalPolicy": "on-request", "approvalsReviewer": "user", "model": "gpt-6-luna" }),
    )
}

#[test]
fn codex_session_runs_a_turn_with_a_command_approval() {
    let mut conversation = start_codex(codex_turn_script());
    let cwd = conversation.cwd();
    conversation.send(&thread_start(&cwd));
    let started = &conversation.read()["result"];
    assert_eq!(started["thread"]["id"], THREAD);
    assert_eq!(started["thread"]["cwd"], cwd);
    assert_eq!(started["sandbox"]["type"], "workspaceWrite");
    conversation.send(&rpc(
        2,
        "thread/name/set",
        json!({ "threadId": THREAD, "name": TITLE }),
    ));
    assert_eq!(conversation.read(), json!({ "id": 2, "result": {} }));
    assert_eq!(
        conversation.read()["params"],
        json!({ "threadId": THREAD, "threadName": TITLE })
    );
    let input = text_input();
    conversation.send(&rpc(
        3,
        "turn/start",
        json!({ "threadId": THREAD, "input": input }),
    ));
    assert_eq!(
        conversation.read()["result"]["turn"]["status"],
        "inProgress"
    );
    let frames = conversation.read_many(5);
    assert_eq!(frames[0]["method"], "turn/started");
    let request = &frames[4];
    assert_eq!(request["method"], "item/commandExecution/requestApproval");
    assert_eq!(request["params"]["kind"], "command");
    assert_eq!(request["params"]["environmentId"], "local");
    assert!(request["params"]["proposedExecpolicyAmendment"].is_array());
    conversation.send(&json!({ "id": 5, "result": { "decision": "decline" } }));
    assert_eq!(conversation.read()["params"]["requestId"], 5);
    conversation.send(&rpc(
        4,
        "turn/interrupt",
        json!({ "threadId": THREAD, "turnId": TURN }),
    ));
    assert_eq!(conversation.read()["id"], 4);
    assert_eq!(
        conversation.read()["params"]["turn"]["status"],
        "interrupted"
    );
    let observations = conversation.finish_ok();
    assert_eq!(received(&observations).len(), 7);
}

#[test]
fn codex_requests_out_of_order_or_incomplete_fail() {
    // turn/start before initialized, in one write: the wire order decides.
    let mut reversed = Conversation::start(codex_session(codex_turn_script()), &CODEX_ARGS);
    reversed.send(&rpc(0, "initialize", json!({})));
    reversed.read();
    let early = rpc(
        1,
        "turn/start",
        json!({ "threadId": THREAD, "input": text_input() }),
    );
    reversed.send_all(&[early, json!({ "method": "initialized" })]);
    assert_failed(reversed.finish(), "expected a frame like");
    let started = |cwd_name: bool| {
        let mut conversation = start_codex(codex_turn_script());
        let cwd = conversation.cwd();
        conversation.send(&thread_start(&cwd));
        conversation.read();
        let thread = if cwd_name { THREAD } else { "other" };
        conversation.send(&rpc(
            2,
            "thread/name/set",
            json!({ "threadId": thread, "name": TITLE }),
        ));
        conversation
    };
    // A request naming another thread.
    assert_failed(started(false).finish(), "expected a frame like");
    // A text input without its text fails before any approval.
    let mut textless = started(true);
    textless.read_many(2);
    let input = json!([{ "type": "text", "text_elements": [] }]);
    textless.send(&rpc(
        3,
        "turn/start",
        json!({ "threadId": THREAD, "input": input }),
    ));
    let next = textless.lines.recv_timeout(LIMIT);
    assert_eq!(
        next,
        Err(RecvTimeoutError::Disconnected),
        "no approval may follow"
    );
    assert_failed(textless.finish(), "expected a frame like");
    // A valid turn, then a decision with an extra grant.
    let mut extra = started(true);
    extra.read_many(2);
    extra.send(&rpc(
        3,
        "turn/start",
        json!({ "threadId": THREAD, "input": text_input() }),
    ));
    extra.read_many(6);
    extra.send(&json!({ "id": 5, "result": { "decision": "decline", "grant": true } }));
    assert_failed(extra.finish(), "expected a frame like");
}

#[test]
fn codex_resume_keeps_the_native_thread() {
    let thread = json!({ "threadId": { "$var": "thread_id" } });
    let mut conversation =
        start_codex(answer("thread/resume", thread, "codex.thread_resume_response").to_vec());
    conversation.send(&rpc(1, "thread/resume", json!({ "threadId": THREAD })));
    let resumed = &conversation.read()["result"];
    assert_eq!(resumed["thread"]["id"], THREAD);
    assert!(resumed.get("collaborationMode").is_some());
    conversation.finish_ok();
}

#[test]
fn codex_records_requests_and_refuses_a_turn_after_failed_attestation() {
    let locked = || answer("thread/resume", json!({}), "codex.writer_lock_error").to_vec();
    let mut conversation = start_codex(locked());
    conversation.send(&rpc(1, "thread/resume", json!({ "threadId": THREAD })));
    let error = &conversation.read()["error"];
    assert_eq!(error["code"], -32600);
    assert_eq!(
        error["message"],
        format!("thread {THREAD} already has an active writer")
    );
    let observations = conversation.finish_ok();
    let methods: Vec<&Value> = received(&observations)
        .iter()
        .map(|frame| &frame["method"])
        .collect();
    assert_eq!(methods, ["initialize", "initialized", "thread/resume"]);
    // A successful start whose policy does not match the request: the core
    // must close without a turn; a turn/start fails the run.
    let mismatch = || {
        vec![
            json!({ "expect": { "method": "thread/start" }, "capture": { "rpc_id": "/id" } }),
            json!({ "send": { "$template": "codex.thread_response",
                              "result": { "sandbox": { "type": "readOnly", "networkAccess": false,
                                  "writableRoots": null, "excludeTmpdirEnvVar": null,
                                  "excludeSlashTmp": null } } } }),
        ]
    };
    let mut refused = start_codex(mismatch());
    let cwd = refused.cwd();
    refused.send(&thread_start(&cwd));
    assert_eq!(
        refused.read()["result"]["sandbox"],
        json!({ "type": "readOnly", "networkAccess": false })
    );
    refused.finish_ok();
    let mut ignored = start_codex(mismatch());
    ignored.send(&thread_start(&cwd));
    ignored.read();
    ignored.send(&rpc(
        2,
        "turn/start",
        json!({ "threadId": THREAD, "input": [] }),
    ));
    let (code, observations) = ignored.finish();
    assert!(
        observations
            .iter()
            .any(|entry| entry["received"]["method"] == "turn/start")
    );
    assert_failed((code, observations), "unexpected frame");
}

#[test]
fn codex_file_change_items_carry_timestamps_and_the_approval_waits() {
    let script = vec![
        template("codex.file_change_started"),
        template("codex.file_change_approval"),
        exact(json!({ "id": 0, "result": { "decision": "accept" } })),
        template("codex.file_change_completed"),
        json!({ "send": { "$template": "codex.turn_completed" } }),
    ];
    let mut conversation = start_codex(script);
    let started = conversation.read()["params"].clone();
    assert_eq!(started["item"]["changes"][0]["kind"]["type"], "add");
    assert!(started["startedAtMs"].is_u64());
    assert!(
        started["item"]["startedAtMs"].is_u64(),
        "S1 X2 saw the item timestamps"
    );
    assert_eq!(conversation.read()["params"]["grantRoot"], Value::Null);
    conversation.quiet();
    conversation.send(&json!({ "id": 0, "result": { "decision": "accept" } }));
    let completed = conversation.read()["params"].clone();
    assert!(completed["completedAtMs"].is_u64());
    assert!(completed["item"]["startedAtMs"].is_u64());
    assert!(completed["item"]["completedAtMs"].is_u64());
    assert_eq!(completed["item"]["status"], "completed");
    assert_eq!(conversation.read()["params"]["turn"]["status"], "completed");
    conversation.finish_ok();
}

fn resolved(name: &str) -> Value {
    let vars: Map<String, Value> = ["rpc_id", "server_request_id"]
        .iter()
        .map(|key| (key.to_string(), json!(1)))
        .chain(
            [
                "cwd",
                "codex_home",
                "thread_id",
                "turn_id",
                "item_id",
                "text",
                "title",
            ]
            .iter()
            .map(|key| (key.to_string(), json!("x"))),
        )
        .collect();
    fake_cli::session::resolve(&json!({ "$template": name }), &vars).unwrap()
}

/// The Codex templates carry every field the 0.175.0 app-server-protocol
/// types require (`codex-rs/app-server-protocol/schema/typescript` at tag
/// `rust-v0.175.0`; optional `?` fields excluded). The lists are copied
/// from those types, independent of the templates.
#[test]
fn codex_templates_carry_the_required_0_175_fields() {
    const THREAD: &str = "id sessionId forkedFromId parentThreadId preview ephemeral section \
        sectionEnteredAt projectId historyMode modelProvider model reasoningEffort createdAt \
        updatedAt recencyAt status path cwd cliVersion originator source threadSource \
        agentNickname agentRole gitInfo name turns";
    const START: &str = "thread model modelProvider serviceTier disabledPluginIds cwd \
        instructionSources approvalPolicy approvalsReviewer sandbox reasoningEffort";
    const RESUME: &str = "collaborationMode turnsBackwardsCursor itemsBackwardsCursor";
    const TURN: &str =
        "id rootTurnId items itemsView status error startedAt completedAt durationMs";
    const MESSAGE: &str = "type moderation id text phase memoryCitation delivery questions";
    const SANDBOX: &str = "type writableRoots networkAccess excludeTmpdirEnvVar excludeSlashTmp";
    let resume = format!("{START} {RESUME}");
    let checks: [(&str, &str, &str); 19] = [
        (
            "codex.initialize_response",
            "/result",
            "userAgent codexHome platformFamily platformOs",
        ),
        ("codex.thread_response", "/result", START),
        ("codex.thread_response", "/result/thread", THREAD),
        ("codex.thread_response", "/result/sandbox", SANDBOX),
        ("codex.thread_resume_response", "/result", &resume),
        ("codex.turn_response", "/result/turn", TURN),
        ("codex.turn_started", "/params/turn", TURN),
        ("codex.turn_completed", "/params/turn", TURN),
        (
            "codex.agent_message_delta",
            "/params",
            "threadId turnId itemId delta",
        ),
        (
            "codex.agent_message_completed",
            "/params",
            "item threadId turnId completedAtMs",
        ),
        ("codex.agent_message_completed", "/params/item", MESSAGE),
        (
            "codex.command_approval",
            "/params",
            "kind threadId turnId itemId startedAtMs environmentId",
        ),
        (
            "codex.file_change_approval",
            "/params",
            "threadId turnId itemId startedAtMs",
        ),
        (
            "codex.file_change_started",
            "/params",
            "item threadId turnId startedAtMs",
        ),
        (
            "codex.file_change_completed",
            "/params",
            "item threadId turnId completedAtMs",
        ),
        (
            "codex.file_change_completed",
            "/params/item",
            "type id changes status",
        ),
        (
            "codex.file_change_completed",
            "/params/item/changes/0",
            "path kind diff",
        ),
        (
            "codex.server_request_resolved",
            "/params",
            "threadId requestId",
        ),
        (
            "codex.thread_name_updated",
            "/params",
            "threadId threadName",
        ),
    ];
    for (name, pointer, required) in checks {
        let frame = resolved(name);
        let object = frame.pointer(pointer).and_then(Value::as_object);
        let object = object.unwrap_or_else(|| panic!("{name}{pointer} is not an object"));
        for key in required.split_whitespace() {
            assert!(object.contains_key(key), "{name}{pointer} lacks {key}");
        }
    }
    assert_eq!(
        resolved("codex.command_approval")["params"]["kind"],
        "command"
    );
    assert_eq!(
        resolved("codex.thread_response")["result"]["thread"]["source"],
        "vscode"
    );
}

#[test]
fn a_provider_that_stops_reading_blocks_its_writer() {
    let mut conversation = Conversation::start(
        json!({ "session": { "allow_unexpected": true, "script": [
            { "expect": { "type": "user" } },
            { "stop_reading": true },
            { "send": { "$template": "claude.system_init" } },
            { "wait_for_file": "release", "timeout_ms": 30000 },
            { "exit": 0 },
        ] } }),
        &CLAUDE_ARGS,
    );
    conversation.send(&user("first"));
    conversation.read();
    let mut stdin = conversation.stdin.take().unwrap();
    let (sender, written) = mpsc::channel();
    thread::spawn(move || {
        // Far more than any pipe buffer; one more line may still be read.
        let line = format!("{}\n", user(&"x".repeat(1024)));
        let complete = (0..4096).all(|_| stdin.write_all(line.as_bytes()).is_ok());
        let _ = sender.send(complete);
    });
    let blocked = written.recv_timeout(Duration::from_millis(500));
    assert!(blocked.is_err(), "the writer was not blocked");
    fs::write(conversation.directory.join("release"), "").unwrap();
    assert_eq!(written.recv_timeout(LIMIT), Ok(false));
    let (code, observations) = conversation.finish();
    assert_eq!(code, 0);
    assert_completed(&observations, 0);
    assert!(
        observations
            .iter()
            .any(|entry| entry["stopped_reading"] == true)
    );
    assert!(received(&observations).len() <= 2);
}

#[test]
fn only_a_well_formed_stop_of_the_script_may_come_late() {
    let turn = json!({ "send": { "method": "turn/started",
        "params": { "threadId": "thread", "turn": { "id": "turn" } } } });
    let stop = |thread: &str, turn: &str| {
        json!({ "id": 1, "method": "turn/interrupt",
            "params": { "threadId": thread, "turnId": turn } })
    };
    let mut extended = control("late", "interrupt");
    extended["request"]["more"] = json!(true);
    // Whether the property is set, the late frame, and whether the run goes on.
    for (allowed, args, frame, accepted) in [
        (true, &CODEX_ARGS[..], stop("thread", "turn"), true),
        (true, &CODEX_ARGS[..], stop("thread", "other"), false),
        (true, &CODEX_ARGS[..], stop("other", "turn"), false),
        (false, &CODEX_ARGS[..], stop("thread", "turn"), false),
        (true, &CLAUDE_ARGS[..], control("late", "interrupt"), true),
        (true, &CLAUDE_ARGS[..], extended, false),
    ] {
        let scenario = json!({ "session": { "allow_late_stops": allowed, "script": [turn] } });
        let registry = registry();
        assert!(validator(&registry, "fake-cli-scenario.schema.json").is_valid(&scenario));
        let mut conversation = Conversation::start(scenario, args);
        conversation.read();
        conversation.send(&frame);
        let (code, observations) = conversation.finish();
        assert_eq!(code == 0, accepted, "{frame}: {observations:?}");
    }
}

#[test]
fn a_provider_can_exit_during_draining_with_stdin_open() {
    let script = vec![
        expect(json!({ "request": { "subtype": "interrupt" } })),
        json!({ "exit": 7 }),
    ];
    let mut conversation = start_claude(script, json!({}));
    conversation.send(&control("drain", "interrupt"));
    let closed = conversation.lines.recv_timeout(LIMIT);
    assert_eq!(
        closed,
        Err(RecvTimeoutError::Disconnected),
        "stdout must close on exit"
    );
    let (code, observations) = conversation.settle(false);
    assert_eq!(code, 7);
    assert_completed(&observations, 7);
}

#[test]
fn a_provider_can_ask_for_approval_while_closing() {
    let deny = claude_reply(
        "fake-approval-1",
        json!({ "behavior": "deny", "message": "closing" }),
    );
    let script = |end: Vec<Value>| {
        let mut script = vec![
            json!({ "expect": { "request": { "subtype": "interrupt" } },
                    "capture": { "request_id": "/request_id" } }),
            template("claude.control_success"),
            template("claude.can_use_tool"),
            exact(deny.clone()),
        ];
        script.extend(end);
        script
    };
    let drain = |end: Vec<Value>, replies: usize, barrier: Option<Value>| {
        let mut scenario = claude_session(script(end), json!({}));
        if let Some(barrier) = barrier {
            scenario["session"]["reader_barrier"] = barrier;
        }
        let mut conversation = Conversation::start(scenario, &CLAUDE_ARGS);
        conversation.send_all(&[
            control("init-1", "initialize"),
            control("drain", "interrupt"),
        ]);
        conversation.read_many(2);
        assert_eq!(conversation.read()["request"]["subtype"], "can_use_tool");
        conversation.send_all(&vec![deny.clone(); replies]);
        conversation
    };
    let closing = vec![json!({ "expect_eof": true, "timeout_ms": 5000 })];
    drain(closing, 1, None).finish_ok();
    // A duplicate reply that arrived before a scripted exit fails the run.
    let exit = vec![json!({ "sleep_ms": 100 }), json!({ "exit": 0 })];
    assert_failed(drain(exit, 2, None).settle(false), "unexpected frame");
    // The reader records the duplicate (frame 4) and holds it before passing
    // it on; the test releases it only once completion has begun. Without the
    // completion lock the fake would finish with the duplicate recorded.
    let barrier = json!({ "frame": 4, "file": "release" });
    let held = drain(vec![json!({ "exit": 0 })], 2, Some(barrier));
    let started = Instant::now();
    while !held
        .observations()
        .iter()
        .any(|entry| entry.get("completing").is_some())
    {
        assert!(started.elapsed() < LIMIT, "completion never began");
        thread::sleep(Duration::from_millis(10));
    }
    fs::write(held.directory.join("release"), "").unwrap();
    let (code, observations) = held.settle(false);
    let denies = received(&observations)
        .into_iter()
        .filter(|frame| **frame == deny)
        .count();
    assert_eq!(denies, 2, "{observations:?}");
    assert_failed((code, observations), "unexpected frame");
}

#[test]
fn waits_are_bounded() {
    // Stdin held open after the script.
    let idle = Conversation::start(
        json!({ "session": { "eof_timeout_ms": 200, "script": [] } }),
        &CODEX_ARGS,
    );
    assert_failed(idle.settle(false), "did not close in time");
    // Unconsumed input that keeps arriving cannot extend the wait.
    let mut flooded = Conversation::start(
        json!({ "session": { "eof_timeout_ms": 300, "allow_unexpected": true, "script": [] } }),
        &CODEX_ARGS,
    );
    let mut stdin = flooded.stdin.take().unwrap();
    thread::spawn(move || {
        while writeln!(stdin, "{}", json!({ "method": "noise" })).is_ok() {
            thread::sleep(Duration::from_millis(1));
        }
    });
    assert_failed(flooded.settle(false), "did not close in time");
}

#[test]
fn a_killed_fake_shows_where_it_stopped_and_never_completes() {
    let mut conversation = start_claude(
        vec![json!({ "wait_for_file": "never", "timeout_ms": 30000 })],
        json!({}),
    );
    let started = Instant::now();
    while !conversation
        .observations()
        .iter()
        .any(|entry| entry["step"] == 2)
    {
        assert!(
            started.elapsed() < LIMIT,
            "fake never entered the held step"
        );
        thread::sleep(Duration::from_millis(10));
    }
    conversation.child.kill().unwrap();
    let (_, observations) = conversation.settle(false);
    let steps: Vec<&Value> = observations
        .iter()
        .filter_map(|entry| entry.get("step"))
        .collect();
    assert_eq!(steps, [&json!(0), &json!(1), &json!(2)]);
    assert!(
        observations
            .iter()
            .all(|entry| entry.get("completed").is_none())
    );
}

#[test]
fn input_and_output_failures_fail_the_run() {
    let scenario = json!({ "session": {
        "allow_unexpected": true,
        "eof_timeout_ms": 30000,
        "script": [template("claude.system_init")],
    } });
    let mut unrecorded = Conversation::start(scenario, &CLAUDE_ARGS);
    // The final send follows the last observation write. With stdin open and
    // empty, the fake now waits for input without reopening the log.
    assert_eq!(unrecorded.read()["subtype"], "init");
    let observations = unrecorded.directory.join("observations.jsonl");
    fs::remove_file(&observations).unwrap();
    fs::create_dir(&observations).unwrap();
    unrecorded.send(&user("lost"));
    assert_eq!(unrecorded.settle(false).0, 99);
    // A closed output pipe.
    let scenario = claude_session(vec![template("claude.system_init")], json!({}));
    let mut unread = Conversation::spawn(&scenario, &CLAUDE_ARGS, false);
    unread.send(&control("init-1", "initialize"));
    assert_failed(unread.finish(), "stdout closed");
}

#[test]
fn scenario_mistakes_fail_with_an_assertion() {
    for session in [json!({}), json!({ "scirpt": [] }), json!({ "script": {} })] {
        let scenario = json!({ "session": session });
        let registry = registry();
        let validator = validator(&registry, "fake-cli-scenario.schema.json");
        assert!(!validator.is_valid(&scenario), "accepted {scenario}");
        let conversation = Conversation::spawn(&scenario, &CODEX_ARGS, true);
        assert_failed(conversation.finish(), "script");
    }
    // A non-boolean exact would otherwise accept a reply with extra fields.
    let loose = claude_session(
        vec![json!({ "expect": { "type": "user" }, "exact": "true" })],
        json!({}),
    );
    let registry = registry();
    assert!(!validator(&registry, "fake-cli-scenario.schema.json").is_valid(&loose));
    let mut loose = Conversation::spawn(&loose, &CLAUDE_ARGS, true);
    loose.send_all(&[
        control("init-1", "initialize"),
        json!({ "type": "user", "extra": true }),
    ]);
    assert_failed(loose.finish(), "exact must be a boolean");
    let unknown = start_claude(vec![template("claude.nothing")], json!({}));
    assert_failed(unknown.finish(), "no template");
    let late = start_claude(
        vec![json!({ "expect": { "type": "user" }, "timeout_ms": 100 })],
        json!({}),
    );
    thread::sleep(Duration::from_millis(300));
    assert_failed(late.settle(false), "arrived in time");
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
        json!({ "session": { "script": [{ "expect": {}, "defer": {} }] } }),
        json!({ "session": { "script": [], "vars": [] } }),
        json!({ "agents": { "exit_code": 0 } }),
    ];
    for instance in invalid {
        assert!(!validator.is_valid(&instance), "accepted {instance}");
    }
}
