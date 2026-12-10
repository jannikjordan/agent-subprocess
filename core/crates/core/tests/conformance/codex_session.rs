use super::{
    Core, GIVE_UP, Launch, Line, PathBuf, TempDir, confined_env, fake_override, fs, hooks,
};
use super::{Value, hooks_ignored, json, observations, write_scenario};
use std::time::{Duration, Instant};

const ID: &str = "00000000-0000-7000-8000-00000000c0de";
const OTHER_ID: &str = "00000000-0000-7000-8000-00000000c0df";
const TURN_ID: &str = "00000000-0000-7000-8000-0000000000a1";
const MODEL: &str = "gpt-6-luna";
const EFFORT: &str = "low";

struct Workspace {
    root: TempDir,
    repo: PathBuf,
    cwd: PathBuf,
    home: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let root = TempDir::new("codex-adapter");
        let repo = root.path.join("repo");
        let cwd = repo.join("parent").join("workspace");
        let home = root.path.join("codex-home");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/test").unwrap();
        fs::create_dir(&home).unwrap();
        fs::write(home.join("config.toml"), "# Synthetic config\n").unwrap();
        Self {
            root,
            repo,
            cwd,
            home,
        }
    }

    fn launch(&self, enable: bool) -> Launch {
        Launch {
            env: confined_env(
                &self.root.path,
                None,
                &[
                    (
                        hooks::INTERACTIVE_PROVIDERS.into(),
                        if enable { "codex" } else { "" }.into(),
                    ),
                    ("CODEX_HOME".into(), self.home.to_str().unwrap().into()),
                    ("AS_I3A_INCLUDED".into(), "explicit".into()),
                    ("AS_I3A_EXCLUDED".into(), "synthetic-secret".into()),
                    ("DO_NOT_TRACK".into(), "0".into()),
                ],
            ),
            native_env: Vec::new(),
            gate: None,
            inherit: None,
        }
    }

    fn start(&self, enable: bool, scenario: &Value, extra: Value) -> Core {
        let executable = fake_override(&self.root.path, "codex", scenario);
        let mut core = Core::start(self.launch(enable));
        core.hello();
        let mut request = json!({
            "type":"open_session", "session_ref":"s1", "provider":"codex",
            "cwd":self.cwd, "permissions":"user_cli", "workspace_trusted":true,
            "approval_mode":"ask", "model":MODEL, "effort":EFFORT, "executable":executable,
            "env_passthrough":["AS_I3A_INCLUDED"], "startup_timeout_seconds":10,
        });
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        core.send(&request);
        core
    }

    fn replace(&self, scenario: &Value) {
        write_scenario(
            &self.root.path.join("codex.scenario.json"),
            scenario,
            "codex.observations.jsonl",
        );
    }

    fn records(&self) -> Vec<Value> {
        observations(&self.root.path.join("codex.observations.jsonl")).unwrap()
    }

    fn methods(&self) -> Vec<String> {
        self.records()
            .into_iter()
            .filter_map(|record| record["received"]["method"].as_str().map(str::to_owned))
            .collect()
    }

    fn trusted(&self) -> Value {
        json!({ (self.cwd.to_str().unwrap()): {"trust_level":"trusted"} })
    }
}

fn script(steps: Vec<Value>) -> Value {
    json!({
        "version":"codex-cli 0.175.0",
        "record_env":["CODEX_HOME","AS_I3A_INCLUDED","AS_I3A_EXCLUDED","DO_NOT_TRACK",
             "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC","CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED"],
        "session":{"script":steps, "expect_argv":{"equals":[
            "app-server","--listen","stdio://","-c","analytics.enabled=false",
            "-c","feedback.enabled=false","-c","otel.exporter='none'",
            "-c","otel.trace_exporter='none'","-c","otel.metrics_exporter='none'"
        ]}}
    })
}

