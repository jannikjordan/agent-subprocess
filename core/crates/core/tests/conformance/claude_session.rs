use super::{
    Core, GIVE_UP, Launch, Line, PathBuf, TempDir, Value, confined_env, fake_override, fs, json,
    observations, write_scenario,
};

const ID: &str = "00000000-0000-4000-8000-000000000c1a";
const SECRET: &str = "synthetic-secret-value";
const KEY: &str = "AS_I2A_SYNTHETIC";
const TOOL: &str = "native-approval";

struct Workspace {
    root: TempDir,
    cwd: PathBuf,
    config: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let root = TempDir::new("claude-adapter");
        let cwd = root.path.join("workspace");
        let config = root.path.join("claude-config");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir(&config).unwrap();
        Self { root, cwd, config }
    }

    fn core(&self) -> Core {
        Core::start(Launch {
            env: confined_env(
                &self.root.path,
                None,
                &[
                    (
                        "CLAUDE_CONFIG_DIR".into(),
                        self.config.to_str().unwrap().into(),
                    ),
                    ("DO_NOT_TRACK".into(), "0".into()),
                    (KEY.into(), SECRET.into()),
                ],
            ),
            ..Launch::default()
        })
    }

    fn open(&self, script: &Value, extra: Value) -> Core {
        let executable = fake_override(&self.root.path, "claude", script);
        let mut core = self.core();
        core.hello();
        let mut request = json!({
            "type":"open_session", "session_ref":"s1", "provider":"claude", "cwd":self.cwd,
            "permissions":"user_cli", "workspace_trusted":true, "approval_mode":"ask",
            "model":"haiku", "effort":"low", "executable":executable, "startup_timeout_seconds":10,
        });
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        core.send(&request);
        core
    }

    fn script(&self, steps: Vec<Value>, mode: &str, resume: bool) -> Value {
        let mut argv = vec![
            "--print",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-prompts",
            "host",
            "--permission-mode",
            mode,
            "--model",
            "haiku",
            "--effort",
            "low",
        ];
        if resume {
            argv.extend(["--resume", ID]);
        }
        argv.extend(["--permission-prompt-tool", "stdio"]);
        json!({
            "version":"2.1.340 (Claude Code)",
            "record_env":[KEY, "CLAUDE_CONFIG_DIR", "DO_NOT_TRACK", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
                "CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED"],
            "session":{
                "expect_argv":{"equals":argv}, "script":steps,
                "vars":{"cwd":self.cwd, "session_id":ID, "approval_id":TOOL},
            },
        })
    }

    fn records(&self) -> Vec<Value> {
        observations(&self.root.path.join("claude.observations.jsonl")).unwrap()
    }
}

fn expect(frame: Value) -> Value {
    json!({"expect":frame,"exact":true})
}

fn send(frame: Value) -> Value {
    json!({"send":frame})
}

fn initialize(mode: Option<&str>) -> Vec<Value> {
    let mut body = json!({});
    if let Some(mode) = mode {
        body["current_permission_mode"] = json!(mode);
    }
    vec![
        expect(
            json!({"type":"control_request","request_id":"initialize","request":{"subtype":"initialize"}}),
        ),
        send(json!({
            "type":"control_response","response":{"request_id":"initialize","subtype":"success","response":body},
        })),
    ]
}

fn user(text: &str, id: &str) -> Value {
    expect(json!({
        "type":"user","message":{"role":"user","content":text},"parent_tool_use_id":null,"session_id":id,
    }))
}

fn init(mode: &str) -> Value {
    send(json!({"$template":"claude.system_init","permissionMode":mode}))
}

fn result() -> Value {
    send(json!({"type":"result","subtype":"success","is_error":false,"session_id":ID}))
}

fn tool(input: &Value) -> Value {
    send(json!({
        "$template":"claude.can_use_tool", "request":{
            "input":input, "permission_suggestions":[{"type":"addRules","behavior":"allow",
                "destination":"userSettings","rules":[{"toolName":"Write"}]}],
        },
    }))
}

fn response(id: &str, payload: Value) -> Value {
    expect(json!({
        "type":"control_response","response":{"request_id":id,"subtype":"success","response":payload},
    }))
}

