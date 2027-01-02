use super::{
    Core, GIVE_UP, Launch, Line, PathBuf, TempDir, Value, confined_env, fake_override, fs, hooks,
    hooks_ignored, json, observations, write_scenario,
};

#[path = "claude_session/compaction.rs"]
mod compaction;
#[path = "claude_session/early_stop.rs"]
mod early_stop;
#[path = "claude_session/i2b.rs"]
mod i2b;
#[path = "claude_session/policies.rs"]
mod policies;
#[path = "claude_session/slash_text.rs"]
mod slash_text;

const ID: &str = "00000000-0000-4000-8000-000000000c1a";
const SECRET: &str = "synthetic-secret-value";
const KEY: &str = "AS_I2A_SYNTHETIC";
const TOOL: &str = "native-approval";
const RESERVED: &str = "CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS";
const SESSION_EXIT_TIMEOUT: &str = "session-exit:5000";

struct Workspace {
    root: TempDir,
    cwd: PathBuf,
    config: Option<PathBuf>,
    host_env: Vec<(String, String)>,
    path: Option<String>,
}

impl Workspace {
    fn new() -> Self {
        let root = TempDir::new("claude-adapter");
        let cwd = root.path.join("workspace");
        let config = root.path.join("claude-config");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir(&config).unwrap();
        Self {
            root,
            cwd,
            config: Some(config),
            host_env: Vec::new(),
            path: None,
        }
    }

    fn implicit_config(&mut self, precreate: bool) {
        let home = self.root.path.join("home");
        fs::create_dir(&home).unwrap();
        if precreate {
            fs::create_dir(home.join(".claude")).unwrap();
        }
        let home = home.into_os_string().into_string().unwrap();
        self.host_env
            .extend([("HOME".into(), home.clone()), ("USERPROFILE".into(), home)]);
        self.config = None;
    }

    fn test_env(&mut self, key: &str, value: impl Into<String>) {
        self.host_env.push((key.into(), value.into()));
    }

    fn control_timeout(&mut self, stage: &str, millis: u64) {
        self.test_env(
            hooks::SESSION_CONTROL_TIMEOUT,
            format!("{stage}:{millis},{SESSION_EXIT_TIMEOUT}"),
        );
    }

    fn wait(&self, file: &str) {
        assert!(
            super::common::eventually(GIVE_UP, || self.root.path.join(file).exists()),
            "{file}"
        );
    }

    fn touch(&self, file: &str) {
        fs::write(self.root.path.join(file), "").unwrap();
    }

    fn gate(&mut self, label: &str) {
        self.test_env(
            hooks::EXIT_GATE,
            format!("{label}:{}", self.root.path.display()),
        );
    }

    fn core(&self) -> Core {
        let mut env = vec![
            ("DO_NOT_TRACK".into(), "0".into()),
            (KEY.into(), SECRET.into()),
            (
                hooks::SESSION_CONTROL_TIMEOUT.into(),
                SESSION_EXIT_TIMEOUT.into(),
            ),
        ];
        if let Some(config) = &self.config {
            env.push(("CLAUDE_CONFIG_DIR".into(), config.to_str().unwrap().into()));
        }
        env.extend(self.host_env.clone());
        Core::start(Launch {
            env: confined_env(&self.root.path, self.path.clone(), &env),
            ..Launch::default()
        })
    }

    fn install_candidate(&self, place: &str, script: &Value) -> PathBuf {
        let directory = self.root.path.join(place);
        fs::create_dir(&directory).unwrap();
        let name = if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        };
        super::executable::copy(super::common::fake_cli(), &directory.join(name)).unwrap();
        // The fake appends the sidecar suffix to the full executable name.
        write_scenario(
            &directory.join(format!("{name}.scenario.json")),
            script,
            "records.jsonl",
        );
        directory
    }

    fn open(&self, script: &Value, extra: Value) -> Core {
        let request = self.open_request(script, extra);
        let mut core = self.core();
        core.hello();
        core.send(&request);
        core
    }

    fn open_request(&self, script: &Value, extra: Value) -> Value {
        let executable = fake_override(&self.root.path, "claude", script);
        let mut request = json!({
            "type":"open_session", "session_ref":"s1", "provider":"claude", "cwd":self.cwd,
            "permissions":"user_cli", "workspace_trusted":true, "approval_mode":"ask",
            "model":"haiku", "effort":"low", "executable":executable, "startup_timeout_seconds":10,
        });
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        if self.path.is_some() {
            request.as_object_mut().unwrap().remove("executable");
        }
        request
    }

    fn script(&self, steps: Vec<Value>, mode: &str, resume: bool) -> Value {
        self.script_with_effort(steps, mode, resume, Some("low"))
    }

    fn script_with_effort(
        &self,
        mut steps: Vec<Value>,
        mode: &str,
        resume: bool,
        effort: Option<&str>,
    ) -> Value {
        steps.push(json!({"touch":output_marker(resume)}));
        let mut argv = vec![
            "--print",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--permission-prompts",
            "host",
            "--permission-mode",
            mode,
            "--model",
            "haiku",
        ];
        if let Some(effort) = effort {
            argv.extend(["--effort", effort]);
        }
        if resume {
            let model = argv.iter().position(|arg| *arg == "--model").unwrap() + 1;
            argv[model] = "claude-haiku-5-5";
            argv.extend(["--resume", ID]);
        }
        argv.extend(["--permission-prompt-tool", "stdio"]);
        json!({
            "version":"2.1.340 (Claude Code)",
            "record_env":[KEY, "CLAUDE_CONFIG_DIR", "DO_NOT_TRACK", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
                "CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED", RESERVED],
            "session":{
                "expect_argv":{"equals":argv}, "script":steps,
                "vars":{"cwd":self.cwd, "session_id":ID, "approval_id":TOOL},
            },
        })
    }

    fn records(&self) -> Vec<Value> {
        observations(&self.root.path.join("claude.observations.jsonl")).unwrap()
    }

    fn wait_for_output(&self, resume: bool) {
        self.wait(output_marker(resume));
    }

    fn close_after_output(&self, core: &mut Core, resume: bool) {
        self.wait_for_output(resume);
        close(core);
    }
}

/// Whether the fake had time to record what follows the end of its input. A
/// release core stops a CLI 250 ms after it closes stdin on a failed or
/// reopening session, which a busy host can spend before the fake has written
/// those records; a debug core gives it seconds. What the fake received before
/// that end is on record in every build.
fn end_records_due() -> bool {
    !hooks_ignored()
}

fn output_marker(resume: bool) -> &'static str {
    if resume {
        "reopened-output-sent"
    } else {
        "initial-output-sent"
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
    json!({"expect":{
        "type":"user","message":{"role":"user","content":text},"parent_tool_use_id":null,"session_id":id,
    }})
}

fn init(mode: &str) -> Value {
    send(json!({"$template":"claude.system_init","permissionMode":mode}))
}