fn preflight(work: &Workspace, projects: Value) -> Vec<Value> {
    vec![
        json!({"expect":{"id":1,"method":"initialize","params":{"clientInfo":{
            "name":"agent_subprocess","version":env!("CARGO_PKG_VERSION")
        }}},"exact":true}),
        json!({"send":{"$template":"codex.initialize_response","id":1}}),
        json!({"expect":{"method":"initialized"},"exact":true}),
        json!({"expect":{"id":2,"method":"config/read","params":{"cwd":work.cwd,"includeLayers":false}},"exact":true}),
        json!({"send":{"id":2,"result":{
            "config":{"projects":projects,"approval_policy":"never","approvals_reviewer":"auto_review"},
            "origins":{}, "layers":[{"name":{"type":"user","file":work.home.join("config.toml")},"version":"1",
                "config":{"projects":projects,"approval_policy":"never","approvals_reviewer":"auto_review"}}]
        }}}),
    ]
}

fn expect_thread(work: &Workspace, resume: bool, plan: bool) -> Value {
    let mut params = json!({
        "cwd":work.cwd, "approvalPolicy":"on-request", "approvalsReviewer":"user",
        "sandbox":if plan {"read-only"} else {"workspace-write"},
        "model":MODEL, "config":{"model_reasoning_effort":EFFORT},
    });
    if !plan {
        params["config"]["sandbox_workspace_write.exclude_tmpdir_env_var"] = json!(true);
    }
    if resume {
        params["threadId"] = json!(ID);
        params["excludeTurns"] = json!(true);
    }
    json!({"exact":true, "expect":{"id":3, "params":params,
        "method":if resume {"thread/resume"} else {"thread/start"}}})
}

fn attested(work: &Workspace, plan: bool) -> Value {
    let sandbox = if plan {
        json!({"type":"readOnly","networkAccess":false})
    } else {
        json!({"type":"workspaceWrite","networkAccess":false,"writableRoots":[],
            "excludeTmpdirEnvVar":true,"excludeSlashTmp":false})
    };
    json!({"id":3,"result":{"thread":{"id":ID,"cwd":work.cwd},
        "cwd":work.cwd,"model":MODEL,"approvalPolicy":"on-request","approvalsReviewer":"user","sandbox":sandbox}})
}

fn read_until(core: &Core, mut predicate: impl FnMut(&Value) -> bool) -> Value {
    let until = Instant::now() + Duration::from_secs(12);
    loop {
        match core.next_line(until.saturating_duration_since(Instant::now())) {
            Some(Line::Frame(frame)) if predicate(&frame) => return frame,
            Some(Line::Frame(frame)) if frame["type"] != "finished" => {}
            other => panic!(
                "missing expected SDK frame, got {other:?}; stderr {}",
                core.stderr_text()
            ),
        }
    }
}

fn finished(mut core: Core, status: &str, code: Option<&str>, reason: Option<&str>) {
    let frame = read_until(&core, |frame| {
        assert_ne!(frame["kind"], "turn_started", "{frame}");
        frame["type"] == "finished"
    });
    assert_eq!(frame["session"]["status"], status, "{frame}");
    assert_eq!(frame["session"]["error"]["code"], json!(code), "{frame}");
    assert_eq!(
        frame["session"]["error"]["reason"],
        json!(reason),
        "{frame}"
    );
    assert!(matches!(core.next_line(GIVE_UP), Some(Line::Eof)));
    assert!(core.wait_exit(GIVE_UP).unwrap().success());
}

fn command(core: &mut Core, frame: Value) {
    core.send(&frame);
}

