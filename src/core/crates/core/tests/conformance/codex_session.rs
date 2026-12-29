use super::{
    Core, GIVE_UP, Launch, Line, PathBuf, TempDir, confined_env, fake_override, fs, hooks,
};
use super::{Value, hooks_ignored, json, observations, write_scenario};
use std::time::{Duration, Instant};

#[path = "codex_session/auth_source.rs"]
mod auth_source;
#[path = "codex_session/compaction.rs"]
mod compaction;
#[path = "codex_session/interactions.rs"]
mod interactions;
#[path = "codex_session/turn_usage.rs"]
mod turn_usage;

const ID: &str = "00000000-0000-7000-8000-00000000c0de";
const OTHER_ID: &str = "00000000-0000-7000-8000-00000000c0df";
const TURN_ID: &str = "00000000-0000-7000-8000-0000000000a1";
const MODEL: &str = "gpt-6-luna";
const EFFORT: &str = "low";
const EMPTY_CONFIG: &str = "# Synthetic config\n";

struct Workspace {
    root: TempDir,
    repo: PathBuf,
    cwd: PathBuf,
    home: PathBuf,
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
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
        fs::write(home.join("config.toml"), EMPTY_CONFIG).unwrap();
        Self {
            root,
            repo,
            cwd,
            home,
            env: Vec::new(),
        }
    }

    fn launch(&self) -> Launch {
        Launch {
            env: confined_env(
                &self.root.path,
                None,
                &[
                    ("CODEX_HOME".into(), self.home.to_str().unwrap().into()),
                    ("AS_I3A_INCLUDED".into(), "explicit".into()),
                    ("AS_I3A_EXCLUDED".into(), "synthetic-secret".into()),
                    ("DO_NOT_TRACK".into(), "0".into()),
                ],
            ),
            native_env: self.env.clone(),
            gate: None,
            inherit: None,
        }
    }

    fn start(&self, scenario: &Value, extra: Value) -> Core {
        let executable = fake_override(&self.root.path, "codex", scenario);
        let mut core = Core::start(self.launch());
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

    fn wait(&self, file: &str) {
        assert!(
            super::common::eventually(GIVE_UP, || self.root.path.join(file).exists()),
            "{file}"
        );
    }

    fn touch(&self, file: &str) {
        fs::write(self.root.path.join(file), "").unwrap();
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
            "-c","otel.trace_exporter='none'","-c","otel.metrics_exporter='none'",
            "-c","features.exec_permission_approvals=false","-c","features.request_permissions_tool=false"
        ]}}
    })
}

fn preflight(work: &Workspace, projects: Value) -> Vec<Value> {
    let mut steps = vec![
        json!({"expect":{"id":1,"method":"initialize","params":{"clientInfo":{
            "name":"agent_subprocess","version":env!("CARGO_PKG_VERSION")
        },"capabilities":{"experimentalApi":true}}},"exact":true}),
        json!({"send":{"$template":"codex.initialize_response","id":1,"result":{"codexHome":work.home}}}),
        json!({"expect":{"method":"initialized"},"exact":true}),
    ];
    steps.extend([
        json!({"expect":{"id":2,"method":"configRequirements/read","params":null},"exact":true}),
        json!({"send":{"id":2,"result":{"requirements":null}}}),
    ]);
    steps.extend(config_read(work, projects, 3));
    steps
}

fn config_read(work: &Workspace, projects: Value, id: u64) -> [Value; 2] {
    [
        json!({"expect":{"id":id,"method":"config/read","params":{"cwd":work.cwd,"includeLayers":false}},"exact":true}),
        json!({"send":{"id":id,"result":{
            "config":{"projects":projects,"approval_policy":"never","approvals_reviewer":"auto_review"},
            "origins":{}, "layers":[{"name":{"type":"user","file":work.home.join("config.toml")},"version":"1",
                "config":{"projects":projects,"approval_policy":"never","approvals_reviewer":"auto_review"}}]
        }}}),
    ]
}

fn transport_probe(id: u64) -> [Value; 2] {
    [
        json!({"expect":{"id":id,"method":"collaborationMode/list","params":{}},"exact":true}),
        json!({"send":{"id":id,"result":{"data":[]}}}),
    ]
}

fn expect_thread(work: &Workspace, resume: bool, plan: bool) -> Value {
    let mut params = json!({
        "approvalPolicy":"on-request", "approvalsReviewer":"user",
        "sandbox":if plan {"read-only"} else {"workspace-write"},
        "runtimeWorkspaceRoots":[work.cwd],
        "model":MODEL, "config":{"model_reasoning_effort":EFFORT},
    });
    if !plan {
        params["config"]["sandbox_workspace_write.exclude_tmpdir_env_var"] = json!(true);
    }
    if resume {
        params["cwd"] = json!(work.cwd);
        params["threadId"] = json!(ID);
        params["excludeTurns"] = json!(true);
    }
    json!({"exact":true, "expect":{"id":4, "params":params,
        "method":if resume {"thread/resume"} else {"thread/start"}}})
}

