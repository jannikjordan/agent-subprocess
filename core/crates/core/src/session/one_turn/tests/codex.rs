//! Configured Codex App Server startup (UX1) and turn controls (UX2) through `serve`,
//! with a scripted App Server. Expected wire literals are written independently here.

use super::*;

const ID: &str = "00000000-0000-7000-8000-00000000c0de";
const OTHER: &str = "00000000-0000-7000-8000-00000000c0df";
const TURN: &str = "turn-1";
const MODEL: &str = "gpt-6-luna";
const EFFORT: &str = "low";
const PROMPT: &str = "Synthetic\n\"escaped\"";

/// The qualified 0.178.0 launch: strict config plus routing, telemetry and capability pins.
fn argv() -> Value {
    let mut argv = vec![
        json!("app-server"),
        json!("--listen"),
        json!("stdio://"),
        json!("--strict-config"),
    ];
    for pin in [
        "model_provider='openai'",
        "chatgpt_base_url='https://chatgpt.com/backend-api/'",
        "openai_base_url=''",
        "cli_auth_credentials_store='auto'",
        "check_for_update_on_startup=false",
        "analytics.enabled=false",
        "feedback.enabled=false",
        "otel.exporter='none'",
        "otel.trace_exporter='none'",
        "otel.metrics_exporter='none'",
        "features.exec_permission_approvals=false",
        "features.request_permissions_tool=false",
        "features.remote_control=false",
        "features.api_key_model_discovery=false",
        "features.fast_mode=false",
        "features.ultrafast_mode=false",
    ] {
        argv.extend([json!("-c"), json!(pin)]);
    }
    Value::Array(argv)
}

struct Codex {
    case: Case,
    base: PathBuf,
}

impl Codex {
    fn new() -> Self {
        let case = Case::new(success());
        let base = fs::canonicalize(case.root.path()).unwrap();
        fs::create_dir_all(case.home.join(".codex")).unwrap();
        Self { case, base }
    }

    fn cwd(&self) -> String {
        self.case.cwd.to_str().unwrap().to_owned()
    }

    fn script(&self, steps: Vec<Value>) {
        self.scenario("codex-cli 0.178.0", json!({}), steps);
    }

    fn scenario(&self, version: &str, help: Value, steps: Vec<Value>) {
        let scenario = json!({
            "observe":"codex-observed.jsonl", "version":version, "help":help,
            "record_env":["CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED","DO_NOT_TRACK"],
            "session":{"script":steps,"expect_argv":{"equals":argv()}},
        });
        fs::write(self.base.join("codex.json"), scenario.to_string()).unwrap();
    }

    fn request(&self) -> RunFrame {
        let mut request = self.case.request();
        request.provider = Provider::Codex;
        request.selection.model = Some(MODEL.into());
        request.selection.effort = Some(EFFORT.into());
        request.executable = Some(vec![
            crate::evidence::schema_fake_cli().to_str().unwrap().into(),
            self.base.join("codex.json").to_str().unwrap().into(),
        ]);
        request
    }

    async fn run(&self) -> (Value, Vec<Value>) {
        self.case.run(self.request(), self.case.fixture()).await
    }