#[test]
fn codex_leaves_a_trust_change_after_preflight_to_the_native_server() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let mut steps = preflight(&work, work.trusted());
    let snapshot = steps.pop().unwrap();
    steps.extend([
        json!({"touch":"config-snapshot"}),
        json!({"wait_for_file":"trust-edited"}),
        snapshot,
        expect_thread(&work, false, false),
        json!({"send":attested(&work, false)}),
    ]);
    let mut core = work.start(true, &script(steps), json!({}));
    assert!(super::common::eventually(GIVE_UP, || work
        .root
        .path
        .join("config-snapshot")
        .exists()));
    let updated = format!(
        "[projects.{}]\ntrust_level = \"untrusted\"\n",
        json!(work.cwd)
    );
    fs::write(work.home.join("config.toml"), &updated).unwrap();
    fs::write(work.root.path.join("trust-edited"), "").unwrap();
    await_mode(&core, "ask");
    command(&mut core, json!({"type":"close","command_id":"close"}));
    finished(core, "closed", None, None);
    assert_eq!(
        fs::read_to_string(work.home.join("config.toml")).unwrap(),
        updated
    );
    assert_eq!(
        work.methods(),
        ["initialize", "initialized", "config/read", "thread/start"]
    );
}

fn await_mode(core: &Core, mode: &str) {
    read_until(core, |frame| {
        frame["kind"] == "session"
            && frame["data"]["approval_mode"] == mode
            && frame["data"]["state"] == "attested"
            && frame["data"]["native_session_id"] == ID
            && frame["data"]["model"] == MODEL
    });
}

#[test]
fn codex_trust_refusals_end_at_config_read() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let root = work.repo.to_str().unwrap();
    let cwd = work.cwd.to_str().unwrap();
    let parent = work.cwd.parent().unwrap().to_str().unwrap();
    for (projects, opt_in) in [
        (
            json!({root: {"trust_level":"trusted"}, cwd: {"trust_level":"untrusted"}}),
            true,
        ),
        (json!({parent: {"trust_level":"trusted"}}), false),
        (json!({}), false),
    ] {
        let mut core = work.start(
            true,
            &script(preflight(&work, projects)),
            json!({"trust_workspace":opt_in}),
        );
        command(
            &mut core,
            json!({"type":"send","command_id":"early","text":"Synthetic prompt"}),
        );
        finished(
            core,
            "failed",
            Some("unsupported_setting"),
            Some("workspace_untrusted"),
        );
        assert_eq!(work.methods(), ["initialize", "initialized", "config/read"]);
        assert_eq!(
            fs::read_to_string(work.home.join("config.toml")).unwrap(),
            "# Synthetic config\n"
        );
        fs::remove_file(work.root.path.join("codex.observations.jsonl")).unwrap();
    }
}

#[test]
fn codex_argv_env_and_attestation_preserve_the_requested_model_and_effort() {
    if hooks_ignored() {
        return;
    }
    for undecided in [false, true] {
        let work = Workspace::new();
        let projects = if undecided {
            json!({})
        } else {
            json!({(work.repo.to_str().unwrap()):{"trust_level":"untrusted"},
                (work.cwd.to_str().unwrap()):{"trust_level":"trusted"}})
        };
        let mut steps = preflight(&work, projects);
        steps.push(expect_thread(&work, false, false));
        if undecided {
            // Only the fake server records its native trust side effect.
            steps.push(json!({"touch":"codex-home/native-trust-write"}));
        }
        steps.push(json!({"send":attested(&work, false)}));
        let mut core = work.start(true, &script(steps), json!({"trust_workspace":undecided}));
        await_mode(&core, "ask");
        command(&mut core, json!({"type":"close","command_id":"close"}));
        finished(core, "closed", None, None);
        assert_eq!(work.home.join("native-trust-write").exists(), undecided);
        let records = work.records();
        let env = &records
            .iter()
            .find(|r| r["kind"] == "session" && r.get("argv").is_some())
            .unwrap()["env"];
        assert_eq!(
            env,
            &json!({
                "CODEX_HOME":work.home, "AS_I3A_INCLUDED":"explicit","AS_I3A_EXCLUDED":null,
                "DO_NOT_TRACK":"1", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC":"1",
                "CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED":"1"
            })
        );
    }
}