fn local_thread(work: &Workspace) -> Value {
    json!({"id":ID,"cwd":work.cwd,"environments":[{
        "environmentId":"local","cwd":work.cwd,"runtimeWorkspaceRoots":[work.cwd]
    }]})
}

fn loaded_read(thread: Value) -> [Value; 2] {
    [
        json!({"expect":{"id":7,"method":"thread/read","params":{"threadId":ID,"includeTurns":false}},"exact":true}),
        json!({"send":{"id":7,"result":{"thread":thread}}}),
    ]
}

fn resume_checks(work: &Workspace) -> Vec<Value> {
    config_read(work, work.trusted(), 5)
        .into_iter()
        .chain(transport_probe(6))
        .chain(loaded_read(local_thread(work)))
        .collect()
}

fn attested(work: &Workspace, plan: bool) -> Value {
    let sandbox = if plan {
        json!({"type":"readOnly","networkAccess":false})
    } else {
        json!({"type":"workspaceWrite","networkAccess":false,"writableRoots":[],
            "excludeTmpdirEnvVar":true,"excludeSlashTmp":false})
    };
    json!({"id":4,"result":{"thread":local_thread(work),
        "cwd":work.cwd,"model":MODEL,"reasoningEffort":EFFORT,
        "runtimeWorkspaceRoots":[work.cwd],"activePermissionProfile":null,
        "approvalPolicy":"on-request","approvalsReviewer":"user","sandbox":sandbox}})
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
fn codex_refuses_prompts_when_trust_disappears_during_start() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let mut steps = preflight(&work, work.trusted());
    let snapshot = steps.pop().unwrap();
    let trusted = format!(
        "[projects.{}]\ntrust_level = \"trusted\"\n",
        json!(work.cwd)
    );
    fs::write(work.home.join("config.toml"), &trusted).unwrap();
    steps.extend([
        json!({"touch":"config-snapshot"}),
        json!({"wait_for_file":"trust-edited"}),
        snapshot,
        expect_thread(&work, false, false),
        json!({"check_file":{"path":"codex-home/config.toml","contents":EMPTY_CONFIG}}),
        json!({"send":attested(&work, false)}),
    ]);
    steps.extend(config_read(&work, json!({}), 5));
    let mut core = work.start(&script(steps), json!({}));
    work.wait("config-snapshot");
    fs::write(work.home.join("config.toml"), EMPTY_CONFIG).unwrap();
    send(&mut core, "early", "Synthetic prompt");
    work.touch("trust-edited");
    finished(
        core,
        "failed",
        Some("unsupported_setting"),
        Some("workspace_untrusted"),
    );
    assert_eq!(
        fs::read_to_string(work.home.join("config.toml")).unwrap(),
        EMPTY_CONFIG
    );
    assert_eq!(
        work.methods(),
        [
            "initialize",
            "initialized",
            "configRequirements/read",
            "config/read",
            "thread/start",
            "config/read"
        ]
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
        assert_eq!(
            work.methods(),
            [
                "initialize",
                "initialized",
                "configRequirements/read",
                "config/read"
            ]
        );
        assert_eq!(
            fs::read_to_string(work.home.join("config.toml")).unwrap(),
            EMPTY_CONFIG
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
        let mut steps = preflight(&work, projects.clone());
        let mut start = expect_thread(&work, false, false);
        if undecided {
            start["expect"]["params"]["cwd"] = json!(work.cwd);
        }
        steps.push(start);
        let trusted = format!(
            "{EMPTY_CONFIG}[projects.{}]\ntrust_level = \"trusted\"\n",
            json!(work.repo)
        );
        if undecided {
            steps.push(json!({"check_file":{"path":"codex-home/config.toml","contents":EMPTY_CONFIG,"replace":trusted}}));
        }
        let mut reply = attested(&work, false);
        if !undecided {
            reply["result"]["thread"]
                .as_object_mut()
                .unwrap()
                .remove("environments");
        }
        steps.push(json!({"send":reply}));
        steps.extend(config_read(&work, projects, 5));
        steps.extend(transport_probe(6));
        if !undecided {
            steps.extend(loaded_read(local_thread(&work)));
        }
        steps.push(json!({"touch":"attestation-sent"}));
        let mut core = work.start(&script(steps), json!({"trust_workspace":undecided}));
        await_mode(&core, "ask");
        work.wait("attestation-sent");
        command(&mut core, json!({"type":"close","command_id":"close"}));
        finished(core, "closed", None, None);
        assert_eq!(
            fs::read_to_string(work.home.join("config.toml")).unwrap(),
            if undecided { &trusted } else { EMPTY_CONFIG }
        );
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
        let mut core = work.start(&script(steps), extra);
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
            [
                "initialize",
                "initialized",
                "configRequirements/read",
                "config/read",
                method
            ]
        );
    }
}