fn init_with_effort(mode: &str, effort: &str) -> Value {
    let mut step = init(mode);
    step["send"]["effort"] = json!(effort);
    step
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

fn finish(core: Core, code: Option<&str>, forbidden_kind: &str) -> Value {
    finish_with(core, code, |frame| {
        assert_ne!(frame["kind"], forbidden_kind, "{frame}")
    })
}

fn finish_with(mut core: Core, code: Option<&str>, mut check: impl FnMut(&Value)) -> Value {
    let frame = until(&core, |frame| {
        check(frame);
        assert!(!frame.to_string().contains(SECRET));
        frame["type"] == "finished"
    });
    assert_eq!(frame["session"]["error"]["code"], json!(code), "{frame}");
    assert_eq!(
        frame["session"]["status"],
        match code {
            Some("timeout") => "timed_out",
            Some("cancelled") => "cancelled",
            Some(_) => "failed",
            None => "closed",
        }
    );
    assert!(matches!(core.next_line(GIVE_UP), Some(Line::Eof)));
    assert!(core.wait_exit(GIVE_UP).unwrap().success());
    assert!(!core.stderr_text().contains(SECRET));
    frame["session"]["error"].clone()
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
fn session_frame_type_controls_which_repeated_members_are_rejected() {
    for (raw, code) in [
        (
            r#"{"type":"cancel","command_id":"extension","command_id":"ignored","extra":0,"extra":1}"#,
            "cancelled",
        ),
        (
            r#"{"type":"open_session","command_id":"extension","extra":0,"extra":1}"#,
            "invalid_request",
        ),
    ] {
        let work = Workspace::new();
        let script = work.script(initialize(Some("default")), "manual", false);
        let mut core = work.open(&script, json!({}));
        session(&core, "awaiting_attestation", "ask");
        work.wait_for_output(false);
        core.send_raw(format!("{raw}\n").as_bytes()).unwrap();
        finish(core, Some(code), "command_result");
    }
}

#[test]
fn claude_launch_and_descendant_use_the_allowlist() {
    for passthrough in [false, true] {
        let mut work = Workspace::new();
        work.test_env(RESERVED, "1");
        let mut script = work.script(initialize(Some("default")), "manual", false);
        script["session"]["before"] = json!([{"spawn":{"steps":[
            {"record_env_names":{"file":"descendant.json","names":[KEY, "DO_NOT_TRACK", RESERVED]}},
            {"touch":"descendant-ready"}
        ]}},{"wait_for_file":"descendant-ready"}]);
        let mut core = work.open(
            &script,
            json!({"env_passthrough":if passthrough { vec![KEY] } else { vec![] }}),
        );
        session(&core, "awaiting_attestation", "ask");
        work.close_after_output(&mut core, false);
        finish(core, None, "turn_started");
        let records = work.records();
        let provider = records
            .iter()
            .find(|r| r["kind"] == "session" && r.get("argv").is_some())
            .unwrap();
        assert_eq!(provider["cwd"], json!(work.cwd));
        assert_eq!(provider["env"]["CLAUDE_CONFIG_DIR"], json!(work.config));
        assert!(provider["env"][RESERVED].is_null());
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
fn claude_rejects_reserved_passthrough_before_discovery() {
    let mut work = Workspace::new();
    work.test_env(RESERVED, "1");
    let script = work.script(initialize(Some("default")), "manual", false);
    let mut names = vec![RESERVED.to_owned()];
    if cfg!(windows) {
        names.push(RESERVED.to_ascii_lowercase());
    }
    for name in names {
        let error = finish(
            work.open(&script, json!({"env_passthrough":[KEY, name]})),
            Some("invalid_request"),
            "session",
        );
        assert_eq!(
            error["message"],
            "env_passthrough cannot include a reserved name."
        );
        assert!(work.records().is_empty());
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
            super::expected_inventory_features(
                "claude",
                restricted,
                if interactive {
                    super::INTERACTIVE_FEATURES
                } else {
                    &[]
                },
            )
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
        steps.push(send(json!({"type":"result","subtype":"error_during_execution","is_error":true,"terminal_reason":"aborted_tools","session_id":ID})));
        let script = work.script(steps, "manual", false);
        let mut core = work.open(&script, json!({}));
        session(&core, "awaiting_attestation", "ask");
        prompt(&mut core, "hello", "send");
        finish(core, Some("unsupported_setting"), "approval_request");
        let records = work.records();
        // A line that is no frame counts too.
        let arrived: Vec<_> = records
            .iter()
            .filter_map(|r| r.get("received").or_else(|| r.get("received_invalid")))
            .collect();
        assert_eq!(arrived.len(), 4, "{records:?}");
        assert_eq!(*arrived[0], initialize(early)[0]["expect"]);
        assert_eq!(arrived[1]["message"], user("hello", "default")["expect"]["message"]);
        assert_eq!(*arrived[2], deny(TOOL)["expect"]);
        assert_eq!(*arrived[3], interrupt(1)[0]["expect"]);
        if end_records_due() {
            assert!(records.iter().any(|r| r["completed"] == true), "{records:?}");
        }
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
        json!({"touch":"tool-approval-written"}),
        response(TOOL, json!({"behavior":"allow","updatedInput":input})),
        send(json!({"type":"control_request","request_id":"unknown","request":{"subtype":"unknown_method"}})),
        deny("unknown"),
        send(json!({"$template":"claude.ask_user_question","request_id":"question"})),
        response("question", json!({"behavior":"allow","updatedInput":answered})),
        tool(&input),
        json!({"wait_for_file":"withdraw"}),
        send(json!({"$template":"claude.control_cancel_request"})),
        json!({"wait_for_file":"finish-turn"}),
        result(),
        user("after replies", ID),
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
    work.wait("tool-approval-written");
    let request_id = &tool["request_id"];
    let duplicate = format!(
        r#"{{"type":"approval_reply","command_id":"duplicate-decision","request_id":{request_id},"decision":1e309,"decision":"deny"}}"#
    );
    core.send_raw(format!("{duplicate}\n").as_bytes()).unwrap();
    assert_eq!(
        status(&core, "duplicate-decision", false)["error"]["code"],
        "invalid_request"
    );
    assert!(
        work.records()
            .iter()
            .all(|entry| entry["received"]["type"] != "control_response")
    );
    let mixed = format!(
        r#"{{"type":"approval_reply","command_id":"mixed","request_id":{request_id},"review_id":{{"number":1e309}},"decision":"allow"}}"#
    );
    core.send_raw(format!("{mixed}\n").as_bytes()).unwrap();
    assert_eq!(
        status(&core, "mixed", false)["error"]["reason"],
        "field_not_allowed"
    );
    core.send(&json!({"type":"approval_reply","command_id":"review","request_id":"review:r1","decision":"allow"}));
    assert_eq!(
        status(&core, "review", false)["error"]["reason"],
        "request_not_pending"
    );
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
    work.touch("finish-turn");
    until(&core, |frame| frame["kind"] == "turn_finished");
    prompt(&mut core, "after replies", "after");
    let next = until(&core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(next["data"]["outcome"], "completed", "{next}");
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
    assert!(work.records().iter().any(|r| r["completed"] == true));
}

#[test]
fn claude_mode_change_reaps_and_resumes_then_attests_again() {
    let work = Workspace::new();
    let input = json!({"file_path":"notes.txt","content":"first"});
    let mut first = initialize(Some("manual"));
    // Both init reports omit effort. The exact launch arguments still require --effort low.
    first.extend([
        user("one", "default"),
        init("default"),
        tool(&input),
        response(TOOL, json!({"behavior":"allow","updatedInput":input})),
        result(),
    ]);
    // Held until this process ends. It stays a moment after its input closed,
    // so a second process that does not wait for it finds the lock taken.
    first.insert(0, json!({"hold_lock":"first.lock"}));
    let mut script = work.script(first, "manual", false);
    // After the output marker, which the test waits for while the input is open.
    script["session"]["script"]
        .as_array_mut()
        .unwrap()
        .extend([json!({"expect_eof":true}), json!({"sleep_ms":200})]);
    let mut core = work.open(&script, json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "one", "first");
    session(&core, "attested", "ask");
    let prior = approval(&core);
    core.send(&json!({"type":"approval_reply","command_id":"one-time","request_id":prior["request_id"],"decision":"allow"}));
    status(&core, "one-time", true);
    until(&core, |frame| frame["kind"] == "turn_finished");
    work.wait_for_output(false);

    let mut reopened = initialize(Some("plan"));
    reopened.extend([
        user("two", ID),
        tool(&input),
        init("plan"),
        deny(TOOL),
        result(),
    ]);
    reopened.insert(0, json!({"record_lock":"first.lock"}));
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
    let first_closed = records.iter().position(|r| r["completed"] == true);
    assert!(first_closed.is_some() || !end_records_due(), "{records:?}");
    let second_started = records
        .iter()
        .rposition(|r| r["kind"] == "session" && r.get("argv").is_some())
        .unwrap();
    assert!(first_closed.is_none_or(|closed| closed < second_started));
    // Without that record too: it had ended when the second one started.
    let held: Vec<_> = records.iter().filter_map(|r| r.get("lock_held")).collect();
    assert_eq!(held, [&json!(false)], "{records:?}");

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
    work.close_after_output(&mut core, true);
    finish(core, None, "approval_request");
    // The close gives the reopened process time in every build.
    let completed = work
        .records()
        .iter()
        .filter(|r| r["completed"] == true)
        .count();
    assert_eq!(completed, 1 + usize::from(first_closed.is_some()));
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
        send(json!({"type":"result","subtype":"error_during_execution","is_error":true,"terminal_reason":"aborted_tools","session_id":ID})),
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
    status(&core, "two", true);
    let frame = until(&core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(frame["data"]["outcome"], "completed", "{frame}");
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
    assert!(work.records().iter().any(|r| r["completed"] == true));
}

#[test]
fn claude_early_init_is_attested_before_a_queued_prompt() {
    for (before_response, wrong_mode) in
        [(true, true), (true, false), (false, true), (false, false)]
    {
        let mut work = Workspace::new();
        let mut steps = initialize(None);
        let response = steps.pop().unwrap()["send"].clone();
        let bad = json!({
            "type":"system","subtype":"init","session_id":ID,"model":"claude-haiku-5-5",
            "cwd":if wrong_mode { &work.cwd } else { &work.root.path },
            "permissionMode":if wrong_mode { "acceptEdits" } else { "default" },
        });
        let gated = !before_response && !hooks_ignored();
        if gated {
            // Model a queued prompt while attestation arrives on another pipe.
            work.gate("claude-first-prompt-store");
            steps.extend([
                send(response),
                json!({"wait_for_file":"finish-early-init"}),
                send(bad),
            ]);
        } else {
            let (first, second) = if before_response {
                (bad, response)
            } else {
                (response, bad)
            };
            // Present both records together when the core has no test gate.
            steps.push(json!({"stdout":format!("{first}\n{second}\n")}));
        }
        let mut core = work.open(&work.script(steps, "manual", false), json!({}));
        prompt(&mut core, "must never reach Claude", "queued");
        if gated {
            work.wait("exited");
            work.touch("finish-early-init");
        }
        finish_with(core, Some("unsupported_setting"), |frame| {
            assert_ne!(frame["kind"], "approval_request", "{frame}");
            if gated && frame["type"] == "finished" {
                work.touch("resume");
            }
        });
        assert!(
            !work
                .records()
                .iter()
                .any(|r| r["received"]["type"] == "user")
        );
    }

    let mut work = Workspace::new();
    let mut steps = initialize(None);
    let response = steps.pop().unwrap()["send"].clone();
    if !hooks_ignored() {
        work.gate("claude-partial-init");
    }
    steps.extend([
        // The init prefix must arrive with the response. A response alone
        // lets Claude receive the first prompt that may trigger init.
        json!({"stdout":format!("{response}\n{{\"type\":")}),
        json!({"wait_for_file":"finish-early-init"}),
        json!({"stdout":format!(
            "\"system\",\"subtype\":\"init\",\"permissionMode\":\"auto\",\"cwd\":{},\"session_id\":\"{ID}\"}}\n",
            json!(work.cwd)
        )}),
    ]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    prompt(&mut core, "must never reach Claude", "queued");
    status(&core, "queued", true);
    if !hooks_ignored() {
        work.wait("partial-prompt-blocked");
    }
    work.touch("finish-early-init");
    finish(core, Some("unsupported_setting"), "approval_request");
    assert!(
        !work
            .records()
            .iter()
            .any(|r| r["received"]["type"] == "user")
    );

    let work = Workspace::new();
    let mut steps = initialize(None);
    steps.insert(1, init("default"));
    steps.extend([user("hello", ID), result()]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    assert_eq!(
        session(&core, "attested", "ask")["data"]["native_session_id"],
        ID
    );
    prompt(&mut core, "hello", "send");
    until(&core, |frame| {
        frame["kind"] == "turn_finished" && frame["data"]["outcome"] == "completed"
    });
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
}

#[test]
fn claude_queued_write_waits_for_early_init() {
    if hooks_ignored() {
        return;
    }
    for valid in [false, true] {
        let mut work = Workspace::new();
        work.gate("claude-prompt-write");
        let mut steps = initialize(None);
        steps.extend([
            json!({"wait_for_file":"send-early-init"}),
            init(if valid { "default" } else { "auto" }),
        ]);
        if valid {
            steps.extend([user("queued prompt", ID), result()]);
        }
        let mut core = work.open(&work.script(steps, "manual", false), json!({}));
        session(&core, "awaiting_attestation", "ask");
        prompt(&mut core, "queued prompt", "queued");
        work.wait("exited");
        work.touch("send-early-init");
        if valid {
            session(&core, "attested", "ask");
            work.touch("resume");
            until(&core, |frame| frame["kind"] == "turn_finished");
            work.close_after_output(&mut core, false);
            finish(core, None, "approval_request");
        } else {
            work.wait("prompt-revoked");
            work.touch("resume");
            finish(core, Some("unsupported_setting"), "approval_request");
            assert!(
                !work
                    .records()
                    .iter()
                    .any(|r| r["received"]["type"] == "user")
            );
        }
    }
}

#[test]
fn claude_rejects_duplicate_control_members() {
    for raw in [
        r#"{"type":"control_response","response":{"request_id":"initialize","subtype":"success",
            "response":{"current_permission_mode":"bypassPermissions","current_permission_mode":"default"}}}"#,
        r#"{"type":"control_request","request_id":"other","request_id":"native-approval",
            "request":{"subtype":"can_use_tool","tool_name":"Write","tool_use_id":"tool","input":{}}}"#,
        r#"{"type":"control_request","request_id":"native-approval","request":{"subtype":"can_use_tool",
            "tool_name":"Write","tool_use_id":"tool","input":{"file_path":"one","file_path":"two"}}}"#,
    ] {
        let work = Workspace::new();
        let during_start = raw.contains("current_permission_mode");
        let mut steps = if during_start {
            vec![initialize(None).remove(0)]
        } else {
            initialize(None)
        };
        if !during_start {
            steps.extend([user("hello", "default"), init("default")]);
        }
        steps.push(json!({"stdout":format!("{}\n", raw.replace('\n', ""))}));
        let mut core = work.open(&work.script(steps, "manual", false), json!({}));
        prompt(&mut core, "hello", "queued");
        finish(core, Some("protocol_error"), "approval_request");
        assert!(
            !work
                .records()
                .iter()
                .any(|r| r["received"]["type"] == "control_response")
        );
    }
}

#[test]
fn claude_gate_uses_s1_evidence_for_inventory_and_session_open() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.test_env(hooks::EVIDENCE_OFF, "claude:interactive");
    let mut script = work.script(initialize(Some("default")), "manual", false);
    signed_in(&mut script);
    let executable = fake_override(&work.root.path, "claude", &script);
    let entry = inventory(&work, json!(executable));
    assert_eq!(entry["compatible"], true);
    assert_eq!(
        entry["features"],
        super::expected_inventory_features("claude", true, &[])
    );
    let before = work.records();
    finish(
        work.open(&script, json!({})),
        Some("unsupported_setting"),
        "session",
    );
    assert_eq!(work.records(), before);
}

#[test]
fn claude_evidence_off_refuses_elevated_opens_before_probing() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.test_env(
        hooks::EVIDENCE_OFF,
        "claude:interactive_auto_review,claude:interactive_full_access",
    );
    let mut script = work.script(initialize(Some("default")), "manual", false);
    signed_in(&mut script);
    let executable = fake_override(&work.root.path, "claude", &script);
    let entry = inventory(&work, json!(executable));
    assert_eq!(entry["provider"], "claude");
    assert_eq!(entry["compatible"], true);
    assert_eq!(
        entry["features"],
        super::expected_inventory_features("claude", true, &["interactive"])
    );
    let before = work.records();
    for mode in ["auto_review", "full_access"] {
        let extra = json!({"approval_mode":mode,
            "acknowledge_unrestricted":mode == "full_access"});
        finish(
            work.open(&script, extra),
            Some("unsupported_setting"),
            "session",
        );
        assert_eq!(work.records(), before, "Claude {mode} reached the fake");
    }
}

#[test]
fn malformed_permission_opens_fail_before_discovery() {
    let work = Workspace::new();
    let script = work.script(initialize(Some("default")), "manual", false);
    let mut request = work.open_request(
        &script,
        json!({"approval_mode":"full_access","acknowledge_unrestricted":true}),
    );
    request.as_object_mut().unwrap().remove("approval_mode");
    let mut core = work.core();
    core.hello();
    core.send(&request);
    finish(core, Some("invalid_request"), "session");
    assert!(work.records().is_empty());

    request["approval_mode"] = json!("full_access");
    for field in ["workspace_trusted", "trust_workspace"] {
        request.as_object_mut().unwrap().remove(field);
        let base = request.to_string();
        for first in [false, true] {
            let last = !first;
            let raw = format!(
                r#"{},"{field}":{first},"{field}":{last}}}"#,
                base.strip_suffix('}').unwrap()
            );
            let mut core = work.core();
            core.hello();
            core.send_raw(format!("{raw}\n").as_bytes()).unwrap();
            finish(core, Some("invalid_request"), "session");
            assert!(work.records().is_empty(), "{field}={first},{last}");
        }
        request[field] = json!(true);
    }
}

#[test]
fn full_access_requires_fresh_acknowledgement_and_workspace_trust() {
    let work = Workspace::new();
    let script = work.script(initialize(Some("default")), "manual", false);
    let before = work.records();
    let open_full_access = |mut extra: Value| {
        extra["approval_mode"] = json!("full_access");
        work.open(&script, extra)
    };
    for (extra, code) in [
        (json!({}), "permission_denied"),
        (
            json!({"acknowledge_unrestricted":false}),
            "permission_denied",
        ),
        (
            json!({"acknowledge_unrestricted":"true"}),
            "invalid_request",
        ),
        (json!({"acknowledge_unrestricted":null}), "invalid_request"),
        (
            json!({"acknowledge_unrestricted":true,"workspace_trusted":false}),
            "invalid_request",
        ),
    ] {
        let error = finish(open_full_access(extra), Some(code), "session");
        let reason = (code == "permission_denied").then_some("unrestricted_ack_required");
        assert_eq!(error["reason"], json!(reason));
        assert_eq!(work.records(), before);
    }

    let error = finish(
        open_full_access(json!({"resume_session_id":ID})),
        Some("permission_denied"),
        "session",
    );
    assert_eq!(error["reason"], "unrestricted_ack_required");
    assert_eq!(work.records(), before);
}

#[test]
fn rejected_permission_switches_leave_the_original_provider_usable() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.test_env(hooks::EVIDENCE_OFF, "claude:interactive_auto_review");
    let mut steps = initialize(Some("default"));
    steps.extend([
        user("one", "default"),
        init("default"),
        result(),
        json!({"touch":"first-turn-written"}),
        user("two", ID),
        result(),
    ]);
    let mut core = work.open(
        &work.script(steps, "manual", false),
        json!({"acknowledge_unrestricted":true}),
    );
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "one", "first");
    let first = until(&core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(first["data"]["outcome"], "completed", "{first}");
    work.wait("first-turn-written");
    let provider_frames = || {
        work.records()
            .into_iter()
            .filter(|entry| entry.get("argv").is_some() || entry.get("received").is_some())
            .collect::<Vec<_>>()
    };
    let before = provider_frames();
    for (command, ack, code) in [
        ("stale", None, "permission_denied"),
        ("false", Some(json!(false)), "permission_denied"),
        ("malformed", Some(json!("true")), "invalid_request"),
        ("unverified", None, "unsupported_setting"),
    ] {
        let mode = if command == "unverified" {
            "auto_review"
        } else {
            "full_access"
        };
        let mut frame = json!({"type":"set_mode","command_id":command,"approval_mode":mode});
        if let Some(ack) = ack {
            frame["acknowledge_unrestricted"] = ack;
        }
        core.send(&frame);
        let error = &status(&core, command, false)["error"];
        assert_eq!(error["code"], code, "{error}");
        let reason = (code == "permission_denied").then_some("unrestricted_ack_required");
        assert_eq!(error["reason"], json!(reason), "{error}");
        assert_eq!(provider_frames(), before);
    }
    for (kind, command, fields) in [
        (
            "send",
            "duplicate-text",
            r#","text":1e309,"text":"unexpected""#,
        ),
        ("close", "duplicate-close-type", r#","type":"cancel""#),
        ("set_mode", "missing-mode", ""),
        ("set_mode", "mode-range", r#","approval_mode":1e309"#),
        (
            "set_mode",
            "ack-range",
            r#","approval_mode":"full_access","acknowledge_unrestricted":1e309"#,
        ),
        (
            "set_mode",
            "duplicate-ack",
            r#","approval_mode":"full_access","acknowledge_unrestricted":false,"acknowledge_unrestricted":true"#,
        ),
        ("set_title", "missing-title", ""),
        ("set_title", "title-range", r#","title":1e309"#),
    ] {
        let raw = format!(r#"{{"type":"{kind}","command_id":"{command}"{fields}}}"#);
        core.send_raw(format!("{raw}\n").as_bytes()).unwrap();
        assert_eq!(
            status(&core, command, false)["error"]["code"],
            "invalid_request"
        );
        assert_eq!(provider_frames(), before);
    }

    prompt(&mut core, "two", "second");
    assert_eq!(
        until(&core, |frame| frame["kind"] == "turn_finished")["data"]["outcome"],
        "completed"
    );
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
    assert!(
        work.records()
            .iter()
            .any(|entry| entry["completed"] == true)
    );
}

fn signed_in(script: &mut Value) {
    script["account"]["result"] = json!({
        "loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max",
    });
    script["account"]["report_config_dir"] = json!(true);
}

fn inventory(work: &Workspace, claude: Value) -> Value {
    let mut core = work.core();
    assert!(
        core.hello()["features"]
            .as_array()
            .unwrap()
            .contains(&json!("interactive"))
    );
    let mut frame = json!({"type":"list_providers","deadline_seconds":10,"include_usage":false,
        "executables":{"codex":[work.root.path.join("absent.exe")]}});
    if !claude.is_null() {
        frame["executables"]["claude"] = claude;
    }
    core.send(&frame);
    let frame = until(&core, |frame| frame["type"] == "finished");
    assert!(core.wait_exit(GIVE_UP).unwrap().success());
    frame["providers"][1].clone()
}

#[test]
fn claude_inventory_and_open_select_the_same_interactive_candidate() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    let install = |place: &str, version: &str, omit: Option<&str>| {
        let mut script = work.script(initialize(Some("default")), "manual", false);
        script["version"] = json!(version);
        if let Some(omit) = omit {
            script["help"]["omit"] = json!([omit]);
        }
        signed_in(&mut script);
        work.install_candidate(place, &script)
    };
    let first = install("first", "2.1.340 (Claude Code)", Some("--resume"));
    let second = install(
        "second",
        "2.7.900 (Claude Code)",
        Some("--strict-mcp-config"),
    );
    work.path = Some(
        std::env::join_paths([&first, &second])
            .unwrap()
            .into_string()
            .unwrap(),
    );
    let entry = inventory(&work, Value::Null);
    assert_eq!(
        entry["features"],
        super::expected_inventory_features("claude", true, super::INTERACTIVE_FEATURES)
    );
    assert_eq!(entry["compatible"], true);
    assert_eq!(entry["version"], "2.1.340 (Claude Code)");
    assert_eq!(entry["auth_status"], "signed_in");
    assert_eq!(entry["plan"], "max");
    let mut core = work.open(&json!({}), json!({"executable":null}));
    session(&core, "awaiting_attestation", "ask");
    work.wait(&format!("second/{}", output_marker(false)));
    close(&mut core);
    finish(core, None, "approval_request");
    let restricted = observations(&first.join("records.jsonl")).unwrap();
    let interactive = observations(&second.join("records.jsonl")).unwrap();
    assert!(restricted.iter().any(|r| r["kind"] == "account"));
    assert!(!restricted.iter().any(|r| r["kind"] == "session"));
    assert!(interactive.iter().any(|r| r["completed"] == true));
    assert!(!interactive.iter().any(|r| r["kind"] == "account"));
}

#[test]
fn claude_control_timeout_distinguishes_startup_and_attestation() {
    if hooks_ignored() {
        return;
    }
    for (stage, reason, startup, code) in [
        (
            "claude-initialize",
            Some("initialize_timeout"),
            10.0,
            "provider_error",
        ),
        ("claude-initialize", None, 1.0, "timeout"),
        (
            "claude-attestation",
            Some("attestation_timeout"),
            10.0,
            "unsupported_setting",
        ),
    ] {
        let mut work = Workspace::new();
        let millis = if reason.is_none() { 5000 } else { 500 };
        work.control_timeout(stage, millis);
        let mut steps = initialize(None);
        let attestation = stage == "claude-attestation";
        if attestation {
            steps.extend([
                user("hello", "default"),
                tool(&json!({"file_path":"x"})),
                deny(TOOL),
            ]);
            steps.extend(interrupt(1));
            steps.push(send(
                json!({"type":"result","subtype":"error_during_execution","is_error":true,
                "terminal_reason":"aborted_tools","session_id":ID}),
            ));
        } else {
            steps.pop();
        }
        let mut core = work.open(
            &work.script(steps, "manual", false),
            json!({"startup_timeout_seconds":startup}),
        );
        if attestation {
            session(&core, "awaiting_attestation", "ask");
            prompt(&mut core, "hello", "send");
        }
        let error = finish(core, Some(code), "approval_request");
        assert_eq!(error["reason"], Value::Null);
        if matches!(reason, Some("initialize_timeout")) {
            assert_eq!(error["message"], "Claude did not answer initialize.");
        } else if attestation {
            assert_eq!(error["message"], "Claude did not attest the workspace.");
        }
        if attestation {
            assert!(work.records().iter().any(|r| r["completed"] == true));
        }
    }
}

#[test]
fn claude_startup_idle_and_full_table_deny_unknown_requests() {
    let work = Workspace::new();
    let mut steps = initialize(None);
    let init_ack = steps.pop().unwrap();
    let unknown =
        |id: &str| send(json!({"type":"control_request","request_id":id,"request":{"subtype":id}}));
    steps.extend([
        unknown("during-startup"),
        deny("during-startup"),
        init_ack,
        unknown("while-idle"),
        deny("while-idle"),
        user("hello", "default"),
    ]);
    let capacity = super::common::runner_constants()["session_queue_frames"]
        .as_u64()
        .unwrap();
    let section = (0..capacity + 2).map(|id| format!("held-{id}"));
    for id in section.clone() {
        steps.push(send(
            json!({"$template":"claude.can_use_tool","request_id":id}),
        ));
    }
    steps.extend([unknown("with-full-table"), deny("with-full-table")]);
    for id in section {
        steps.push(send(
            json!({"$template":"claude.control_cancel_request","request_id":id}),
        ));
    }
    steps.extend([init("default"), result()]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    let mut startup = false;
    let mut idle = false;
    let mut ready = false;
    until(&core, |frame| {
        if frame["kind"] == "notice" {
            assert_eq!(frame["data"]["reason"], "unsupported_request");
            assert!(frame["turn_id"].is_null());
            startup |= frame["data"]["method"] == "during-startup";
            idle |= frame["data"]["method"] == "while-idle";
        }
        ready |= frame["kind"] == "session";
        startup && idle && ready
    });
    prompt(&mut core, "hello", "send");
    let notice = until(&core, |frame| frame["data"]["method"] == "with-full-table");
    assert_eq!(notice["data"]["reason"], "unsupported_request");
    assert_eq!(notice["turn_id"], "t1");
    until(&core, |frame| {
        assert_ne!(frame["kind"], "approval_request", "{frame}");
        frame["kind"] == "turn_finished"
    });
    // The final result is the barrier. No further provider output is expected.
    close(&mut core);
    finish(core, None, "approval_request");
}

#[test]
fn claude_oversized_held_requests_are_refusal_only() {
    let work = Workspace::new();
    let mut steps = initialize(None);
    steps.push(user("hello", "default"));
    let large = json!({"file_path":"notes.txt","content":"x".repeat(300 * 1024)});
    for id in 0..4 {
        steps.push(send(json!({"$template":"claude.can_use_tool","request_id":format!("large-{id}"),"request":{"input":large}})));
    }
    steps.push(init("default"));
    // Held request iteration is unordered. The ID is still unique per response.
    let mut last = deny("large-3");
    last["defer"] = json!(
        (0..3)
            .map(|id| json!({"response":{"request_id":format!("large-{id}")}}))
            .collect::<Vec<_>>()
    );
    steps.push(last);
    for id in 0..3 {
        let mut refusal = deny(&format!("large-{id}"));
        refusal["defer"] = json!(
            (0..3)
                .filter(|other| *other != id)
                .map(|other| json!({"response":{"request_id":format!("large-{other}")}}))
                .collect::<Vec<_>>()
        );
        steps.push(refusal);
    }
    steps.push(result());
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "hello", "send");
    let mut requests = Vec::new();
    for _ in 0..4 {
        let data = approval(&core);
        assert_eq!(data["truncated"], true);
        assert_eq!(data["preview_complete"], false);
        assert_eq!(data["action"], json!({}));
        assert_eq!(data["decisions"], json!(["deny", "cancel"]));
        requests.push(data["request_id"].clone());
    }
    for (index, id) in requests.iter().enumerate() {
        core.send(&json!({"type":"approval_reply","command_id":format!("deny-{index}"),"request_id":id,"decision":"deny"}));
        status(&core, &format!("deny-{index}"), true);
    }
    until(&core, |frame| frame["kind"] == "turn_finished");
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
    assert!(work.records().iter().any(|r| r["completed"] == true));
}

#[test]
fn claude_reopen_keeps_implicit_and_explicit_config_separate_from_the_claim() {
    for implicit in [None, Some(true), Some(false)] {
        let mut work = Workspace::new();
        if let Some(precreate) = implicit {
            work.implicit_config(precreate);
        }
        let mut steps = initialize(Some("default"));
        steps.extend([
            user("one", "default"),
            json!({"wait_for_file":"store-ready"}),
            init("default"),
            result(),
        ]);
        let mut core = work.open(&work.script(steps, "manual", false), json!({}));
        session(&core, "awaiting_attestation", "ask");
        if implicit == Some(false) {
            fs::create_dir(work.root.path.join("home/.claude")).unwrap();
        }
        work.touch("store-ready");
        prompt(&mut core, "one", "first");
        until(&core, |frame| frame["kind"] == "turn_finished");
        work.wait_for_output(false);
        write_scenario(
            &work.root.path.join("claude.scenario.json"),
            &work.script(initialize(Some("plan")), "plan", true),
            "claude.observations.jsonl",
        );
        core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}));
        status(&core, "mode", true);
        work.close_after_output(&mut core, true);
        finish(core, None, "approval_request");
        let records = work.records();
        let configs: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "session" && r.get("argv").is_some())
            .map(|r| r["env"]["CLAUDE_CONFIG_DIR"].clone())
            .collect();
        assert_eq!(configs, [json!(work.config), json!(work.config)]);
    }
}