    fn records(&self) -> Vec<Value> {
        fs::read_to_string(self.base.join("codex-observed.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn methods(&self) -> Vec<String> {
        self.records()
            .iter()
            .filter_map(|r| r["received"]["method"].as_str().map(str::to_owned))
            .collect()
    }

    /// App Server children only; help and version probes are separate invocations.
    fn sessions(&self) -> usize {
        self.records()
            .iter()
            .filter(|r| r["argv"][0] == "app-server" && r["argv"].as_array().unwrap().len() > 2)
            .count()
    }

    fn assert_no_failed_assertions(&self) {
        let records = self.records();
        assert!(
            records.iter().all(|r| r.get("assertion_failed").is_none()),
            "{records:?}"
        );
    }

    fn trusted(&self) -> Value {
        json!({ (self.cwd()): {"trust_level":"trusted"} })
    }

    fn config_read(&self, id: u64, projects: Value) -> [Value; 2] {
        let layer = json!({"name":{"type":"user","file":self.case.home.join(".codex/config.toml")},
            "version":"1","config":{"projects":projects}});
        [
            json!({"expect":{"id":id,"method":"config/read","params":{"cwd":self.cwd(),"includeLayers":false}},"exact":true}),
            json!({"send":{"id":id,"result":{"config":{"projects":projects},"origins":{},"layers":[layer]}}}),
        ]
    }

    /// Initialize through the first trust read: ids 1 to 4.
    fn preflight(&self, account: Value, requirements: Value, projects: Value) -> Vec<Value> {
        let home = fs::canonicalize(self.case.home.join(".codex")).unwrap();
        let mut steps = vec![
            json!({"expect":{"id":1,"method":"initialize","params":{"clientInfo":{
                "name":"agent_subprocess","version":env!("CARGO_PKG_VERSION")
            },"capabilities":{"experimentalApi":true}}},"exact":true}),
            json!({"send":{"$template":"codex.initialize_response","id":1,"result":{"codexHome":home}}}),
            json!({"expect":{"method":"initialized"},"exact":true}),
            json!({"expect":{"id":2,"method":"account/read","params":{"refreshToken":false}},"exact":true}),
            json!({"send":{"id":2,"result":account}}),
            json!({"expect":{"id":3,"method":"configRequirements/read","params":null},"exact":true}),
            json!({"send":{"id":3,"result":{"requirements":requirements}}}),
        ];
        steps.extend(self.config_read(4, projects));
        steps
    }

    fn opened(&self) -> Value {
        let cwd = self.cwd();
        json!({
            "thread":{"id":ID,"cwd":cwd,"ephemeral":true,"path":null,"modelProvider":"openai",
                "environments":[{"environmentId":"local","cwd":cwd,"runtimeWorkspaceRoots":[cwd]}]},
            "cwd":cwd,"model":MODEL,"reasoningEffort":EFFORT,"modelProvider":"openai",
            "serviceTier":null,"instructionSources":["/synthetic/AGENTS.md"],
            "runtimeWorkspaceRoots":[cwd],"activePermissionProfile":null,
            "approvalPolicy":"on-request","approvalsReviewer":"user",
            "sandbox":{"type":"readOnly","networkAccess":false},
        })
    }

    /// The guarded start request: no explicit cwd, read-only, user review, cleared tier.
    fn thread_start(&self, opened: Value) -> Vec<Value> {
        vec![
            json!({"expect":{"id":5,"method":"thread/start","params":{
                "approvalPolicy":"on-request","approvalsReviewer":"user","sandbox":"read-only",
                "runtimeWorkspaceRoots":[self.cwd()],"ephemeral":true,"serviceTier":null,
                "model":MODEL,"config":{"model_reasoning_effort":EFFORT},
            }},"exact":true}),
            json!({"send":{"id":5,"result":opened}}),
        ]
    }

    fn ready(&self, opened: Value) -> Vec<Value> {
        let mut steps = self.preflight(Self::account(), Value::Null, self.trusted());
        steps.extend(self.thread_start(opened));
        steps.extend(self.config_read(6, self.trusted()));
        steps.extend([
            json!({"expect":{"id":7,"method":"collaborationMode/list","params":{}},"exact":true}),
            json!({"send":{"id":7,"result":{"data":[]}}}),
        ]);
        steps
    }

    fn account() -> Value {
        json!({"account":{"type":"chatgpt","planType":"plus"},"requiresOpenaiAuth":true})
    }

    /// A complete run: startup, one prompt, then the given turn traffic and stdin EOF.
    fn turn(&self, traffic: Vec<Value>) -> Vec<Value> {
        let mut steps = self.ready(self.opened());
        steps.extend([
            json!({"expect":{"id":8,"method":"turn/start","params":{
                "threadId":ID,"input":[{"type":"text","text":PROMPT}],"serviceTier":null,
            }},"exact":true}),
            json!({"send":{"id":8,"result":{"turn":{"id":TURN}}}}),
        ]);
        steps.extend(traffic);
        steps.push(json!({"expect_eof":true}));
        steps
    }
}

fn notify(method: &str, params: Value) -> Value {
    json!({"send":{"method":method,"params":params}})
}

fn message(method: &str, id: &str, phase: Option<&str>, text: &str) -> Value {
    let mut item = json!({"type":"agentMessage","id":id,"text":text});
    if let Some(phase) = phase {
        item["phase"] = json!(phase);
    }
    notify(method, json!({"threadId":ID,"turnId":TURN,"item":item}))
}

fn completed(status: &str) -> Value {
    notify(
        "turn/completed",
        json!({"threadId":ID,"turn":{"id":TURN,"status":status}}),
    )
}

fn answer(text: &str) -> Vec<Value> {
    vec![
        message("item/started", "m1", Some("final_answer"), ""),
        notify(
            "item/agentMessage/delta",
            json!({"threadId":ID,"turnId":TURN,"itemId":"m1","delta":"partial"}),
        ),
        message("item/completed", "m1", Some("final_answer"), text),
        completed("completed"),
    ]
}

#[tokio::test]
async fn configured_codex_attests_startup_and_returns_the_final_answer() {
    let codex = Codex::new();
    codex.script(codex.turn(answer("Answer")));
    let (result, events) = codex.run().await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    assert_eq!(result["result"]["text"], "Answer");
    assert_eq!(result["result"]["native_session_id"], Value::Null);
    // Ordinary configured Codex stays on snapshots: no native deltas reach the run.
    assert!(
        events.iter().all(|e| e["kind"] != "answer_delta"),
        "{events:?}"
    );
    codex.assert_no_failed_assertions();
    assert_eq!(codex.sessions(), 1);
    assert_eq!(
        codex.methods(),
        [
            "initialize",
            "initialized",
            "account/read",
            "configRequirements/read",
            "config/read",
            "thread/start",
            "config/read",
            "collaborationMode/list",
            "turn/start"
        ]
    );
    let session = codex
        .records()
        .into_iter()
        .find(|r| r["argv"][0] == "app-server" && r["argv"].as_array().unwrap().len() > 2)
        .unwrap();
    assert_eq!(
        session["env"]["CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED"],
        "1"
    );
    assert_eq!(session["env"]["DO_NOT_TRACK"], "1");
}

#[tokio::test]
async fn configured_codex_screening_refuses_before_any_cli_invocation() {
    let codex = Codex::new();
    codex.script(codex.turn(answer("Answer")));
    fs::write(
        codex.case.home.join(".codex/config.toml"),
        "model_provider = \"private-canary\"\n",
    )
    .unwrap();
    let (result, events) = codex.run().await;
    assert_eq!(
        result["result"]["error"]["code"], "unsupported_setting",
        "{result}"
    );
    assert_eq!(
        result["result"]["error"]["message"],
        "Codex user configuration contains unsupported model_provider in user settings. Remove that setting from this setup or use a clean run; the library will not change your files."
    );
    assert!(!result.to_string().contains("private-canary"));
    assert!(events.is_empty());
    assert!(
        codex.records().is_empty(),
        "no help, version, account or App Server child"
    );
}

#[tokio::test]
async fn configured_codex_rechecks_screening_immediately_before_the_app_server_spawn() {
    let codex = Codex::new();
    // The help probe runs after screening; it creates a screened ordinary source.
    codex.scenario(
        "codex-cli 0.178.0",
        json!({"before":[{"touch":"home/.codex/config.toml"}]}),
        codex.turn(answer("Answer")),
    );
    let (result, _) = codex.run().await;
    assert_eq!(
        result["result"]["error"]["code"], "unsupported_setting",
        "{result}"
    );
    assert!(
        result["result"]["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Codex user configuration changed during this operation."),
        "{result}"
    );
    assert_eq!(codex.sessions(), 0);
}

#[tokio::test]
async fn configured_codex_requires_the_qualified_version_and_strict_config_flag() {
    for (version, help, message) in [
        (
            "codex-cli 0.177.4",
            json!({}),
            "Codex user configuration (permissions=\"user_cli\") requires Codex CLI 0.178.0 or newer. Detected 0.177.4. Upgrade the CLI or select a compatible installation with Client(executables=...).",
        ),
        (
            "codex-cli 0.178.0",
            json!({"omit":["--strict-config"]}),
            "--strict-config",
        ),
    ] {
        let codex = Codex::new();
        codex.scenario(version, help, codex.turn(answer("Answer")));
        let (result, _) = codex.run().await;
        assert_eq!(
            result["result"]["error"]["code"], "unsupported_setting",
            "{result}"
        );
        let text = result["result"]["error"]["message"].as_str().unwrap();
        assert!(text == message || text.contains(message), "{text}");
        assert_eq!(codex.sessions(), 0, "{version}");
    }
}

type Mutation = Box<dyn Fn(&mut Value)>;

/// Each mutation of the start result must stop before any prompt.
#[tokio::test]
async fn configured_codex_startup_attestation_failures_send_zero_turns() {
    let other = "/elsewhere";
    let cases: Vec<(&str, Mutation, &str)> = vec![
        (
            "network omitted",
            Box::new(|o| {
                o["sandbox"]
                    .as_object_mut()
                    .unwrap()
                    .remove("networkAccess");
            }),
            "unsupported_setting",
        ),
        (
            "network null",
            Box::new(|o| o["sandbox"]["networkAccess"] = Value::Null),
            "unsupported_setting",
        ),
        (
            "network on",
            Box::new(|o| o["sandbox"]["networkAccess"] = json!(true)),
            "unsupported_setting",
        ),
        (
            "writable",
            Box::new(
                |o| o["sandbox"] = json!({"type":"workspaceWrite","networkAccess":false,"writableRoots":[],"excludeTmpdirEnvVar":true}),
            ),
            "unsupported_setting",
        ),
        (
            "network replaced",
            Box::new(|o| o["sandbox"] = json!({"type":"readOnly","writableRoots":[]})),
            "unsupported_setting",
        ),
        (
            "extra sandbox field",
            Box::new(|o| o["sandbox"]["writableRoots"] = json!([])),
            "unsupported_setting",
        ),
        (
            "provider",
            Box::new(|o| o["modelProvider"] = json!("other")),
            "subscription_required",
        ),
        (
            "thread provider",
            Box::new(|o| o["thread"]["modelProvider"] = json!("other")),
            "subscription_required",
        ),
        (
            "tier",
            Box::new(|o| o["serviceTier"] = json!("priority")),
            "unsupported_setting",
        ),
        (
            "tier omitted",
            Box::new(|o| {
                o.as_object_mut().unwrap().remove("serviceTier");
            }),
            "unsupported_setting",
        ),
        (
            "sources omitted",
            Box::new(|o| {
                o.as_object_mut().unwrap().remove("instructionSources");
            }),
            "protocol_error",
        ),
        (
            "sources shape",
            Box::new(|o| o["instructionSources"] = json!([17])),
            "protocol_error",
        ),
        (
            "profile omitted",
            Box::new(|o| {
                o.as_object_mut().unwrap().remove("activePermissionProfile");
            }),
            "unsupported_setting",
        ),
        (
            "profile set",
            Box::new(|o| o["activePermissionProfile"] = json!({"id":"x"})),
            "unsupported_setting",
        ),
        (
            "persistent",
            Box::new(|o| o["thread"]["ephemeral"] = json!(false)),
            "unsupported_setting",
        ),
        (
            "path",
            Box::new(|o| o["thread"]["path"] = json!("/rollout")),
            "unsupported_setting",
        ),
        (
            "path omitted",
            Box::new(|o| {
                o["thread"].as_object_mut().unwrap().remove("path");
            }),
            "unsupported_setting",
        ),
        (
            "model",
            Box::new(|o| o["model"] = json!("other-model")),
            "unsupported_setting",
        ),
        (
            "effort",
            Box::new(|o| o["reasoningEffort"] = json!("high")),
            "unsupported_setting",
        ),
        (
            "roots",
            Box::new(move |o| o["runtimeWorkspaceRoots"] = json!([other])),
            "unsupported_setting",
        ),
        (
            "cwd",
            Box::new(move |o| o["cwd"] = json!(other)),
            "unsupported_setting",
        ),
        (
            "reviewer",
            Box::new(|o| o["approvalsReviewer"] = json!("auto_review")),
            "unsupported_setting",
        ),
        (
            "policy",
            Box::new(|o| o["approvalPolicy"] = json!("never")),
            "unsupported_setting",
        ),
        (
            "two environments",
            Box::new(|o| {
                let env = o["thread"]["environments"][0].clone();
                o["thread"]["environments"] = json!([env.clone(), env]);
            }),
            "unsupported_setting",
        ),
        (
            "remote environment",
            Box::new(|o| o["thread"]["environments"][0]["environmentId"] = json!("remote")),
            "unsupported_setting",
        ),
    ];
    for (name, mutate, code) in cases {
        let codex = Codex::new();
        let mut opened = codex.opened();
        mutate(&mut opened);
        let mut steps = codex.preflight(Codex::account(), Value::Null, codex.trusted());
        steps.extend(codex.thread_start(opened));
        // Model and effort are compared after the second trust read.
        steps.extend(codex.config_read(6, codex.trusted()));
        steps.push(json!({"expect_eof":true}));
        codex.script(steps);
        let (result, _) = codex.run().await;
        assert_eq!(result["result"]["status"], "failed", "{name}: {result}");
        assert_eq!(result["result"]["error"]["code"], code, "{name}: {result}");
        assert!(
            !codex.methods().contains(&"turn/start".to_owned()),
            "{name}"
        );
    }
}

#[tokio::test]
async fn configured_codex_rejects_repeated_policy_fields_before_projection() {
    let codex = Codex::new();
    let mut steps = codex.preflight(Codex::account(), Value::Null, codex.trusted());
    let mut start = codex.thread_start(codex.opened());
    start.pop();
    steps.extend(start);
    // The second approvalPolicy would win a last-key parse.
    let line = format!(
        r#"{{"id":5,"result":{}}}"#,
        codex.opened().to_string().replacen(
            r#""approvalPolicy":"on-request""#,
            r#""approvalPolicy":"never","approvalPolicy":"on-request""#,
            1
        )
    );
    steps.extend([json!({"emit_raw":line}), json!({"expect_eof":true})]);
    codex.script(steps);
    let (result, _) = codex.run().await;
    assert_eq!(
        result["result"]["error"]["code"], "protocol_error",
        "{result}"
    );
    assert!(!codex.methods().contains(&"turn/start".to_owned()));
}

#[tokio::test]
async fn configured_codex_refuses_account_requirements_and_experimental_failures() {
    let api_key = json!({"account":{"type":"apiKey"},"requiresOpenaiAuth":true});
    let signed_out = json!({"account":null,"requiresOpenaiAuth":true});
    let scoped = json!({"featureRequirements":{"exec_permission_approvals":true}});
    for (name, account, requirements, code) in [
        ("api key", api_key, Value::Null, "subscription_required"),
        ("signed out", signed_out, Value::Null, "auth_required"),
        (
            "scoped approvals",
            Codex::account(),
            scoped,
            "unsupported_setting",
        ),
    ] {
        let codex = Codex::new();
        let mut steps = codex.preflight(account, requirements, codex.trusted());
        // Requests after the failure point are never answered.
        steps.truncate(if name == "scoped approvals" { 7 } else { 5 });
        steps.push(json!({"expect_eof":true}));
        codex.script(steps);
        let (result, _) = codex.run().await;
        assert_eq!(result["result"]["error"]["code"], code, "{name}: {result}");
        assert!(
            !codex.methods().contains(&"thread/start".to_owned()),
            "{name}"
        );
    }
    let codex = Codex::new();
    let mut steps = codex.ready(codex.opened());
    steps.pop();
    steps.extend([
        json!({"send":{"id":7,"error":{"code":-32600,"message":"experimental api required"}}}),
        json!({"expect_eof":true}),
    ]);
    codex.script(steps);
    let (result, _) = codex.run().await;
    assert_eq!(
        result["result"]["error"]["message"],
        "Codex user configuration (permissions=\"user_cli\") requires experimentalApi on app-server. Use a compatible Codex CLI 0.178.0 or newer."
    );
    assert!(!codex.methods().contains(&"turn/start".to_owned()));
}

#[tokio::test]
async fn configured_codex_requires_existing_unchanged_native_trust() {
    let message = "Codex user configuration requires an already trusted workspace. Review workspace trust in Codex before requesting permissions=\"user_cli\".";
    let untrusted = |codex: &Codex| json!({ (codex.cwd()): {"trust_level":"untrusted"} });
    for name in ["undecided", "untrusted", "changed"] {
        let codex = Codex::new();
        let first = match name {
            "undecided" => json!({}),
            "untrusted" => untrusted(&codex),
            _ => codex.trusted(),
        };
        let mut steps = codex.preflight(Codex::account(), Value::Null, first);
        if name == "changed" {
            steps.extend(codex.thread_start(codex.opened()));
            steps.extend(codex.config_read(6, untrusted(&codex)));
        }
        steps.push(json!({"expect_eof":true}));
        codex.script(steps);
        let (result, _) = codex.run().await;
        assert_eq!(
            result["result"]["error"]["message"], message,
            "{name}: {result}"
        );
        assert_eq!(
            result["result"]["error"]["reason"], "workspace_untrusted",
            "{name}"
        );
        assert!(
            !codex.methods().contains(&"turn/start".to_owned()),
            "{name}"
        );
        // No trust is created: the thread start always omits an explicit cwd.
        assert!(
            codex
                .records()
                .iter()
                .all(|r| r["received"]["params"].get("cwd").is_none()
                    || r["received"]["method"] == "config/read")
        );
    }
}

#[tokio::test]
async fn configured_codex_refuses_early_settings_drift_before_the_prompt() {
    let codex = Codex::new();
    let mut steps = codex.preflight(Codex::account(), Value::Null, codex.trusted());
    let mut start = codex.thread_start(codex.opened());
    let reply = start.pop().unwrap();
    steps.extend(start);
    let cwd = codex.cwd();
    // An update racing the start reply omits the required network flag.
    steps.push(notify("thread/settings/updated", json!({"threadId":ID,"threadSettings":{
        "cwd":cwd,"approvalPolicy":"on-request","approvalsReviewer":"user","activePermissionProfile":null,
        "sandboxPolicy":{"type":"readOnly"},
        "environments":[{"environmentId":"local","cwd":cwd,"runtimeWorkspaceRoots":[cwd]}],
    }})));
    steps.extend([reply, json!({"expect_eof":true})]);
    codex.script(steps);
    let (result, _) = codex.run().await;
    assert_eq!(
        result["result"]["error"]["message"],
        "Codex returned a sandbox outside the requested settings.",
        "{result}"
    );
    assert!(!codex.methods().contains(&"turn/start".to_owned()));
}

#[tokio::test]
async fn configured_codex_applies_the_final_item_rule() {
    let commentary_then_final = vec![
        message("item/completed", "c1", Some("commentary"), "Looking"),
        message("item/completed", "m1", Some("final_answer"), "Final"),
        completed("completed"),
    ];
    let unphased_replay = vec![
        message("item/completed", "m1", None, "Only"),
        message("item/completed", "m1", None, "Only"),
        completed("completed"),
    ];
    let two_unphased = vec![
        message("item/completed", "m1", None, "One"),
        message("item/completed", "m2", None, "Two"),
        completed("completed"),
    ];
    let correction = vec![
        message("item/completed", "m1", Some("final_answer"), "First"),
        message("item/completed", "m1", Some("final_answer"), "Changed"),
        completed("completed"),
    ];
    let other_turn_and_thread = vec![
        notify(
            "item/completed",
            json!({"threadId":ID,"turnId":"turn-2","item":{"type":"agentMessage","id":"x","text":"Stray","phase":"final_answer"}}),
        ),
        notify(
            "item/completed",
            json!({"threadId":OTHER,"turnId":TURN,"item":{"type":"agentMessage","id":"y","text":"Nested","phase":"final_answer"}}),
        ),
        message("item/completed", "m1", Some("final_answer"), "Bound"),
        completed("completed"),
    ];
    let reasoning_only = vec![
        notify(
            "item/completed",
            json!({"threadId":ID,"turnId":TURN,"item":{"type":"reasoning","id":"r1","summary":["Thinking"]}}),
        ),
        completed("completed"),
    ];
    for (name, traffic, text) in [
        (
            "commentary then final",
            commentary_then_final,
            Some("Final"),
        ),
        ("unphased replay", unphased_replay, Some("Only")),
        ("two unphased", two_unphased, None),
        ("correction", correction, None),
        (
            "other turn and thread",
            other_turn_and_thread,
            Some("Bound"),
        ),
        ("reasoning only", reasoning_only, None),
    ] {
        let codex = Codex::new();
        codex.script(codex.turn(traffic));
        let (result, _) = codex.run().await;
        match text {
            Some(text) => {
                assert_eq!(result["result"]["status"], "succeeded", "{name}: {result}");
                assert_eq!(result["result"]["text"], text, "{name}");
            }
            None => {
                assert_eq!(result["result"]["status"], "failed", "{name}: {result}");
                assert_eq!(
                    result["result"]["error"]["code"], "protocol_error",
                    "{name}"
                );
            }
        }
    }
}

#[tokio::test]
async fn configured_codex_accepts_only_a_successful_consistent_completion() {
    let final_item = message("item/completed", "m1", Some("final_answer"), "Final");
    let stray = notify(
        "turn/completed",
        json!({"threadId":ID,"turn":{"id":"turn-2","status":"failed"}}),
    );
    let cases = [
        (
            "failed",
            vec![final_item.clone(), completed("failed")],
            "failed",
        ),
        (
            "interrupted",
            vec![final_item.clone(), completed("interrupted")],
            "failed",
        ),
        (
            "invalid status",
            vec![final_item.clone(), completed("done")],
            "invalid",
        ),
        // A completion for another turn is not this turn's outcome.
        (
            "other turn",
            vec![final_item.clone(), stray, completed("completed")],
            "succeeded",
        ),
    ];
    for (name, traffic, status) in cases {
        let codex = Codex::new();
        codex.script(codex.turn(traffic));
        let (result, _) = codex.run().await;
        match status {
            "invalid" => assert_eq!(
                result["result"]["error"]["message"], "Codex returned an invalid turn outcome.",
                "{name}: {result}"
            ),
            _ => assert_eq!(result["result"]["status"], status, "{name}: {result}"),
        }
    }
    // Missing completion: the App Server exits after the final item.
    let codex = Codex::new();
    let mut steps = codex.turn(vec![final_item]);
    steps.pop();
    steps.push(json!({"exit":0}));
    codex.script(steps);
    let (result, _) = codex.run().await;
    assert_eq!(result["result"]["status"], "failed", "{result}");
}

#[tokio::test]
async fn configured_codex_refuses_requests_outside_command_and_file_approvals() {
    let cwd = Codex::new().cwd();
    let scoped = |extra: Value| {
        let mut params = json!({"threadId":ID,"turnId":TURN,"itemId":"tool-1"});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        params
    };
    let requests = [
        (
            "item/tool/requestUserInput",
            scoped(json!({"questions":[]})),
            json!({"answers":{}}),
        ),
        (
            "item/permissions/requestApproval",
            scoped(json!({"cwd":cwd,"permissions":{}})),
            json!({"permissions":{},"scope":"turn"}),
        ),
        (
            "mcpServer/elicitation/request",
            scoped(json!({})),
            json!({"action":"decline"}),
        ),
    ];
    for (method, params, reply) in requests {
        let codex = Codex::new();
        let mut traffic = vec![
            json!({"send":{"id":"srv-1","method":method,"params":params}}),
            json!({"expect":{"id":"srv-1","result":reply},"exact":true}),
        ];
        traffic.extend(answer("Answer"));
        codex.script(codex.turn(traffic));
        let (result, events) = codex.run().await;
        assert_eq!(
            result["result"]["status"], "succeeded",
            "{method}: {result}"
        );
        assert!(
            events.iter().all(|e| e["kind"] != "approval_request"),
            "{method}"
        );
        codex.assert_no_failed_assertions();
    }
    // Unknown requests and any request before readiness are refused natively.
    let codex = Codex::new();
    let mut steps = codex.preflight(Codex::account(), Value::Null, codex.trusted());
    let reply = steps.pop().unwrap();
    steps.extend([
        json!({"send":{"id":"early","method":"item/commandExecution/requestApproval","params":scoped(json!({"command":"true","cwd":cwd}))}}),
        json!({"expect":{"id":"early","result":{"decision":"decline"}},"exact":true}),
        reply,
    ]);
    let mut rest = codex.turn(vec![
        json!({"send":{"id":"srv-2","method":"x/unknown","params":scoped(json!({}))}}),
        json!({"expect":{"id":"srv-2","error":{"code":-32601}}}),
    ]);
    rest.drain(
        ..codex
            .preflight(Codex::account(), Value::Null, codex.trusted())
            .len(),
    );
    rest.pop();
    steps.extend(rest);
    steps.extend(answer("Answer"));
    steps.push(json!({"expect_eof":true}));
    codex.script(steps);
    let (result, _) = codex.run().await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    codex.assert_no_failed_assertions();
}

fn command_request(cwd: &str) -> Value {
    json!({"send":{"id":"srv-1","method":"item/commandExecution/requestApproval","params":{
        "threadId":ID,"turnId":TURN,"itemId":"cmd-1","command":"echo synthetic","cwd":cwd,
        "environmentId":"local","availableDecisions":["accept","acceptForSession","decline"],
    }}})
}

#[tokio::test]
async fn configured_codex_forwards_a_command_approval_and_writes_the_manual_reply() {
    let codex = Codex::new();
    let mut traffic = vec![
        command_request(&codex.cwd()),
        json!({"expect":{"id":"srv-1","result":{"decision":"accept"}},"exact":true}),
    ];
    traffic.extend(answer("Answer"));
    codex.script(codex.turn(traffic));
    let (result, events) = codex
        .case
        .run_controlled(codex.request(), codex.case.fixture(), vec![], |writer, _, inbound| async move {
            let card = tokio::time::timeout(_BUDGET, async {
                loop {
                    if let Some(event) = writer.take_event_for_one_turn_test()
                        && event["kind"] == "approval_request"
                    {
                        return event;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("forwarded approval card");
            // Lasting grants are removed from configured cards.
            let decisions = card["data"]["decisions"].as_array().unwrap();
            assert!(decisions.contains(&json!("accept")), "{card}");
            assert!(!decisions.contains(&json!("accept_for_session")), "{card}");
            let reply = json!({"type":"approval_reply","request_id":card["data"]["request_id"],"decision":"accept"});
            inbound
                .try_send(Inbound::Command("reply-1".into(), reply.as_object().unwrap().clone()))
                .unwrap();
        })
        .await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    codex.assert_no_failed_assertions();
    assert!(
        events.iter().any(|e| e["kind"] == "approval_resolved"),
        "{events:?}"
    );
}

#[tokio::test]
async fn configured_codex_denies_a_pending_approval_when_the_turn_ends() {
    let codex = Codex::new();
    let mut traffic = vec![command_request(&codex.cwd())];
    traffic.extend(answer("Answer"));
    traffic.push(json!({"expect":{"id":"srv-1","result":{"decision":"decline"}},"exact":true}));
    codex.script(codex.turn(traffic));
    let (result, events) = codex.run().await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    codex.assert_no_failed_assertions();
    let requests = events
        .iter()
        .filter(|e| e["kind"] == "approval_request")
        .count();
    let resolved = events
        .iter()
        .filter(|e| e["kind"] == "approval_resolved")
        .count();
    assert_eq!((requests, resolved), (1, 1), "{events:?}");
}

#[tokio::test]
async fn configured_codex_interrupts_the_turn_on_settings_drift() {
    let codex = Codex::new();
    let cwd = codex.cwd();
    let traffic = vec![
        command_request(&cwd),
        notify(
            "thread/settings/updated",
            json!({"threadId":ID,"threadSettings":{
                "cwd":cwd,"approvalPolicy":"never","approvalsReviewer":"user","activePermissionProfile":null,
                "sandboxPolicy":{"type":"readOnly","networkAccess":false},
                "environments":[{"environmentId":"local","cwd":cwd,"runtimeWorkspaceRoots":[cwd]}],
            }}),
        ),
        // Drift interrupts the turn at once; the pending approval is still denied.
        json!({"expect":{"id":9,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN}},
            "exact":true,"defer":[{"id":"srv-1"}]}),
        json!({"expect":{"id":"srv-1","result":{"decision":"decline"}},"exact":true}),
        json!({"send":{"id":9,"result":{}}}),
        completed("interrupted"),
    ];
    codex.script(codex.turn(traffic));
    let (result, _) = codex.run().await;
    assert_eq!(result["result"]["status"], "failed", "{result}");
    assert_eq!(
        result["result"]["error"]["message"],
        "Codex returned a different approval policy."
    );
    codex.assert_no_failed_assertions();
}

#[tokio::test]
async fn configured_codex_releases_the_store_for_a_following_run() {
    let codex = Codex::new();
    codex.script(codex.turn(answer("First")));
    let (first, _) = codex.run().await;
    assert_eq!(first["result"]["text"], "First", "{first}");
    fs::remove_file(codex.base.join("codex-observed.jsonl")).unwrap();
    codex.script(codex.turn(answer("Second")));
    let (second, _) = codex.run().await;
    assert_eq!(second["result"]["text"], "Second", "{second}");
}