#[test]
fn codex_resume_classifies_only_the_native_writer_conflict_for_this_id() {
    if hooks_ignored() {
        return;
    }
    let doc = include_str!("../../../../../../docs/protocol/errors.md");
    assert!(
        doc.lines().any(
            |line| line.starts_with("| `session_busy`") && line.contains("native Codex client")
        )
    );
    for (message, rpc_code, code) in [
        (
            format!("thread {ID} already has an active writer"),
            -32600,
            "session_busy",
        ),
        (
            format!("thread {OTHER_ID} already has an active writer"),
            -32600,
            "provider_error",
        ),
        (
            format!("thread {ID} already has an active writer"),
            -32603,
            "provider_error",
        ),
        (
            format!("no rollout found for thread id {ID}"),
            -32600,
            "session_not_found",
        ),
        (
            format!("no rollout found for thread id {OTHER_ID}"),
            -32600,
            "provider_error",
        ),
    ] {
        let work = Workspace::new();
        let mut steps = preflight(&work, work.trusted());
        steps.extend([
            expect_thread(&work, true, false),
            json!({"send":{"id":4,"error":{
                "code":rpc_code,"message":message
            }}}),
        ]);
        let core = work.start(&script(steps), json!({"resume_session_id":ID}));
        finished(core, "failed", Some(code), None);
        assert_eq!(
            work.methods(),
            [
                "initialize",
                "initialized",
                "configRequirements/read",
                "config/read",
                "thread/resume"
            ]
        );
    }
}

#[test]
fn codex_startup_can_close_during_help_or_a_held_trust_lookup() {
    if hooks_ignored() {
        return;
    }
    for stage in [
        "help",
        "help-duplicate",
        "help-overflow",
        "help-overflow-duplicate",
        "trust-close",
        "trust-cancel",
        "trust-timeout",
    ] {
        let mut work = Workspace::new();
        let mut scenario = script(preflight(&work, work.trusted()));
        let help = stage.starts_with("help");
        if help {
            scenario["help"] = json!({"sleep_ms":60000});
        } else {
            work.env.push((
                hooks::EXIT_GATE.into(),
                format!("trust:{}", work.root.path.display()).into(),
            ));
        }
        let mut core = work.start(
            &scenario,
            json!({"startup_timeout_seconds":if help {10} else {2}}),
        );
        let mut help_pid = None;
        if help {
            assert!(super::common::eventually(GIVE_UP, || {
                help_pid = work
                    .records()
                    .iter()
                    .find(|row| row["kind"] == "help")
                    .and_then(|row| row["pid"].as_i64());
                help_pid.is_some()
            }));
        } else {
            work.wait("exited");
        }
        if stage == "trust-timeout" {
            finished(core, "timed_out", Some("timeout"), None);
        } else if stage == "trust-cancel" {
            core.send(&json!({"type":"cancel"}));
            finished(core, "cancelled", Some("cancelled"), None);
        } else {
            let overflowing = stage.contains("overflow");
            let duplicate = stage.ends_with("duplicate");
            if help {
                let id = if duplicate { "close" } else { "pending" };
                send(&mut core, id, "Queued during help");
                if overflowing {
                    let capacity = super::common::runner_seconds("session_queue_frames") as usize;
                    let queued = (1..=capacity).map(|id| {
                        format!("{}\n", json!({"type":"send","command_id":format!("queued-{id}"),"text":"Queued"}))
                    }).collect::<String>();
                    core.send_raw(queued.as_bytes()).unwrap();
                }
            }
            core.send(&json!({"type":"close","command_id":"close"}));
            result(&core, "close", None);
            if duplicate {
                finished(core, "failed", Some("invalid_request"), None);
            } else {
                if help {
                    result(&core, "pending", Some("session_closing"));
                }
                if overflowing {
                    let capacity = super::common::runner_seconds("session_queue_frames") as usize;
                    for id in 1..capacity {
                        result(&core, &format!("queued-{id}"), Some("session_closing"));
                    }
                }
                finished(core, "closed", None, None);
            }
        }
        assert!(
            !work
                .methods()
                .iter()
                .any(|name| name.starts_with("thread/") || name == "turn/start")
        );
        #[cfg(unix)]
        if let Some(pid) = help_pid {
            assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, -1);
        }
    }
}

#[test]
fn codex_refuses_a_child_reporting_another_home_before_thread_open() {
    if hooks_ignored() {
        return;
    }
    for resume in [false, true] {
        let work = Workspace::new();
        let other = work.root.path.join("other-home");
        fs::create_dir(&other).unwrap();
        let mut steps = preflight(&work, work.trusted());
        steps.truncate(3);
        steps[1]["send"]["result"]["codexHome"] = json!(other);
        let extra = if resume {
            json!({"resume_session_id":ID})
        } else {
            json!({})
        };
        let mut core = work.start(&script(steps), extra);
        send(&mut core, "early", "Synthetic prompt");
        finished(core, "failed", Some("core_error"), None);
        assert_eq!(work.methods(), ["initialize", "initialized"]);
    }
}