#[test]
fn claude_reopen_refuses_when_the_effective_model_cannot_be_pinned() {
    let work = Workspace::new();
    let mut steps = initialize(Some("default"));
    let mut system = init("default");
    system["send"]["model"] = Value::Null;
    steps.extend([user("one", "default"), system, result()]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "one", "first");
    until(&core, |frame| frame["kind"] == "turn_finished");
    core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}));
    assert_eq!(
        status(&core, "mode", false)["error"]["code"],
        "unsupported_operation"
    );
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
    assert_eq!(
        work.records()
            .iter()
            .filter(|r| r["kind"] == "session" && r.get("argv").is_some())
            .count(),
        1
    );
}

#[test]
fn claude_interrupt_ack_keeps_the_native_result_in_either_order() {
    let interrupted = send(json!({"$template":"claude.result_interrupted",
        "terminal_reason":"aborted_streaming"}));
    let api_error = send(json!({"$template":"claude.result", "is_error":true,
        "terminal_reason":"api_error", "api_error_status":503, "stop_reason":null,
        "result":"Synthetic API error"}));
    for (ack_first, terminal, expected) in [
        (true, result(), "completed"),
        (false, result(), "completed"),
        (true, interrupted.clone(), "interrupted"),
        (false, interrupted, "interrupted"),
        (true, api_error.clone(), "failed"),
        (false, api_error, "failed"),
    ] {
        let work = Workspace::new();
        let mut steps = initialize(Some("default"));
        let [request, ack] = interrupt(1);
        steps.extend([user("one", "default"), init("default"), request]);
        if ack_first {
            steps.extend([ack, terminal]);
        } else {
            steps.extend([terminal, ack]);
        }
        let mut core = work.open(&work.script(steps, "manual", false), json!({}));
        session(&core, "awaiting_attestation", "ask");
        prompt(&mut core, "one", "one");
        session(&core, "attested", "ask");
        core.send(&json!({"type":"interrupt","command_id":"interrupt"}));
        let (mut accepted, mut finished) = (0, 0);
        until(&core, |frame| {
            if frame["data"]["command_id"] == "interrupt" {
                assert_eq!(frame["data"]["outcome"], "accepted", "{frame}");
                accepted += 1;
            }
            if frame["kind"] == "turn_finished" {
                assert_eq!(frame["data"]["outcome"], expected, "{frame}");
                assert_eq!(
                    frame["data"]["error"]["code"].as_str(),
                    (expected == "failed").then_some("provider_error")
                );
                finished += 1;
            }
            accepted == 1 && finished == 1
        });
        work.close_after_output(&mut core, false);
        finish(core, None, "turn_finished");
    }
}