fn deny(id: &str) -> Value {
    response(
        id,
        json!({"behavior":"deny","message":"Tool use was denied by the host."}),
    )
}

fn interrupt(turn: u64) -> [Value; 2] {
    let id = format!("interrupt-{turn}");
    [
        expect(json!({"type":"control_request","request_id":id,"request":{"subtype":"interrupt"}})),
        send(json!({"$template":"claude.control_success","response":{"request_id":id}})),
    ]
}

fn until(core: &Core, mut predicate: impl FnMut(&Value) -> bool) -> Value {
    loop {
        match core.next_line(GIVE_UP) {
            Some(Line::Frame(frame)) if predicate(&frame) => return frame,
            Some(Line::Frame(frame)) if frame["type"] != "finished" => {}
            other => panic!(
                "missing expected SDK frame, got {other:?}; stderr {}",
                core.stderr_text()
            ),
        }
    }
}

fn session(core: &Core, state: &str, mode: &str) -> Value {
    let frame = until(core, |frame| frame["kind"] == "session");
    assert_eq!(frame["data"]["state"], state, "{frame}");
    assert_eq!(frame["data"]["approval_mode"], mode, "{frame}");
    frame
}

fn status(core: &Core, command: &str, accepted: bool) -> Value {
    let frame = until(core, |frame| {
        frame["kind"] == "command_result" && frame["data"]["command_id"] == command
    });
    let data = frame["data"].clone();
    assert_eq!(
        data["outcome"],
        if accepted { "accepted" } else { "rejected" },
        "{data}"
    );
    data
}

fn finish(mut core: Core, code: Option<&str>, forbidden_kind: &str) {
    let frame = until(&core, |frame| {
        assert_ne!(frame["kind"], forbidden_kind, "{frame}");
        assert!(!frame.to_string().contains(SECRET));
        frame["type"] == "finished"
    });
    assert_eq!(frame["session"]["error"]["code"], json!(code), "{frame}");
    assert_eq!(
        frame["session"]["status"],
        if code.is_some() { "failed" } else { "closed" }
    );
    assert!(matches!(core.next_line(GIVE_UP), Some(Line::Eof)));
    assert!(core.wait_exit(GIVE_UP).unwrap().success());
    assert!(!core.stderr_text().contains(SECRET));
}

fn prompt(core: &mut Core, text: &str, command: &str) {
    core.send(&json!({"type":"send","command_id":command,"text":text}));
}

fn close(core: &mut Core) {
    core.send(&json!({"type":"close","command_id":"close"}));
}

fn approval(core: &Core) -> Value {
    until(core, |frame| frame["kind"] == "approval_request")["data"].clone()
}

#[test]
fn claude_launch_and_descendant_use_the_allowlist() {
    for passthrough in [false, true] {
        let work = Workspace::new();
        let mut script = work.script(initialize(Some("default")), "manual", false);
        script["session"]["before"] = json!([{"spawn":{"steps":[
            {"record_env_names":{"file":"descendant.json","names":[KEY, "DO_NOT_TRACK"]}},
            {"touch":"descendant-ready"}
        ]}},{"wait_for_file":"descendant-ready"}]);
        let mut core = work.open(
            &script,
            json!({"env_passthrough":if passthrough { vec![KEY] } else { vec![] }}),
        );
        session(&core, "awaiting_attestation", "ask");
        close(&mut core);
        finish(core, None, "turn_started");
        let records = work.records();
        let provider = records
            .iter()
            .find(|r| r["kind"] == "session" && r.get("argv").is_some())
            .unwrap();
        assert_eq!(provider["cwd"], json!(work.cwd));
        assert_eq!(provider["env"]["CLAUDE_CONFIG_DIR"], json!(work.config));
        for key in [
            "DO_NOT_TRACK",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            "CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED",
        ] {
            assert_eq!(provider["env"][key], "1");
        }
        assert_eq!(
            provider["env"][KEY],
            if passthrough {
                json!(SECRET)
            } else {
                Value::Null
            }
        );
        let descendant: Value =
            serde_json::from_slice(&fs::read(work.root.path.join("descendant.json")).unwrap())
                .unwrap();
        assert_eq!(
            descendant,
            if passthrough {
                json!([KEY, "DO_NOT_TRACK"])
            } else {
                json!(["DO_NOT_TRACK"])
            }
        );
    }
}