fn open_trusted(work: &Workspace, reply: Value) -> Vec<Value> {
    let mut steps = preflight(work, work.trusted());
    steps.extend([expect_thread(work, false, false), json!({"send":reply})]);
    steps.extend(config_read(work, work.trusted(), 5));
    steps.extend(transport_probe(6));
    steps
}

#[test]
fn codex_0177_startup_notifications_carry_timestamps() {
    if hooks_ignored() {
        return;
    }
    for (timestamp, valid) in [
        (json!(1765300001000_i64), true),
        (json!("synthetic"), false),
    ] {
        let work = Workspace::new();
        let mut steps = open_trusted(&work, attested(&work, false));
        steps.insert(4, json!({"send":{
            "method":"remoteControl/status/changed","emittedAtMs":timestamp,"params":{"status":"disabled"}
        }}));
        if !valid {
            steps.truncate(5);
        }
        let mut scenario = script(steps);
        scenario["version"] = json!("codex-cli 0.177.0");
        let mut core = work.start(&scenario, json!({}));
        if valid {
            await_mode(&core, "ask");
            command(&mut core, json!({"type":"close","command_id":"close"}));
            finished(core, "closed", None, None);
        } else {
            let frame = read_until(&core, |frame| frame["type"] == "finished");
            let error = &frame["session"]["error"];
            assert_eq!(frame["session"]["status"], "failed");
            assert_eq!(error["code"], "protocol_error");
            assert_eq!(
                error["message"],
                "Codex App Server configRequirements/read returned an invalid JSON-RPC frame."
            );
            assert!(core.wait_exit(GIVE_UP).unwrap().success());
            assert_eq!(
                work.methods(),
                ["initialize", "initialized", "configRequirements/read"]
            );
        }
    }
}

#[test]
fn codex_thread_open_keeps_sqlite_inside_the_claimed_home() {
    if hooks_ignored() {
        return;
    }
    for (source, resume) in [
        ("config", false),
        ("config", true),
        ("env", true),
        ("symlink", true),
        ("managed", false),
        ("managed-inside", false),
        ("inside", false),
        ("inside-env", false),
        ("unforwarded", false),
    ] {
        let mut work = Workspace::new();
        let outside = work.root.path.join("other-sqlite");
        let inside = work.home.join("sqlite");
        fs::create_dir(&outside).unwrap();
        let mut steps = preflight(&work, work.trusted());
        let mut extra = json!({});
        if resume {
            extra["resume_session_id"] = json!(ID);
        }
        let allowed = matches!(
            source,
            "inside" | "inside-env" | "managed-inside" | "unforwarded"
        );
        match source {
            "env" | "unforwarded" => {
                work.env
                    .push(("CODEX_SQLITE_HOME".into(), outside.into_os_string()));
                if source == "env" {
                    extra["env_passthrough"] = json!(["CODEX_SQLITE_HOME"]);
                }
            }
            "inside-env" => {
                fs::create_dir(&inside).unwrap();
                work.env.push((
                    "CODEX_SQLITE_HOME".into(),
                    "../../../codex-home/sqlite".into(),
                ));
                extra["env_passthrough"] = json!(["CODEX_SQLITE_HOME"]);
            }
            "managed" | "managed-inside" => {
                fs::create_dir(&inside).unwrap();
                let (managed, configured) = if allowed {
                    (inside, outside)
                } else {
                    (outside, inside)
                };
                let uri_path = managed
                    .to_str()
                    .unwrap()
                    .replace('\\', "/")
                    .replace(' ', "%20");
                let slash = if cfg!(windows) { "/" } else { "" };
                steps[4]["send"]["result"]["requirements"]["sqliteHome"] =
                    json!(format!("file://{slash}{uri_path}"));
                steps[6]["send"]["result"]["config"]["sqlite_home"] = json!(configured);
            }
            _ => {
                let sqlite = match source {
                    "inside" => {
                        fs::create_dir(&inside).unwrap();
                        inside
                    }
                    "symlink" => {
                        fake_cli::executable::link_directory(&inside, &outside);
                        inside
                    }
                    _ => outside,
                };
                steps[6]["send"]["result"]["config"]["sqlite_home"] = json!(sqlite);
            }
        }
        if allowed {
            steps.extend([
                expect_thread(&work, false, false),
                json!({"send":attested(&work, false)}),
            ]);
            steps.extend(config_read(&work, work.trusted(), 5));
            steps.extend(transport_probe(6));
        }
        let mut core = work.start(&script(steps), extra);
        if allowed {
            await_mode(&core, "ask");
            core.send(&json!({"type":"close","command_id":"close"}));
            finished(core, "closed", None, None);
        } else {
            send(&mut core, "early", "Synthetic prompt");
            finished(core, "failed", Some("unsupported_setting"), None);
            assert!(
                !work
                    .methods()
                    .iter()
                    .any(|name| name.starts_with("thread/") || name == "turn/start")
            );
        }
    }
}