#[test]
fn claude_store_work_leaves_close_and_deadlines_responsive() {
    if hooks_ignored() {
        return;
    }
    for deadline in [false, true] {
        for stage in [
            "claude-store-bind",
            "session-resume-claim",
            "claude-store-spawn",
            "claude-store-attest",
            "session-writer-claim",
            "session-claim-file-open",
            "claude-store-reopen",
        ] {
            let mut work = Workspace::new();
            work.gate(stage);
            let live = matches!(
                stage,
                "claude-store-attest" | "session-writer-claim" | "session-claim-file-open"
            );
            let resume = stage == "session-resume-claim";
            let mut steps = initialize(Some("default"));
            steps.push(user("hello", "default"));
            if live {
                steps.push(tool(&json!({"file_path":"held.txt"})));
            }
            steps.push(init("default"));
            if live {
                steps.push(deny(TOOL));
                steps.extend(interrupt(1));
                steps.push(send(
                    json!({"type":"result","subtype":"error_during_execution","is_error":true,
                    "terminal_reason":"aborted_tools","session_id":ID}),
                ));
            } else {
                steps.push(result());
            }
            // Simulate a descheduled fake after it receives the refusal. Its
            // completion record is written only after stdin EOF.
            if live {
                steps.push(json!({"sleep_ms":400}));
            }
            let timeout = if deadline { 1 } else { 10 };
            if deadline && live {
                let control = if stage == "claude-store-attest" {
                    "claude-attestation"
                } else {
                    "session-writer-claim"
                };
                work.control_timeout(control, 500);
            }
            let mut script = work.script(steps, "manual", resume);
            script["session"]["before"] = json!([{"hold_lock":"provider-live"}]);
            let mut request = json!({"startup_timeout_seconds":timeout});
            if resume {
                request["resume_session_id"] = json!(ID);
                request["model"] = json!("claude-haiku-5-5");
            }
            let mut core = work.open(&script, request);
            if live || stage == "claude-store-reopen" {
                session(&core, "awaiting_attestation", "ask");
                prompt(&mut core, "hello", "send");
                if stage == "claude-store-reopen" {
                    until(&core, |frame| frame["kind"] == "turn_finished");
                    work.wait_for_output(false);
                    core.send(
                        &json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}),
                    );
                }
            }
            work.wait("exited");
            let lock = work.root.path.join("provider-live");
            assert_eq!(super::common::lock_held(&lock), live, "{stage}");
            if deadline {
                let frame = until(&core, |frame| frame["type"] == "finished");
                assert_eq!(
                    frame["session"]["error"]["code"], "timeout",
                    "{stage}: {frame}"
                );
                assert!(core.wait_exit(GIVE_UP).unwrap().success());
            } else {
                close(&mut core);
                status(&core, "close", true);
                finish(core, None, "approval_request");
            }
            assert!(
                !super::common::lock_held(&lock),
                "{stage}: provider survived shutdown"
            );
            if live {
                let records = work.records();
                assert!(
                    records.iter().any(|r| r["completed"] == true),
                    "{stage}: fake did not receive its refusal and settle"
                );
            }
            work.touch("resume");
        }
    }
}