#[test]
fn claude_help_gates_inventory_and_launch_and_hidden_flag_rejection_is_safe() {
    for (omitted, restricted, interactive) in [
        (None, true, true),
        (Some("--resume"), true, false),
        (Some("--safe-mode"), false, true),
    ] {
        let work = Workspace::new();
        let mut script = work.script(vec![], "manual", false);
        script["account"]["result"] = json!({
            "loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max",
        });
        if let Some(flag) = omitted {
            script["help"]["omit"] = json!([flag]);
        }
        let executable = fake_override(&work.root.path, "claude", &script);
        let mut core = work.core();
        assert!(
            core.hello()["features"]
                .as_array()
                .unwrap()
                .contains(&json!("interactive"))
        );
        core.send(
            &json!({"type":"list_providers","deadline_seconds":10,"include_usage":false,
            "executables":{"claude":executable,"codex":[work.root.path.join("absent.exe")]}}),
        );
        let frame = until(&core, |frame| frame["type"] == "finished");
        assert_eq!(frame["providers"][1]["compatible"], restricted, "{frame}");
        assert_eq!(
            frame["providers"][1]["features"],
            if interactive {
                json!(["interactive"])
            } else {
                Value::Null
            }
        );
        assert!(core.wait_exit(GIVE_UP).unwrap().success());
        if interactive {
            script["session"]["before"] = json!([
                {"stderr":format!("error: unknown option '--permission-prompt-tool' {SECRET}\n")},
                {"exit":2},
            ]);
        }
        finish(
            work.open(&script, json!({})),
            Some("unsupported_setting"),
            "session",
        );
        assert_eq!(
            work.records()
                .iter()
                .filter(|r| r["kind"] == "session" && r.get("argv").is_some())
                .count(),
            usize::from(interactive)
        );
    }
}

#[test]
fn claude_pre_prompt_mode_mismatch_refuses_queued_send() {
    for reported in ["acceptEdits", "bypassPermissions", "auto"] {
        let work = Workspace::new();
        let script = work.script(initialize(Some(reported)), "manual", false);
        let mut core = work.open(&script, json!({}));
        prompt(&mut core, "must stay in the core", "send");
        finish(core, Some("unsupported_setting"), "turn_started");
        let records = work.records();
        assert!(
            records
                .iter()
                .any(|r| r["received"]["request"]["subtype"] == "initialize")
        );
        assert!(!records.iter().any(|r| r["received"]["type"] == "user"));
    }
}

#[test]
fn claude_second_check_denies_held_requests_and_interrupts() {
    for (early, mode, wrong_cwd) in [
        (None, "acceptEdits", false),
        (Some("default"), "acceptEdits", false),
        (Some("default"), "default", true),
    ] {
        let work = Workspace::new();
        let mut steps = initialize(early);
        let mut system = init(mode);
        if wrong_cwd {
            system["send"]["cwd"] = json!(work.root.path);
        }
        steps.extend([
            user("hello", "default"),
            tool(&json!({"file_path":"notes.txt","content":"safe"})),
            system,
            deny(TOOL),
        ]);
        steps.extend(interrupt(1));
        steps.push(send(json!({"type":"result","subtype":"error_during_execution","is_error":true,"session_id":ID})));
        let script = work.script(steps, "manual", false);
        let mut core = work.open(&script, json!({}));
        session(&core, "awaiting_attestation", "ask");
        prompt(&mut core, "hello", "send");
        finish(core, Some("unsupported_setting"), "approval_request");
        assert!(work.records().iter().any(|r| r["completed"] == true));
    }
}