#[test]
fn codex_binds_a_native_default_home_when_it_is_created() {
    if hooks_ignored() {
        return;
    }
    for resume in [false, true] {
        let mut work = Workspace::new();
        work.home = work.root.path.join("elsewhere/.codex");
        fs::create_dir(work.home.parent().unwrap()).unwrap();
        work.env.push(("CODEX_HOME".into(), "".into()));
        let mut steps = open_trusted(&work, attested(&work, false));
        steps.insert(1, json!({"mkdir":"elsewhere/.codex"}));
        let extra = if resume {
            json!({"resume_session_id":ID})
        } else {
            json!({})
        };
        let mut core = work.start(&script(steps), extra);
        if resume {
            finished(core, "failed", Some("session_not_found"), None);
            assert!(!work.home.exists());
        } else {
            await_mode(&core, "ask");
            assert!(work.home.is_dir());
            assert!(
                super::common::claim_directory(&work.root.path)
                    .read_dir()
                    .unwrap()
                    .next()
                    .is_some()
            );
            core.send(&json!({"type":"close","command_id":"close"}));
            finished(core, "closed", None, None);
        }
    }
}

#[test]
fn codex_close_cuts_off_a_send_during_the_store_check() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.env.push((
        hooks::EXIT_GATE.into(),
        format!("store-send:{}", work.root.path.display()).into(),
    ));
    let steps = open_trusted(&work, attested(&work, false));
    let mut core = work.start(&script(steps), json!({}));
    await_mode(&core, "ask");
    send(&mut core, "held", "Synthetic prompt");
    work.wait("exited");
    core.send(&json!({"type":"close","command_id":"close"}));
    result(&core, "close", None);
    read_until(&core, |frame| {
        frame["kind"] == "turn_finished" && frame["data"]["outcome"] == "interrupted"
    });
    finished(core, "closed", None, None);
    assert!(!work.methods().iter().any(|name| name == "turn/start"));
}

fn drift(thread: &str) -> Value {
    json!({"send":{"method":"thread/settings/updated","params":{
        "threadId":thread,"threadSettings":null
    }}})
}

#[test]
fn codex_contract_states_the_write_grant_scope_and_plan_evidence() {
    let contract = include_str!("../../../../../../docs/reference/chat-events.md");
    let facts = contract.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(facts.contains("`grant_root` requests permission to write beneath that root for the rest of the native process"));
    assert!(facts.contains("The core omits `accept_for_session` for this request."));
    assert!(
        facts.contains(
            "Codex plan notifications have fake-CLI coverage and await live verification"
        )
    );
}

#[test]
fn codex_docs_record_warning_cap_and_packaged_modes() {
    let protocol = include_str!("../../../../../../docs/protocol/session-events.md");
    let providers =
        include_str!("../../../../../../docs/reference/chat-sessions.md").replace("\r\n", "\n");
    let facts = protocol.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(facts.contains("`guardian_warning` notice's `message` at 4096 UTF-8 bytes"));
    assert!(protocol.lines().any(|line| line.starts_with("| `notice` |")
        && line.contains("`message` for `guardian_warning`")));
    let codex = include_str!("../../../../../../docs/reference/codex.md");
    let codex = codex.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(codex.contains("start a private `codex app-server --listen stdio://`"));
    assert!(providers.lines().any(|line| {
        line.starts_with("| Codex | `0.177.4` |")
            && line.contains("`auto_review`")
            && line.contains("`full_access`")
    }));
    assert!(providers.contains("Both modes return `unsupported_setting` in 0.5.0."));
    assert!(providers.contains("The library adds no isolation"));
}