#[test]
fn claude_queued_approval_is_revalidated_after_withdrawal_or_close() {
    if hooks_ignored() {
        return;
    }
    for withdrawn in [true, false] {
        let mut work = Workspace::new();
        work.gate("claude-approval-write");
        let old = json!({"file_path":"old.txt","content":"old"});
        let replacement = json!({"file_path":"new.txt","content":"new"});
        let mut steps = initialize(Some("default"));
        steps.extend([user("hello", "default"), init("default"), tool(&old)]);
        if withdrawn {
            steps.extend([
                json!({"wait_for_file":"withdraw"}),
                send(json!({"$template":"claude.control_cancel_request"})),
                tool(&replacement),
                deny(TOOL),
                result(),
            ]);
        } else {
            steps.push(deny(TOOL));
            steps.extend(interrupt(1));
            steps.push(send(
                json!({"type":"result","subtype":"error_during_execution","is_error":true,
                "terminal_reason":"aborted_tools","session_id":ID}),
            ));
        }
        let mut core = work.open(&work.script(steps, "manual", false), json!({}));
        session(&core, "awaiting_attestation", "ask");
        prompt(&mut core, "hello", "send");
        let old = approval(&core);
        core.send(&json!({"type":"approval_reply","command_id":"stalled","request_id":old["request_id"],"decision":"allow"}));
        work.wait("exited");
        if withdrawn {
            work.touch("withdraw");
            let new = until(&core, |frame| {
                assert_ne!(frame["data"]["outcome"], "accepted", "{frame}");
                frame["kind"] == "approval_request"
            })["data"]
                .clone();
            assert_ne!(old["request_id"], new["request_id"]);
            assert_eq!(new["action"]["input"], replacement);
            work.touch("resume");
            core.send(&json!({"type":"approval_reply","command_id":"replacement","request_id":new["request_id"],"decision":"deny"}));
            status(&core, "replacement", true);
            until(&core, |frame| frame["kind"] == "turn_finished");
            work.close_after_output(&mut core, false);
        } else {
            close(&mut core);
            let mut closed = false;
            until(&core, |frame| {
                if frame["data"]["command_id"] == "stalled" {
                    assert_eq!(frame["data"]["outcome"], "rejected", "{frame}");
                }
                closed |= frame["data"]["command_id"] == "close";
                closed
            });
            work.touch("resume");
            status(&core, "stalled", false);
        }
        finish(core, None, "approval_request");
        assert!(work.records().iter().any(|r| r["completed"] == true));
    }
}