#[test]
fn claude_tool_question_and_withdrawal_use_exact_native_responses() {
    let work = Workspace::new();
    let input = json!({"file_path":"notes.txt","content":"original\n","create":true});
    let questions = json!({"questions":[{"header":"Color","question":"Which color?","multiSelect":false,
        "options":[{"label":"Red","description":"Warm"},{"label":"Blue","description":"Cool"}]}]});
    let mut answered = questions.clone();
    answered["answers"] = json!({"Which color?":"Blue"});
    let mut steps = initialize(None);
    steps.extend([
        user("hello", "default"), tool(&input), init("default"),
        response(TOOL, json!({"behavior":"allow","updatedInput":input})),
        send(json!({"type":"control_request","request_id":"unknown","request":{"subtype":"unknown_method"}})),
        deny("unknown"),
        send(json!({"$template":"claude.ask_user_question","request_id":"question"})),
        response("question", json!({"behavior":"allow","updatedInput":answered})),
        tool(&input),
        json!({"wait_for_file":"withdraw"}),
        send(json!({"$template":"claude.control_cancel_request"})),
        result(),
    ]);
    let script = work.script(steps, "manual", false);
    let mut core = work.open(&script, json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "hello", "send");
    assert_eq!(
        session(&core, "attested", "ask")["data"]["native_session_id"],
        ID
    );
    let tool = approval(&core);
    assert_eq!(
        tool["action"],
        json!({"tool":"Write","input":input,"paths":["notes.txt"]})
    );
    assert_eq!(tool["decisions"], json!(["allow", "deny", "cancel"]));
    core.send(&json!({"type":"approval_reply","command_id":"sticky","request_id":tool["request_id"],"decision":"allow_for_session"}));
    assert_eq!(
        status(&core, "sticky", false)["error"]["reason"],
        "decision_not_offered"
    );
    core.send(&json!({"type":"approval_reply","command_id":"allow","request_id":tool["request_id"],"decision":"allow"}));
    status(&core, "allow", true);
    let notice = until(&core, |frame| frame["kind"] == "notice");
    assert_eq!(
        notice["data"],
        json!({"reason":"unsupported_request","method":"unknown_method"})
    );
    let question = approval(&core);
    assert_eq!(question["kind"], "question");
    assert_eq!(question["action"]["questions"][0]["id"], "Which color?");
    assert_eq!(
        question["action"]["questions"][0]["options"],
        questions["questions"][0]["options"]
    );
    core.send(
        &json!({"type":"approval_reply","command_id":"answer","request_id":question["request_id"],
        "decision":"answer","answers":{"Which color?":"Blue"}}),
    );
    status(&core, "answer", true);
    let withdrawn = approval(&core);
    assert_ne!(withdrawn["request_id"], tool["request_id"]);
    fs::write(work.root.path.join("withdraw"), "").unwrap();
    let resolved = until(&core, |frame| frame["kind"] == "approval_resolved");
    assert_eq!(resolved["data"]["request_id"], withdrawn["request_id"]);
    assert_eq!(resolved["data"]["reason"], "provider_withdrawn");
    core.send(&json!({"type":"approval_reply","command_id":"late","request_id":withdrawn["request_id"],"decision":"allow"}));
    assert_eq!(
        status(&core, "late", false)["error"]["reason"],
        "request_not_pending"
    );
    close(&mut core);
    finish(core, None, "approval_request");
    assert!(work.records().iter().any(|r| r["completed"] == true));
}