#[test]
fn codex_start_revocation_and_partial_write_interrupt() {
    if hooks_ignored() {
        return;
    }
    for stage in ["store-send", "codex-turn-write", "codex-turn-prefix"] {
        let mut work = Workspace::new();
        work.env.push((
            hooks::EXIT_GATE.into(),
            format!("{stage}:{}", work.root.path.display()).into(),
        ));
        let mut steps = open_trusted(&work, attested(&work, false));
        let interrupt = stage == "codex-turn-prefix";
        if interrupt {
            steps.extend([
                turn_start(7, "Held"), json!({"send":{"$template":"codex.turn_response","id":7}}),
                json!({"expect":{"id":8,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN_ID}},"exact":true}),
                json!({"send":{"id":8,"result":{}}}),
                json!({"send":{"$template":"codex.turn_completed","params":{"turn":{"$template":"codex.turn","status":"interrupted"}}}}),
                turn_start(9, "Next"), json!({"send":{"$template":"codex.turn_response","id":9}}),
                json!({"send":{"$template":"codex.turn_completed"}}),
            ]);
        } else {
            steps.extend([json!({"wait_for_file":"exited"}), drift(ID)]);
        }
        let mut core = work.start(&script(steps), json!({}));
        await_mode(&core, "ask");
        send(&mut core, "held", "Held");
        read_until(&core, |frame| frame["kind"] == "turn_started");
        work.wait("exited");
        if interrupt {
            command(
                &mut core,
                json!({"type":"interrupt","command_id":"interrupt"}),
            );
            work.wait("interrupt-held");
            work.touch("resume");
            result(&core, "interrupt", None);
            send(&mut core, "next", "Next");
            read_until(&core, |frame| {
                frame["kind"] == "turn_finished" && frame["data"]["outcome"] == "completed"
            });
            command(&mut core, json!({"type":"close","command_id":"close"}));
            finished(core, "closed", None, None);
        } else {
            if stage == "store-send" {
                read_until(&core, |frame| frame["kind"] == "turn_finished");
            } else {
                work.wait("revoked");
            }
            work.touch("resume");
            finished(core, "failed", Some("unsupported_setting"), None);
            assert!(!work.methods().iter().any(|name| name == "turn/start"));
        }
        assert_eq!(
            work.records()
                .iter()
                .filter(|r| r["kind"] == "session" && r.get("argv").is_some())
                .count(),
            1
        );
    }
}

#[test]
fn codex_binds_early_settings_to_the_opening_thread() {
    if hooks_ignored() {
        return;
    }
    for (resume, id) in [(true, ID), (true, OTHER_ID), (false, ID)] {
        let work = Workspace::new();
        let mut steps = preflight(&work, work.trusted());
        steps.extend([
            expect_thread(&work, resume, false),
            json!({"touch":"opening"}),
            json!({"wait_for_file":"respond"}),
        ]);
        if id == OTHER_ID {
            steps.extend((1..=33).map(|n| drift(&format!("00000000-0000-7000-8000-{n:012x}"))));
        } else {
            steps.push(drift(id));
        }
        steps.push(json!({"send":attested(&work, false)}));
        if id == OTHER_ID {
            steps.extend(resume_checks(&work));
            steps.extend([
                turn_start(8, "Queued"),
                json!({"send":{"$template":"codex.turn_response","id":8}}),
                json!({"send":{"$template":"codex.turn_completed"}}),
            ]);
        }
        let extra = if resume {
            json!({"resume_session_id":ID})
        } else {
            json!({})
        };
        let mut core = work.start(&script(steps), extra);
        work.wait("opening");
        send(&mut core, "queued", "Queued");
        work.touch("respond");
        if id == OTHER_ID {
            read_until(&core, |frame| frame["kind"] == "turn_finished");
            command(&mut core, json!({"type":"close","command_id":"close"}));
            finished(core, "closed", None, None);
        } else {
            finished(core, "failed", Some("unsupported_setting"), None);
        }
        assert_eq!(
            work.methods().iter().any(|name| name == "turn/start"),
            id == OTHER_ID
        );
    }
}

#[test]
fn codex_keeps_the_child_when_null_effort_cannot_be_pinned() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let mut reply = attested(&work, false);
    reply["result"]["reasoningEffort"] = Value::Null;
    let mut steps = open_trusted(&work, reply);
    steps[7]["expect"]["params"]["config"]
        .as_object_mut()
        .unwrap()
        .remove("model_reasoning_effort");
    for (id, text) in [(7, "First"), (8, "Still on the original child")] {
        steps.extend([
            turn_start(id, text),
            json!({"send":{"$template":"codex.turn_response","id":id}}),
            json!({"send":{"$template":"codex.turn_completed"}}),
        ]);
    }
    let mut core = work.start(&script(steps), json!({"effort":null}));
    await_mode(&core, "ask");
    send(&mut core, "first", "First");
    read_until(&core, |frame| frame["kind"] == "turn_finished");
    fs::write(
        work.home.join("config.toml"),
        "model_reasoning_effort = \"high\"\n",
    )
    .unwrap();
    core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}));
    result(&core, "mode", Some("unsupported_operation"));
    send(&mut core, "next", "Still on the original child");
    read_until(&core, |frame| frame["kind"] == "turn_finished");
    core.send(&json!({"type":"close","command_id":"close"}));
    finished(core, "closed", None, None);
    assert!(!work.methods().iter().any(|name| name == "thread/resume"));
}

fn turn_start(id: u64, text: &str) -> Value {
    json!({"expect":{"id":id,"method":"turn/start","params":{"threadId":ID,
        "input":[{"type":"text","text":text}]}},"exact":true})
}

fn send(core: &mut Core, id: &str, text: &str) {
    core.send(&json!({"type":"send","command_id":id,"text":text}));
}

fn result(core: &Core, id: &str, error: Option<&str>) {
    let frame = read_until(core, |frame| {
        frame["kind"] == "command_result" && frame["data"]["command_id"] == id
    });
    assert_eq!(frame["data"]["error"]["code"], json!(error), "{frame}");
}