#[test]
fn claude_rejects_a_conflicting_explicit_effort_on_first_launch() {
    let work = Workspace::new();
    let mut steps = initialize(Some("default"));
    steps.extend([
        user("one", "default"),
        init_with_effort("default", "medium"),
        result(),
    ]);
    let mut core = work.open(
        &work.script(steps, "manual", false),
        json!({"effort":"low"}),
    );
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "one", "first");
    finish_effort_mismatch(core);
}

fn finish_effort_mismatch(core: Core) {
    finish_with(core, Some("unsupported_setting"), |frame| {
        if frame["kind"] == "session" {
            assert_ne!(frame["data"]["state"], "attested", "{frame}");
        }
    });
}

#[test]
fn claude_reopen_learns_effort_and_rejects_later_drift() {
    let work = Workspace::new();
    let mut first = initialize(Some("default"));
    first.extend([user("one", "default"), init("default"), result()]);
    let mut core = work.open(
        &work.script_with_effort(first, "manual", false, None),
        json!({"effort":null}),
    );
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "one", "first");
    until(&core, |frame| frame["kind"] == "turn_finished");
    work.wait_for_output(false);

    let stage = |script| {
        write_scenario(
            &work.root.path.join("claude.scenario.json"),
            &script,
            "claude.observations.jsonl",
        );
    };
    let mut second = initialize(Some("plan"));
    second.extend([
        user("two", ID),
        init_with_effort("plan", "medium"),
        result(),
    ]);
    stage(work.script_with_effort(second, "plan", true, None));
    core.send(&json!({"type":"set_mode","command_id":"plan","approval_mode":"plan"}));
    status(&core, "plan", true);
    prompt(&mut core, "two", "second");
    let attested = until(&core, |frame| {
        frame["kind"] == "session" && frame["data"]["state"] == "attested"
    });
    assert_eq!(attested["data"]["approval_mode"], "plan");
    let turn = until(&core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(turn["data"]["outcome"], "completed");
    work.wait_for_output(true);

    // Keep the model and native ID fixed so only the reported effort can fail attestation.
    let mut third = initialize(Some("default"));
    third.extend([
        user("three", ID),
        init_with_effort("default", "high"),
        result(),
    ]);
    stage(work.script_with_effort(third, "manual", true, Some("medium")));
    core.send(&json!({"type":"set_mode","command_id":"ask","approval_mode":"ask"}));
    status(&core, "ask", true);
    prompt(&mut core, "three", "third");
    finish_effort_mismatch(core);
}