#[test]
fn claude_mode_change_reaps_and_resumes_then_attests_again() {
    let work = Workspace::new();
    let input = json!({"file_path":"notes.txt","content":"first"});
    let mut first = initialize(Some("manual"));
    first.extend([
        user("one", "default"),
        init("default"),
        tool(&input),
        response(TOOL, json!({"behavior":"allow","updatedInput":input})),
        result(),
    ]);
    let mut core = work.open(&work.script(first, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "one", "first");
    session(&core, "attested", "ask");
    let prior = approval(&core);
    core.send(&json!({"type":"approval_reply","command_id":"one-time","request_id":prior["request_id"],"decision":"allow"}));
    status(&core, "one-time", true);
    until(&core, |frame| frame["kind"] == "turn_finished");

    let mut reopened = initialize(Some("plan"));
    reopened.extend([
        user("two", ID),
        tool(&input),
        init("plan"),
        deny(TOOL),
        result(),
    ]);
    write_scenario(
        &work.root.path.join("claude.scenario.json"),
        &work.script(reopened, "plan", true),
        "claude.observations.jsonl",
    );
    core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}));
    let (mut reported, mut accepted) = (false, false);
    until(&core, |frame| {
        if frame["kind"] == "session" {
            assert_eq!(frame["data"]["state"], "awaiting_attestation");
            assert_eq!(frame["data"]["approval_mode"], "plan");
            assert_eq!(frame["data"]["native_session_id"], ID);
            reported = true;
        }
        if frame["data"]["command_id"] == "mode" {
            assert_eq!(frame["data"]["outcome"], "accepted", "{frame}");
            accepted = true;
        }
        reported && accepted
    });
    let records = work.records();
    let first_closed = records.iter().position(|r| r["completed"] == true).unwrap();
    let second_started = records
        .iter()
        .rposition(|r| r["kind"] == "session" && r.get("argv").is_some())
        .unwrap();
    assert!(first_closed < second_started);

    prompt(&mut core, "two", "second");
    assert_eq!(
        session(&core, "attested", "plan")["data"]["native_session_id"],
        ID
    );
    let pending = approval(&core);
    assert_ne!(prior["request_id"], pending["request_id"]);
    core.send(&json!({"type":"approval_reply","command_id":"stale","request_id":prior["request_id"],"decision":"allow"}));
    status(&core, "stale", false);
    core.send(&json!({"type":"approval_reply","command_id":"deny","request_id":pending["request_id"],"decision":"deny"}));
    status(&core, "deny", true);
    until(&core, |frame| frame["kind"] == "turn_finished");
    close(&mut core);
    finish(core, None, "approval_request");
    assert_eq!(
        work.records()
            .iter()
            .filter(|r| r["completed"] == true)
            .count(),
        2
    );
}

#[test]
fn claude_interrupt_refuses_pending_approval_and_waits_for_the_turn_result() {
    let work = Workspace::new();
    let mut steps = initialize(Some("default"));
    steps.extend([
        user("one", "default"),
        init("default"),
        tool(&json!({"file_path":"notes.txt","content":"first"})),
        deny(TOOL),
    ]);
    steps.extend(interrupt(1));
    steps.extend([
        json!({"touch":"interrupt-ack-sent"}),
        json!({"wait_for_file":"finish-interrupted-turn"}),
        send(json!({"type":"result","subtype":"error_during_execution","is_error":true,"session_id":ID})),
        user("two", ID), init("default"), result(),
    ]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "one", "one");
    session(&core, "attested", "ask");
    let pending = approval(&core);
    core.send(&json!({"type":"interrupt","command_id":"interrupt"}));
    assert!(super::common::eventually(GIVE_UP, || work
        .root
        .path
        .join("interrupt-ack-sent")
        .exists()));
    prompt(&mut core, "too early", "busy");
    let (mut resolved, mut refused) = (false, false);
    until(&core, |frame| {
        assert_ne!(frame["kind"], "turn_finished");
        assert_ne!(frame["data"]["command_id"], "interrupt");
        if frame["kind"] == "approval_resolved" {
            assert_eq!(frame["data"]["request_id"], pending["request_id"]);
            assert_eq!(frame["data"]["decision"], "deny");
            resolved = true;
        }
        if frame["data"]["command_id"] == "busy" {
            assert_eq!(frame["data"]["error"]["code"], "turn_active", "{frame}");
            refused = true;
        }
        resolved && refused
    });
    fs::write(work.root.path.join("finish-interrupted-turn"), "").unwrap();
    let (mut accepted, mut ended) = (false, false);
    until(&core, |frame| {
        if frame["data"]["command_id"] == "interrupt" {
            assert_eq!(frame["data"]["outcome"], "accepted", "{frame}");
            accepted = true;
        }
        if frame["kind"] == "turn_finished" {
            assert_eq!(frame["data"]["outcome"], "interrupted", "{frame}");
            ended = true;
        }
        accepted && ended
    });
    prompt(&mut core, "two", "two");
    let frame = until(&core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(frame["data"]["outcome"], "completed", "{frame}");
    close(&mut core);
    finish(core, None, "approval_request");
    assert!(work.records().iter().any(|r| r["completed"] == true));
}