#[test]
fn codex_mode_reopens_the_same_thread_and_gates_the_next_send() {
    if hooks_ignored() {
        return;
    }
    let doc = include_str!("../../../../../../docs/protocol/sessions.md");
    let facts = doc.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(facts.contains("The turn outcome can still be `completed` if the turn finished as the interrupt arrived"));
    for case in ["model", "effort", "attestation", "identity"] {
        let mut work = Workspace::new();
        let alias = work.root.path.join("home-alias");
        let other = work.root.path.join("other-home");
        fs::create_dir(&other).unwrap();
        fake_cli::executable::link_directory(&alias, &work.home);
        work.env
            .push(("CODEX_HOME".into(), alias.clone().into_os_string()));
        let mut open = expect_thread(&work, false, false);
        let mut extra = json!({});
        for (field, pointer) in [
            ("model", "/expect/params"),
            ("effort", "/expect/params/config"),
        ] {
            if field == case {
                extra[field] = Value::Null;
                open.pointer_mut(pointer)
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .remove(if field == "model" {
                        "model"
                    } else {
                        "model_reasoning_effort"
                    });
            }
        }
        let mut steps = preflight(&work, work.trusted());
        steps.extend([open, json!({"send":attested(&work, false)})]);
        steps.extend(config_read(&work, work.trusted(), 5));
        steps.extend(transport_probe(6));
        steps.extend([
            turn_start(7, "First"),
            json!({"send":{"$template":"codex.turn_completed"}}),
            json!({"send":{"$template":"codex.turn_response","id":7}}),
        ]);
        let mut core = work.start(&script(steps), extra);
        await_mode(&core, "ask");
        core.send(&json!({"type":"set_mode","command_id":"early","approval_mode":"plan"}));
        result(&core, "early", Some("unsupported_operation"));
        send(&mut core, "first", "First");
        read_until(&core, |frame| frame["kind"] == "turn_finished");

        fs::rename(&alias, work.root.path.join("retired-alias")).unwrap();
        fake_cli::executable::link_directory(&alias, &other);
        let mut steps = preflight(&work, work.trusted());
        let mut config = steps.pop().unwrap();
        config["send"]["result"]["config"]["model"] = json!("synthetic-new-default");
        config["send"]["result"]["config"]["model_reasoning_effort"] = json!("high");
        let identity_changed = case == "identity";
        let mismatch = case == "attestation";
        if identity_changed {
            steps.extend([
                json!({"touch":"reopen-attesting"}),
                json!({"wait_for_file":"finish-attestation"}),
                config,
            ]);
        } else {
            steps.extend([
                config,
                expect_thread(&work, true, true),
                json!({"send":{"$template":"codex.command_approval"}}),
                json!({"expect":{"id":0,"result":{"decision":"decline"}},"exact":true}),
                json!({"touch":"reopen-attesting"}),
                json!({"wait_for_file":"finish-attestation"}),
                json!({"send":attested(&work, !mismatch)}),
            ]);
        }
        if !identity_changed && !mismatch {
            let completion = json!({"send":{"$template":"codex.turn_completed"}});
            let reply = if case == "model" {
                json!({"send":{"id":9,"result":{}}})
            } else {
                json!({"send":{"id":9,"error":{"code":-32600,"message":"no active turn to interrupt"}}})
            };
            let race = if case == "model" {
                [reply, completion]
            } else {
                [completion, reply]
            };
            steps.extend(resume_checks(&work));
            steps.extend([turn_start(8, "Next"),
                json!({"send":{"$template":"codex.turn_response","id":8}}),
                json!({"expect":{"id":9,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN_ID}},"exact":true})]);
            steps.extend(race);
            steps.extend([
                turn_start(10, "After interrupt"),
                json!({"send":{"$template":"codex.turn_response","id":10}}),
                json!({"send":{"$template":"codex.turn_completed"}}),
            ]);
        }
        work.replace(&script(steps));
        core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}));
        work.wait("reopen-attesting");
        if identity_changed {
            fs::rename(&work.home, work.root.path.join("retired-home")).unwrap();
            fs::create_dir(&work.home).unwrap();
        } else {
            work.env.clear();
            let rival = work.start(&script(vec![]), json!({"resume_session_id":ID}));
            finished(rival, "failed", Some("session_busy"), None);
        }
        send(&mut core, "next", "Next");
        assert!(core.next_line(Duration::from_millis(100)).is_none());
        assert_eq!(
            work.methods()
                .iter()
                .filter(|method| *method == "turn/start")
                .count(),
            1
        );
        work.touch("finish-attestation");
        if identity_changed || mismatch {
            let code = if identity_changed {
                "core_error"
            } else {
                "unsupported_setting"
            };
            result(&core, "mode", Some(code));
            finished(core, "failed", Some(code), None);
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
            assert!(super::common::eventually(GIVE_UP, || work
                .methods()
                .iter()
                .filter(|method| *method == "turn/start")
                .count()
                == 2));
            core.send(&json!({"type":"interrupt","command_id":"interrupt"}));
            result(&core, "interrupt", None);
            read_until(&core, |f| {
                f["kind"] == "turn_finished" && f["data"]["outcome"] == "completed"
            });
            send(&mut core, "after", "After interrupt");
            result(&core, "after", None);
            read_until(&core, |f| {
                f["kind"] == "turn_finished" && f["data"]["outcome"] == "completed"
            });
            core.send(&json!({"type":"close","command_id":"close"}));
            finished(core, "closed", None, None);
        }
        let records = work.records();
        let mut sessions = records
            .iter()
            .filter(|r| r["kind"] == "session" && r.get("argv").is_some());
        let (first, next) = (sessions.next().unwrap(), sessions.next().unwrap());
        assert_ne!(first["pid"], next["pid"]);
        assert!(sessions.next().is_none());
        assert_eq!(next["env"]["CODEX_HOME"], json!(work.home));
        assert_eq!(
            work.methods().iter().any(|m| m == "thread/resume"),
            !identity_changed
        );
        assert_eq!(
            work.methods().iter().filter(|m| *m == "turn/start").count(),
            if mismatch || identity_changed { 1 } else { 3 }
        );
    }
}