#[test]
fn claude_reopen_pins_reported_effort_and_refuses_a_changed_effective_model() {
    let work = Workspace::new();
    let mut steps = initialize(Some("default"));
    steps.extend([
        user("one", "default"),
        init_with_effort("default", "medium"),
        result(),
    ]);
    let mut core = work.open(
        &work.script_with_effort(steps, "manual", false, None),
        json!({"effort":null}),
    );
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "one", "first");
    until(&core, |frame| frame["kind"] == "turn_finished");
    work.wait_for_output(false);

    let mut steps = initialize(Some("plan"));
    steps.pop().unwrap();
    let mut changed = init("plan");
    changed["send"]["model"] = json!("different-model");
    // The failed attestation terminates the handshake before initialize can reply.
    steps.extend([
        json!({"touch":"reopen-initialize-received"}),
        json!({"wait_for_file":"send-reopen-attestation"}),
        changed,
    ]);
    write_scenario(
        &work.root.path.join("claude.scenario.json"),
        &work.script_with_effort(steps, "plan", true, Some("medium")),
        "claude.observations.jsonl",
    );

    core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}));
    work.wait("reopen-initialize-received");
    work.touch("send-reopen-attestation");
    finish(core, Some("unsupported_setting"), "session");
    assert_eq!(
        work.records()
            .iter()
            .filter(|r| r["received"]["type"] == "user")
            .count(),
        1
    );
}

#[test]
fn claude_unsupported_request_retires_a_stalled_approval_with_the_same_id() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.gate("claude-approval-write");
    let mut steps = initialize(Some("default"));
    steps.extend([
        user("hello", "default"),
        init("default"),
        tool(&json!({"file_path":"old.txt"})),
        json!({"wait_for_file":"send-unsupported-replacement"}),
        send(
            json!({"type":"control_request","request_id":TOOL,"request":{"subtype":"future_tool"}}),
        ),
        deny(TOOL),
        result(),
    ]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "hello", "send");
    let old = approval(&core);
    core.send(&json!({"type":"approval_reply","command_id":"stalled","request_id":old["request_id"],"decision":"allow"}));
    work.wait("exited");
    work.touch("send-unsupported-replacement");
    let (mut denied, mut withdrawn, mut notice) = (false, false, false);
    until(&core, |frame| {
        if frame["data"]["command_id"] == "stalled" {
            assert_eq!(frame["data"]["outcome"], "rejected", "{frame}");
            assert_eq!(
                frame["data"]["error"]["reason"], "request_not_pending",
                "{frame}"
            );
            denied = true;
        }
        if frame["kind"] == "approval_resolved" {
            assert_eq!(frame["data"]["request_id"], old["request_id"]);
            assert_eq!(frame["data"]["reason"], "provider_withdrawn");
            withdrawn = true;
        }
        if frame["kind"] == "notice" {
            assert_eq!(
                frame["data"],
                json!({"reason":"unsupported_request","method":"future_tool"})
            );
            notice = true;
        }
        denied && withdrawn && notice
    });
    work.touch("resume");
    until(&core, |frame| frame["kind"] == "turn_finished");
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
    assert!(work.records().iter().any(|r| r["completed"] == true));
}

#[test]
fn claude_early_init_waits_for_the_claim_and_respects_close() {
    if hooks_ignored() {
        return;
    }
    for occupied in [true, false] {
        let mut work = Workspace::new();
        let holder = occupied.then(|| {
            let script = work.script(initialize(Some("default")), "manual", true);
            let core = work.open(
                &script,
                json!({"resume_session_id":ID,"model":"claude-haiku-5-5"}),
            );
            session(&core, "awaiting_attestation", "ask");
            work.wait_for_output(true);
            core
        });

        work.gate("session-writer-claim");
        let mut steps = initialize(Some("default"));
        steps.extend([
            json!({"wait_for_file":"start-early-init"}),
            json!({"stdout":"{\"type\":\"system\",\"subtype\":\"init\","}),
            json!({"touch":"early-init-prefix"}),
            json!({"wait_for_file":"finish-early-init"}),
            json!({"stdout":format!(
                "\"permissionMode\":\"default\",\"cwd\":{},\"session_id\":\"{ID}\",\"model\":\"claude-haiku-5-5\"}}\n",
                json!(work.cwd)
            )}),
        ]);
        let mut contender = work.open(&work.script(steps, "manual", false), json!({}));
        session(&contender, "awaiting_attestation", "ask");
        work.touch("start-early-init");
        work.wait("early-init-prefix");
        prompt(&mut contender, "must never reach Claude", "queued");
        status(&contender, "queued", true);
        work.touch("finish-early-init");
        work.wait_for_output(false);
        work.wait("exited");
        if !occupied {
            close(&mut contender);
            status(&contender, "close", true);
        }
        work.touch("resume");
        finish(
            contender,
            occupied.then_some("session_busy"),
            "approval_request",
        );
        if let Some(mut holder) = holder {
            work.close_after_output(&mut holder, true);
            finish(holder, None, "approval_request");
        }
        assert!(
            !work
                .records()
                .iter()
                .any(|r| r["received"]["type"] == "user")
        );
    }
}

#[test]
fn claude_reopen_refuses_a_retargeted_config_path() {
    if hooks_ignored() {
        return;
    }
    for implicit in [false, true] {
        let mut work = Workspace::new();
        let original = work.root.path.join("original-config");
        let replacement = work.root.path.join("replacement-config");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&replacement).unwrap();
        let alias = if implicit {
            work.implicit_config(false);
            work.root.path.join("home/.claude")
        } else {
            let alias = work.root.path.join("config-alias");
            work.config = Some(alias.clone());
            alias
        };
        super::executable::link_directory(&alias, &original);
        work.gate("claude-store-reopen");
        let mut steps = initialize(Some("default"));
        steps.extend([user("one", "default"), init("default"), result()]);
        let mut core = work.open(&work.script(steps, "manual", false), json!({}));
        session(&core, "awaiting_attestation", "ask");
        prompt(&mut core, "one", "first");
        until(&core, |frame| frame["kind"] == "turn_finished");
        work.wait_for_output(false);

        write_scenario(
            &work.root.path.join("claude.scenario.json"),
            &work.script(initialize(Some("plan")), "plan", true),
            "claude.observations.jsonl",
        );
        core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}));
        work.wait("exited");
        fs::rename(&alias, work.root.path.join("old-config-alias")).unwrap();
        super::executable::link_directory(&alias, &replacement);
        work.touch("resume");
        finish(core, Some("core_error"), "session");

        let records = work.records();
        let launches: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "session" && r.get("argv").is_some())
            .collect();
        assert_eq!(launches.len(), 1);
        let expected = if implicit {
            Value::Null
        } else {
            json!(original)
        };
        assert_eq!(launches[0]["env"]["CLAUDE_CONFIG_DIR"], expected);
    }
}

#[test]
fn claude_reopen_checks_the_config_path_used_after_preflight() {
    if hooks_ignored() {
        return;
    }
    for implicit in [false, true] {
        let mut work = Workspace::new();
        let original = work.root.path.join("original-config");
        let replacement = work.root.path.join("replacement-config");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&replacement).unwrap();
        let alias = if implicit {
            work.implicit_config(false);
            work.root.path.join("home/.claude")
        } else {
            let alias = work.root.path.join("config-alias");
            work.config = Some(alias.clone());
            alias
        };
        super::executable::link_directory(&alias, &original);
        work.gate("claude-reopen-config-checked");
        let mut steps = initialize(Some("default"));
        steps.extend([user("one", "default"), init("default"), result()]);
        let mut core = work.open(&work.script(steps, "manual", false), json!({}));
        session(&core, "awaiting_attestation", "ask");
        prompt(&mut core, "one", "first");
        until(&core, |frame| frame["kind"] == "turn_finished");
        work.wait_for_output(false);

        let mut reopened = initialize(Some("plan"));
        if !implicit {
            reopened.extend([user("two", ID), init("plan"), result()]);
        }
        write_scenario(
            &work.root.path.join("claude.scenario.json"),
            &work.script(reopened, "plan", true),
            "claude.observations.jsonl",
        );
        core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}));
        work.wait("exited");
        fs::rename(&alias, work.root.path.join("old-config-alias")).unwrap();
        super::executable::link_directory(&alias, &replacement);
        work.touch("resume");
        session(&core, "awaiting_attestation", "plan");
        prompt(&mut core, "two", "second");
        if implicit {
            finish(core, Some("core_error"), "approval_request");
        } else {
            until(&core, |frame| frame["kind"] == "turn_finished");
            work.close_after_output(&mut core, true);
            finish(core, None, "approval_request");
        }
        let records = work.records();
        let launch = records
            .iter()
            .rfind(|r| r["kind"] == "session" && r.get("argv").is_some())
            .unwrap();
        let expected = if implicit {
            Value::Null
        } else {
            json!(original)
        };
        assert_eq!(launch["env"]["CLAUDE_CONFIG_DIR"], expected);
        assert_eq!(
            records
                .iter()
                .filter(|r| r["received"]["type"] == "user")
                .count(),
            if implicit { 1 } else { 2 }
        );
    }
}