#[test]
fn codex_attestation_refuses_settings_and_captured_workspace_mismatches() {
    if hooks_ignored() {
        return;
    }
    for (pointer, value, code) in [
        (
            "/result/sandbox/networkAccess",
            json!(true),
            "unsupported_setting",
        ),
        (
            "/result/approvalPolicy",
            json!("never"),
            "unsupported_setting",
        ),
        (
            "/result/approvalsReviewer",
            json!("auto_review"),
            "unsupported_setting",
        ),
        ("/result/cwd", json!("wrong"), "unsupported_setting"),
        ("/result/thread/cwd", json!("wrong"), "permission_denied"),
    ] {
        let work = Workspace::new();
        let resume = code == "permission_denied";
        let mut reply = attested(&work, false);
        *reply.pointer_mut(pointer).unwrap() = value;
        let mut steps = preflight(&work, work.trusted());
        steps.extend([expect_thread(&work, resume, false), json!({"send":reply})]);
        let extra = if resume {
            json!({"resume_session_id":ID})
        } else {
            json!({})
        };
        let mut core = work.start(true, &script(steps), extra);
        command(
            &mut core,
            json!({"type":"send","command_id":"early","text":"Synthetic prompt"}),
        );
        finished(core, "failed", Some(code), None);
        let method = if resume {
            "thread/resume"
        } else {
            "thread/start"
        };
        assert_eq!(
            work.methods(),
            ["initialize", "initialized", "config/read", method]
        );
    }
}

#[test]
fn codex_resume_classifies_only_the_native_writer_conflict_for_this_id() {
    if hooks_ignored() {
        return;
    }
    for (id, rpc_code, code) in [
        (ID, -32600, "session_busy"),
        (OTHER_ID, -32600, "provider_error"),
        (ID, -32603, "provider_error"),
    ] {
        let work = Workspace::new();
        let mut steps = preflight(&work, work.trusted());
        steps.extend([
            expect_thread(&work, true, false),
            json!({"send":{"id":3,"error":{
                "code":rpc_code,"message":format!("thread {id} already has an active writer")
            }}}),
        ]);
        let core = work.start(true, &script(steps), json!({"resume_session_id":ID}));
        finished(core, "failed", Some(code), None);
        assert_eq!(
            work.methods(),
            ["initialize", "initialized", "config/read", "thread/resume"]
        );
    }
}