#[test]
fn codex_inventory_and_open_follow_interactive_evidence() {
    for disabled in [false, true] {
        if disabled && hooks_ignored() {
            continue;
        }
        let mut work = Workspace::new();
        if disabled {
            work.env
                .push((hooks::EVIDENCE_OFF.into(), "codex:interactive".into()));
        }
        let fake = json!({
            "version":"codex-cli 0.177.0",
            "account":{"result":{"account":{"type":"chatgpt","planType":"prolite"},"requiresOpenaiAuth":true}}
        });
        let executable = fake_override(&work.root.path, "codex", &fake);
        let mut core = Core::start(work.launch());
        assert!(
            core.hello()["features"]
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
        assert_eq!(
            codex["features"],
            super::expected_inventory_features(
                "codex",
                true,
                if disabled {
                    &[]
                } else {
                    super::INTERACTIVE_FEATURES
                },
            )
        );
        assert!(core.wait_exit(GIVE_UP).unwrap().success());
        for mode in ["ask", "auto_review", "full_access"] {
            let before = work.records().len();
            finished(
                work.start(
                    &script(preflight(&work, json!({}))),
                    json!({"approval_mode":mode,"acknowledge_unrestricted":mode == "full_access"}),
                ),
                "failed",
                Some("unsupported_setting"),
                (!disabled).then_some("workspace_untrusted"),
            );
            let records = work.records();
            if disabled {
                assert_eq!(records.len(), before, "{mode}");
            } else {
                let methods: Vec<_> = records[before..]
                    .iter()
                    .filter_map(|record| record["received"]["method"].as_str())
                    .collect();
                assert_eq!(
                    methods,
                    [
                        "initialize",
                        "initialized",
                        "configRequirements/read",
                        "config/read"
                    ],
                    "{mode}"
                );
            }
        }
    }
}

#[test]
fn codex_evidence_off_refuses_elevated_opens_and_switches() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.env.push((
        hooks::EVIDENCE_OFF.into(),
        "codex:interactive_auto_review,codex:interactive_full_access".into(),
    ));
    let modes = ["auto_review", "full_access"];
    let before = work.records();
    for mode in modes {
        finished(
            work.start(
                &script(vec![]),
                json!({
                    "approval_mode":mode, "acknowledge_unrestricted":mode == "full_access"
                }),
            ),
            "failed",
            Some("unsupported_setting"),
            None,
        );
        assert_eq!(work.records(), before, "Codex {mode} reached the fake");
    }

    let mut steps = preflight(&work, work.trusted());
    steps.insert(4, json!({"touch":"preflight-waiting"}));
    steps.insert(5, json!({"wait_for_file":"release-config-response"}));
    let mut core = work.start(&script(steps), json!({}));
    // Keep the connection open during preflight so the switch reaches validation.
    work.wait("preflight-waiting");
    command(
        &mut core,
        json!({"type":"set_mode","command_id":"plan","approval_mode":"plan"}),
    );
    result(&core, "plan", Some("unsupported_operation"));
    for mode in modes {
        command(
            &mut core,
            json!({"type":"set_mode","command_id":mode,"approval_mode":mode,
            "acknowledge_unrestricted":mode == "full_access"}),
        );
        result(&core, mode, Some("unsupported_setting"));
    }
    command(&mut core, json!({"type":"close","command_id":"close"}));
    finished(core, "closed", None, None);
    assert!(
        work.methods()
            .iter()
            .all(|method| !method.starts_with("thread/"))
    );
}