#[test]
fn claude_inventory_keeps_interactive_when_restricted_discovery_times_out() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    let mut script = work.script(initialize(Some("default")), "manual", false);
    script["help"]["omit"] = json!(["--strict-mcp-config"]);
    let interactive = work.install_candidate("interactive", &script);
    let held = work.install_candidate(
        "held",
        &json!({
            "help":{"before":[{"touch":"waiting"},{"wait_for_file":"release"}]}
        }),
    );
    work.path = Some(
        std::env::join_paths([&interactive, &held])
            .unwrap()
            .into_string()
            .unwrap(),
    );

    let mut core = work.core();
    core.hello();
    core.send(
        &json!({"type":"list_providers","deadline_seconds":2,"include_usage":false,
        "executables":{"codex":[work.root.path.join("absent.exe")]}}),
    );
    work.wait("held/waiting");
    let result = until(&core, |frame| frame["type"] == "finished");
    let entry = &result["providers"][1];
    assert_eq!(entry["compatible"], false);
    assert_eq!(entry["error"]["code"], "timeout");
    assert_eq!(
        entry["features"],
        super::expected_inventory_features("claude", false, super::INTERACTIVE_FEATURES)
    );
    assert!(core.wait_exit(GIVE_UP).unwrap().success());
    let probes = observations(&interactive.join("records.jsonl")).unwrap();
    assert_eq!(
        probes
            .iter()
            .filter(|r| r["argv"] == json!(["--help"]))
            .count(),
        1
    );

    let mut core = work.open(&json!({}), json!({}));
    session(&core, "awaiting_attestation", "ask");
    work.wait(&format!("interactive/{}", output_marker(false)));
    close(&mut core);
    finish(core, None, "approval_request");
}

#[test]
fn claude_close_refuses_held_approval_while_fresh_claim_is_blocked() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.gate("session-claim-file-open");
    let mut steps = initialize(Some("default"));
    steps.extend([
        user("hello", "default"),
        tool(&json!({"file_path":"held.txt"})),
        init("default"),
        deny(TOOL),
    ]);
    steps.extend(interrupt(1));
    steps.push(send(
        json!({"type":"result","subtype":"error_during_execution","is_error":true,
        "terminal_reason":"aborted_tools","session_id":ID}),
    ));
    let mut script = work.script(steps, "manual", false);
    script["session"]["before"] = json!([{"hold_lock":"provider-live"}]);
    let mut core = work.open(&script, json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "hello", "send");
    work.wait("exited");
    let lock = work.root.path.join("provider-live");
    assert!(super::common::lock_held(&lock));
    close(&mut core);
    status(&core, "close", true);
    work.wait_for_output(false);
    finish(core, None, "approval_request");
    assert!(!super::common::lock_held(&lock));
    let observed = work.records();
    assert!(observed.iter().any(|r| r["completed"] == true));
    assert!(
        observed
            .iter()
            .any(|r| r["received"]["response"]["response"]["behavior"] == "deny")
    );
    work.touch("resume");
}

#[test]
fn session_turn_usage_claude_requires_top_level_prompt_attestation() {
    let capture = |text, session| {
        let mut step = user(text, session);
        step["capture"] = json!({"prompt":"/uuid"});
        step
    };
    let reading = |number, input, cache_read, cache_write, output, turns, error| {
        json!({"type":"result", "uuid":format!("result-{number}"), "session_id":ID,
            "user_message_uuid":{"$var":"prompt"}, "is_error":error,
            "subtype":if error {"error_during_execution"} else {"success"},
            "num_turns":turns, "usage":{"input_tokens":input,"cache_read_input_tokens":cache_read,
                "cache_creation_input_tokens":cache_write,"output_tokens":output},
            "modelUsage":{"unused":{"inputTokens":9999}},
        })
    };
    let mut child = reading(1, 900, 800, 700, 600, 5, false);
    child["parent_tool_use_id"] = json!("child");
    let mut replay = reading(2, 900, 800, 700, 600, 5, false);
    replay["isReplay"] = json!(true);
    let mut other = reading(3, 900, 800, 700, 600, 5, false);
    other["user_message_uuid"] = json!("old-prompt");
    let mut no_prompt = reading(6, 90, 80, 70, 60, 5, false);
    no_prompt.as_object_mut().unwrap().remove("user_message_uuid");
    let mut interrupted = reading(7, 0, 0, 0, 0, 1, true);
    interrupted["terminal_reason"] = json!("aborted_streaming");
    let mut steps = initialize(Some("default"));
    steps.extend([
        capture("one", "default"), init("default"), send(child), send(replay), send(other),
        send(reading(4, 15, 20, 7, 6, 2, false)),
        capture("two", ID), init("default"),
        tool(&json!({"file_path":"notes.txt","content":"synthetic"})), deny(TOOL),
        send(reading(4, 999, 999, 999, 999, 9, false)),
        send(reading(5, 2, 30, 0, 10, 1, true)),
        capture("unmatched", ID), init("default"), send(no_prompt),
        capture("/compact", ID), init("default"), send(reading(9, 0, 0, 0, 0, 1, false)),
        capture("interrupt", ID), init("default"),
        json!({"touch":"interrupt-prompt-read"}),
    ]);
    steps.extend(interrupt(5));
    steps.push(send(interrupted));
    let work = Workspace::new();
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    let counts = |input, cached, writes, output, turns| json!({
        "input_tokens":input,"cached_input_tokens":cached,"cache_write_input_tokens":writes,
        "output_tokens":output,"turns":turns,"reasoning_tokens":null,"tool_calls":null,
    });
    for (text, outcome, expected) in [
        ("one", "completed", counts(15, 20, 7, 6, 2)),
        ("two", "failed", counts(2, 30, 0, 10, 1)),
        ("unmatched", "completed", Value::Null),
        ("/compact", "completed", Value::Null),
        ("interrupt", "interrupted", Value::Null),
    ] {
        prompt(&mut core, text, if text == "/compact" { "compact" } else { text });
        if text == "two" {
            // The provider receives this reply only after writer verification.
            let pending = approval(&core);
            core.send(&json!({"type":"approval_reply","command_id":"deny-usage",
                "request_id":pending["request_id"],"decision":"deny"}));
        }
        if text == "interrupt" {
            work.wait("interrupt-prompt-read");
            core.send(&json!({"type":"interrupt","command_id":"stop"}));
        }
        let terminal = until(&core, |frame| frame["kind"] == "turn_finished");
        assert_eq!(terminal["data"]["outcome"], outcome, "{terminal}");
        assert_eq!(terminal["data"]["usage_summary"], expected, "{terminal}");
    }
    work.close_after_output(&mut core, false);
    finish(core, None, "usage");

    let work = Workspace::new();
    let mut steps = initialize(Some("default"));
    steps.extend([capture("resumed", ID), init("default"), send(reading(8, 3, 40, 4, 11, 1, false))]);
    let mut core = work.open(&work.script(steps, "manual", true), json!({"resume_session_id":ID,"model":"claude-haiku-5-5"}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "resumed", "resumed");
    let terminal = until(&core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(terminal["data"]["usage_summary"], counts(3, 40, 4, 11, 1), "{terminal}");
    work.close_after_output(&mut core, true);
    finish(core, None, "usage");
}