#[test]
fn codex_mode_reopens_the_same_thread_and_gates_the_next_send() {
    if hooks_ignored() {
        return;
    }
    for mismatch in [false, true] {
        let work = Workspace::new();
        let mut steps = preflight(&work, work.trusted());
        steps.extend([
            expect_thread(&work, false, false),
            json!({"send":attested(&work, false)}),
            json!({"expect":{"id":4,"method":"turn/start","params":{"threadId":ID,
                "input":[{"type":"text","text":"First"}]}},"exact":true}),
            json!({"send":{"$template":"codex.turn_completed"}}),
            json!({"send":{"$template":"codex.turn_response","id":4}}),
        ]);
        let mut core = work.start(true, &script(steps), json!({}));
        await_mode(&core, "ask");
        command(
            &mut core,
            json!({"type":"send","command_id":"first","text":"First"}),
        );
        read_until(&core, |frame| {
            frame["kind"] == "turn_finished" && frame["data"]["outcome"] == "completed"
        });
        let mut steps = preflight(&work, work.trusted());
        steps.extend([
            expect_thread(&work, true, true),
                json!({"send":{"$template":"codex.command_approval"}}),
                json!({"expect":{"id":0,"error":{"code":-32601,"message":"Method not found"}},"exact":true}),
                json!({"touch":"reopen-attesting"}),
            json!({"wait_for_file":"finish-attestation"}),
            json!({"send":attested(&work, !mismatch)}),
        ]);
        if !mismatch {
            steps.extend([
                json!({"expect":{"id":4,"method":"turn/start","params":{"threadId":ID,
                    "input":[{"type":"text","text":"Next"}]}},"exact":true}),
                json!({"send":{"$template":"codex.turn_response","id":4}}),
                json!({"expect":{"id":5,"method":"turn/interrupt","params":{"threadId":ID,
                    "turnId":TURN_ID}},"exact":true}),
                json!({"send":{"method":"turn/completed","params":{"threadId":ID,
                    "turn":{"id":TURN_ID,"items":[],"status":"interrupted"}}}}),
                json!({"send":{"id":5,"result":{}}}),
            ]);
        }
        work.replace(&script(steps));
        command(
            &mut core,
            json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}),
        );
        assert!(super::common::eventually(GIVE_UP, || work
            .root
            .path
            .join("reopen-attesting")
            .exists()));
        command(
            &mut core,
            json!({"type":"send","command_id":"next","text":"Next"}),
        );
        assert!(core.next_line(Duration::from_millis(100)).is_none());
        assert_eq!(
            work.methods()
                .iter()
                .filter(|method| *method == "turn/start")
                .count(),
            1
        );
        fs::write(work.root.path.join("finish-attestation"), "").unwrap();
        if mismatch {
            read_until(&core, |frame| {
                assert_ne!(frame["kind"], "session", "{frame}");
                frame["data"]["command_id"] == "mode"
                    && frame["data"]["error"]["code"] == "unsupported_setting"
            });
            finished(core, "failed", Some("unsupported_setting"), None);
        } else {
            let mut mode = false;
            let mut accepted = false;
            read_until(&core, |frame| {
                assert_ne!(frame["kind"], "approval_request", "{frame}");
                mode |= frame["kind"] == "session"
                    && frame["data"]["approval_mode"] == "plan"
                    && frame["data"]["state"] == "attested"
                    && frame["data"]["native_session_id"] == ID;
                accepted |=
                    frame["data"]["command_id"] == "mode" && frame["data"]["outcome"] == "accepted";
                mode && accepted
            });
            command(
                &mut core,
                json!({"type":"interrupt","command_id":"interrupt"}),
            );
            read_until(&core, |frame| {
                frame["kind"] == "turn_finished" && frame["data"]["outcome"] == "interrupted"
            });
            command(&mut core, json!({"type":"close","command_id":"close"}));
            finished(core, "closed", None, None);
        }
        let records = work.records();
        let pids: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "session" && r.get("argv").is_some())
            .map(|r| &r["pid"])
            .collect();
        assert_eq!(pids.len(), 2);
        assert_ne!(pids[0], pids[1]);
        assert_eq!(
            work.methods().iter().filter(|m| *m == "turn/start").count(),
            if mismatch { 1 } else { 2 }
        );
    }
}

#[test]
fn codex_inventory_and_open_keep_interactive_off_without_the_debug_hook() {
    let work = Workspace::new();
    let fake = json!({
        "version":"codex-cli 0.175.0",
        "account":{"result":{"account":{"type":"chatgpt","planType":"prolite"},"requiresOpenaiAuth":true}}
    });
    let executable = fake_override(&work.root.path, "codex", &fake);
    let mut core = Core::start(work.launch(false));
    assert!(
        !core.hello()["features"]
            .as_array()
            .unwrap()
            .contains(&json!("interactive"))
    );
    core.send(
        &json!({"type":"list_providers","deadline_seconds":10,"include_usage":false,
        "executables":{"codex":executable,"claude":[work.root.path.join("absent.exe")]}}),
    );
    let result = read_until(&core, |frame| frame["type"] == "finished");
    let codex = &result["providers"][0];
    assert_eq!(codex["provider"], "codex");
    assert_eq!(codex["compatible"], true, "{codex}");
    assert!(
        !codex["features"]
            .as_array()
            .is_some_and(|features| features.contains(&json!("interactive")))
    );
    assert!(core.wait_exit(GIVE_UP).unwrap().success());
    let before = work.records();
    finished(
        work.start(hooks_ignored(), &fake, json!({})),
        "failed",
        Some("unsupported_setting"),
        None,
    );
    assert_eq!(work.records(), before);
    if !hooks_ignored() {
        finished(
            work.start(true, &script(preflight(&work, json!({}))), json!({})),
            "failed",
            Some("unsupported_setting"),
            Some("workspace_untrusted"),
        );
        assert_eq!(work.methods(), ["initialize", "initialized", "config/read"]);
    }
}
