//! Configured Codex App Server startup (UX1) and turn controls (UX2) through `serve`,
//! with a scripted App Server. Expected wire literals are written independently here.

use super::*;
use fake_cli::session::codex_path_uri;

const ID: &str = "00000000-0000-7000-8000-00000000c0de";
const OTHER: &str = "00000000-0000-7000-8000-00000000c0df";
const TURN: &str = "turn-1";
const MODEL: &str = "gpt-6-luna";
const EFFORT: &str = "low";
const PROMPT: &str = "Synthetic\n\"escaped\"";

#[test]
fn configured_fixture_pins_codex_store_independently_of_profile() {
    let codex = Codex::new();
    let mut fixture = codex.case.fixture();
    let other = codex.base.join("other-profile");
    fs::create_dir(&other).unwrap();
    for key in ["HOME", "USERPROFILE"] {
        fixture
            .environment
            .insert(key.into(), other.clone().into_os_string());
    }
    let environment: Vec<_> = fixture.environment.into_iter().collect();
    let selected = Provider::Codex
        .store(&environment, &codex.case.cwd)
        .unwrap();
    let expected = crate::platform::resolve(&codex.case.home.join(".codex")).unwrap();
    // App Server expectations use the same path spelling as OpenSession.
    assert_eq!(
        codex.case.cwd,
        crate::platform::resolve(&codex.case.cwd).unwrap()
    );
    assert_eq!(codex.base, crate::platform::resolve(&codex.base).unwrap());
    assert_eq!(codex.case.home.join(".codex"), expected);
    assert_eq!(crate::platform::resolve(&selected).unwrap(), expected);
    let store = crate::claims::Store::new(Provider::Codex, Some(selected));
    store.bind(false, false).unwrap();
    store.verify_reported(&expected).unwrap();
}

/// Keep setup failures actionable without dropping the store identity checks.
#[tokio::test]
async fn configured_codex_missing_home_reports_setup_failure() {
    for persistent in [false, true] {
        // Windows derives implicit home from the real account, so its fixture
        // must select the synthetic store explicitly through CODEX_HOME.
        #[cfg(windows)]
        let homes = [false];
        #[cfg(not(windows))]
        let homes = [false, true];
        for implicit in homes {
            for signed_out in [false, true] {
                let codex = Codex::new();
                // Build from a canonical parent, including Windows verbatim paths.
                let home = codex.case.home.join(".codex");
                let account = if signed_out {
                    json!({"account":null,"requiresOpenaiAuth":true})
                } else {
                    Codex::account()
                };
                let mut steps = codex.preflight(account, Value::Null, codex.trusted());
                steps.truncate(5);
                steps.push(json!({"expect_eof":true}));
                codex.script(steps);
                fs::remove_dir(&home).unwrap();
                let mut fixture = codex.case.fixture();
                if implicit {
                    fixture
                        .environment
                        .remove(std::ffi::OsStr::new("CODEX_HOME"));
                }
                let mut request = codex.request();
                request.persistent = persistent;
                let (result, _) = codex.case.run(request, fixture).await;
                let error = &result["result"]["error"];
                let expected = if persistent {
                    "unsupported_setting"
                } else if implicit && signed_out {
                    "auth_required"
                } else {
                    "auth_check_failed"
                };
                assert_eq!(
                    error["code"], expected,
                    "persistent={persistent}, implicit={implicit}, signed_out={signed_out}: {result}"
                );
                if expected == "auth_check_failed" {
                    assert!(error["message"].as_str().unwrap().contains("CODEX_HOME"));
                    assert!(error["message"].as_str().unwrap().contains("codex login"));
                }
                assert!(
                    !home.exists(),
                    "the core must not initialize provider state"
                );
                assert!(!codex.methods().contains(&"thread/start".to_owned()));
                if persistent {
                    assert!(error["message"].as_str().unwrap().contains("ephemeral"));
                }
                assert_eq!(codex.sessions(), usize::from(implicit && !persistent));
                codex.assert_no_failed_assertions();
            }
        }
    }
}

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
        let base = crate::platform::resolve(case.root.path()).unwrap();
        crate::platform::create_private_directory(&case.home.join(".codex")).unwrap();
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
        let home = crate::platform::resolve(&self.case.home.join(".codex")).unwrap();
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
            "serviceTier":"priority","instructionSources":["/synthetic/AGENTS.md"],
            "runtimeWorkspaceRoots":[cwd],"activePermissionProfile":null,
            "approvalPolicy":"on-request","approvalsReviewer":"user",
            "sandbox":{"type":"readOnly","networkAccess":false},
        })
    }

    /// The guarded start request: no explicit cwd, read-only, user review, inherited tier.
    fn thread_start(&self, opened: Value) -> Vec<Value> {
        vec![
            json!({"expect":{"id":5,"method":"thread/start","params":{
                "approvalPolicy":"on-request","approvalsReviewer":"user","sandbox":"read-only",
                "runtimeWorkspaceRoots":[self.cwd()],"ephemeral":true,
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
                "threadId":ID,"input":[{"type":"text","text":PROMPT}],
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

fn token_usage(thread: &str, turn: &str, total: Value) -> Value {
    notify("thread/tokenUsage/updated", json!({
        "threadId":thread, "turnId":turn,
        "tokenUsage":{"total":total,"last":{"inputTokens":9999}},
    }))
}

#[tokio::test]
async fn configured_codex_usage_correlates_early_and_late_snapshots() {
    for baseline_known in [false, true] {
        let codex = Codex::new();
        let sample = |input: u64, output: Value| {
            token_usage(ID, TURN, json!({"inputTokens":input,"outputTokens":output}))
        };
        let mut traffic = answer("Answer");
        traffic.insert(0, token_usage(OTHER, TURN, json!({"inputTokens":99})));
        traffic.insert(1, token_usage(ID, "wrong-turn", json!({"inputTokens":99})));
        traffic.insert(2, sample(6, json!(null)));
        traffic.insert(3, sample(6, json!(null)));
        traffic.insert(4, sample(3, json!(0)));
        let mut steps = codex.turn(traffic);
        if baseline_known {
            steps.iter_mut().find(|step| step["send"]["result"]["thread"]["id"] == ID)
                .unwrap()["send"]["result"]["thread"]["turns"] = json!([]);
        }
        let start = steps.iter().position(|step| step["send"]["result"]["turn"]["id"] == TURN).unwrap();
        steps.insert(start, sample(5, json!(0)));
        steps.push(sample(7, json!(2)));
        steps.push(token_usage(ID, "wrong-turn", json!({"inputTokens":99})));
        codex.script(steps);
        let mut request = codex.request();
        request.run_usage = true;
        let (result, frames) = codex.case.run(request, codex.case.fixture()).await;
        assert_eq!(result["result"]["status"], "succeeded", "{result}");
        assert_eq!(result["result"]["auth_source"], "subscription");
        assert_eq!(result["result"]["usage"], Value::Null);
        let usage = &result["result"]["usage_summary"];
        assert_eq!(usage["turns"], 1);
        assert_eq!(usage["input_tokens"], if baseline_known { json!(7) } else { Value::Null });
        assert_eq!(usage["output_tokens"], if baseline_known { json!(2) } else { Value::Null });
        let readings: Vec<_> = frames.iter().filter(|frame| frame["kind"] == "usage")
            .map(|frame| &frame["usage_summary"]).collect();
        if baseline_known {
            assert_eq!(readings.iter().map(|sample| sample["input_tokens"].as_u64()).collect::<Vec<_>>(),
                       [Some(5), Some(6), None, None, Some(7)], "{frames:?}");
            assert_eq!(readings[0]["output_tokens"], 0);
            assert!(readings[1]["output_tokens"].is_null());
        } else {
            assert_eq!(readings.len(), 1);
        }
        codex.assert_no_failed_assertions();
    }
}

#[tokio::test]
async fn configured_codex_completion_without_a_final_increment_clears_live_counts() {
    for replay in [false, true] {
        let codex = Codex::new();
        let sample = token_usage(ID, TURN, json!({"inputTokens":8, "outputTokens":0}));
        let mut traffic = answer("Answer");
        traffic.insert(0, sample.clone());
        let mut steps = codex.turn(traffic);
        steps.iter_mut().find(|step| step["send"]["result"]["thread"]["id"] == ID)
            .unwrap()["send"]["result"]["thread"]["turns"] = json!([]);
        if replay {
            steps.push(sample);
        }
        codex.script(steps);
        let mut request = codex.request();
        request.run_usage = true;
        let (result, frames) = codex.case.run(request, codex.case.fixture()).await;
        assert_eq!(result["result"]["status"], "succeeded", "{result}");
        let summary = &result["result"]["usage_summary"];
        assert_eq!(summary["turns"], 1);
        assert!(summary["input_tokens"].is_null());
        assert!(summary["output_tokens"].is_null());
        assert!(frames.iter().any(|frame| frame["usage_summary"]["input_tokens"] == 8));
        assert_eq!(frames.iter().filter(|frame| frame["kind"] == "usage").last().unwrap()["usage_summary"], *summary);
        codex.assert_no_failed_assertions();
    }
}

#[tokio::test]
async fn configured_codex_only_finalizes_fields_with_evidence_after_completion() {
    let codex = Codex::new();
    let sample = |input, output| {
        token_usage(ID, TURN, json!({"inputTokens":input, "outputTokens":output}))
    };
    let mut traffic = answer("Answer");
    traffic.insert(0, sample(8, 2));
    let mut steps = codex.turn(traffic);
    steps.iter_mut().find(|step| step["send"]["result"]["thread"]["id"] == ID)
        .unwrap()["send"]["result"]["thread"]["turns"] = json!([]);
    steps.extend([sample(8, 1), sample(8, 3)]);
    codex.script(steps);
    let mut request = codex.request();
    request.run_usage = true;
    let (result, frames) = codex.case.run(request, codex.case.fixture()).await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    let summary = &result["result"]["usage_summary"];
    assert_eq!(summary["turns"], 1);
    assert!(summary["input_tokens"].is_null());
    assert_eq!(summary["output_tokens"], 3);
    let final_readings: Vec<_> = frames.iter()
        .filter_map(|frame| frame.get("usage_summary"))
        .filter(|reading| reading["turns"] == 1)
        .collect();
    assert_eq!(final_readings.len(), 2, "{frames:?}");
    assert!(final_readings[0]["output_tokens"].is_null());
    assert_eq!(final_readings[1], summary);
    codex.assert_no_failed_assertions();
}

#[tokio::test]
async fn configured_codex_late_sample_replaces_omitted_fields() {
    for (failed, late) in [(false, true), (true, true), (true, false)] {
        let codex = Codex::new();
        let mut traffic = answer("Answer");
        traffic.insert(0, token_usage(ID, TURN, json!({"inputTokens":8, "outputTokens":2})));
        let mut steps = codex.turn(traffic);
        steps.iter_mut().find(|step| step["send"]["result"]["thread"]["id"] == ID)
            .unwrap()["send"]["result"]["thread"]["turns"] = json!([]);
        if late {
            steps.extend([
                token_usage(ID, TURN, json!({"outputTokens":3})),
                token_usage(ID, TURN, json!({"inputTokens":9, "outputTokens":3})),
            ]);
            steps.extend((10..=50).map(|input| {
                token_usage(ID, TURN, json!({"inputTokens":input, "outputTokens":3}))
            }));
            steps.extend([
                token_usage(ID, TURN, json!({"outputTokens":3})),
                token_usage(ID, TURN, json!({"inputTokens":51})),
                token_usage(ID, TURN, json!({"outputTokens":3})),
                token_usage(ID, TURN, json!({"inputTokens":50, "outputTokens":4})),
            ]);
        }
        if failed {
            steps.push(completed("failed"));
        }
        codex.script(steps);
        let mut request = codex.request();
        request.run_usage = true;
        let (result, frames) = codex.case.run(request, codex.case.fixture()).await;
        if failed {
            assert_eq!(result["result"]["status"], "failed", "{result}");
            assert_eq!(result["result"]["error"]["code"], "protocol_error");
        } else {
            assert_eq!(result["result"]["status"], "succeeded", "{result}");
        }
        let summary = &result["result"]["usage_summary"];
        assert_eq!(summary["turns"], 1);
        let readings: Vec<_> = frames.iter()
            .filter(|frame| frame["kind"] == "usage")
            .map(|frame| &frame["usage_summary"])
            .collect();
        if late {
            assert_eq!(summary["input_tokens"], 51);
            assert!(summary["output_tokens"].is_null());
            let output_only = readings.iter().filter(|sample| {
                sample["input_tokens"].is_null() && sample["output_tokens"] == 3
            }).count();
            assert_eq!(output_only, 1, "{readings:?}");
            assert_eq!(readings.last().copied(), Some(summary));
        } else {
            assert_eq!(summary["input_tokens"], 8);
            assert_eq!(summary["output_tokens"], 2);
        }
        codex.assert_no_failed_assertions();
    }
}

#[tokio::test]
async fn configured_codex_usage_survives_failure_cancel_and_deadline() {
    for expected in ["failed", "cancelled", "timed_out"] {
        let codex = Codex::new();
        let mut traffic = vec![token_usage(ID, TURN, json!({"inputTokens":8}))];
        if expected == "failed" {
            traffic.push(completed("failed"));
        } else {
            traffic.extend([
                json!({
                    "expect":{"id":9,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN}},
                    "timeout_ms":FIXTURE_BUDGET.as_millis(),
                }),
                json!({"send":{"id":9,"result":{}}}),
                completed("interrupted"),
            ]);
        }
        let mut steps = codex.turn(traffic);
        steps.iter_mut().find(|step| step["send"]["result"]["thread"]["id"] == ID)
            .unwrap()["send"]["result"]["thread"]["turns"] = json!([]);
        codex.script(steps);
        let mut request = codex.request();
        request.run_usage = true;
        let (result, _) = codex.case.run_controlled(request, codex.case.fixture(), vec![],
            |writer, stop, _| async move {
                if expected == "failed" {
                    return;
                }
                poll_fixture(|| {
                    writer.take_event_for_one_turn_test()
                        .filter(|frame| frame["kind"] == "usage")
                })
                .await
                .expect("usage recorded before stopping the run");
                if expected == "timed_out" {
                    // Expire the run only after accounting, without racing the
                    // fake's wall-clock timeout while it awaits the interrupt.
                    tokio::time::pause();
                    tokio::time::advance(FIXTURE_BUDGET).await;
                    tokio::time::resume();
                } else {
                    stop.request(StopReason::Cancel);
                }
            }).await;
        assert_eq!(result["result"]["status"], expected, "{result}");
        assert_eq!(result["result"]["usage_summary"]["input_tokens"], 8);
        assert!(result["result"]["usage_summary"]["turns"].is_null());
        codex.assert_no_failed_assertions();
    }
}

#[tokio::test]
async fn configured_discovery_launches_only_the_qualified_candidate() {
    let codex = Codex::new();
    codex.script(codex.turn(answer("Answer")));
    let candidates = candidate_pair(
        &codex.case,
        "codex",
        "codex-cli 0.177.9",
        &codex.base.join("codex.json"),
    );
    let mut request = codex.request();
    request.executable = None;
    let (result, _) = crate::operation::TEST_DISCOVERY_CANDIDATES
        .scope(candidates, codex.case.run(request, codex.case.fixture()))
        .await;
    assert_eq!(result["result"]["text"], "Answer", "{result}");
    assert_only_second_candidate_inferred(&codex.case, "codex");
}

#[tokio::test]
async fn configured_real_wire_stream_reply_and_startup_cancel() {
    for cancel in [false, true] {
        let codex = Codex::new();
        if cancel {
            codex.script(vec![
                json!({"touch":"wire-startup"}),
                json!({"wait_for_file":"never","timeout_ms":15000}),
            ]);
        } else {
            let mut traffic = vec![
                command_request(&codex.cwd()),
                json!({"expect":{"id":"srv-1","result":{"decision":"decline"}},"exact":true}),
            ];
            traffic.extend(answer("Answer"));
            codex.script(codex.turn(traffic));
        }
        wire_run(&codex.case, codex.request(), codex.case.fixture(), cancel).await;
        if cancel {
            assert!(!codex.methods().iter().any(|m| m == "turn/start"));
        }
    }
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

/// Codex's Linux sandbox makes these folders while a command runs. They stay until
/// the end here, so the final check sees them whatever the watch interval did.
#[tokio::test]
async fn configured_codex_survives_only_the_empty_folders_of_its_linux_sandbox() {
    let folders = || {
        [".git", ".agents", ".codex", ".aws"]
            .map(|name| json!({"mkdir":format!("workspace/{name}")}))
            .to_vec()
    };
    let with_config = [
        folders(),
        vec![json!({"touch":"workspace/.codex/config.toml"})],
    ]
    .concat();
    for (changes, succeeds) in [
        (folders(), cfg!(target_os = "linux")),
        (with_config, false),
        (vec![json!({"touch":"workspace/.codex"})], false),
    ] {
        let codex = Codex::new();
        codex.script(codex.turn([changes.clone(), answer("Answer")].concat()));
        let (result, _) = codex.run().await;
        let result = &result["result"];
        if succeeds {
            assert_eq!(result["status"], "succeeded", "{result}");
            assert_eq!(result["text"], "Answer");
            codex.assert_no_failed_assertions();
        } else {
            assert_eq!(result["status"], "failed", "{changes:?}: {result}");
            assert_eq!(result["error"]["code"], "unsupported_setting");
            assert!(
                result["error"]["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("Codex user configuration changed during this operation."),
                "{result}"
            );
        }
    }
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

/// Rebuild `value` as JSON text with `decoy` repeated before the key `pointer` names.
/// A last-key parse would accept the result, so the strict parser must refuse it.
fn duplicated(value: &Value, pointer: &[&str], decoy: &Value) -> String {
    match (value, pointer.split_first()) {
        (Value::Object(map), Some((key, rest))) => {
            let mut fields = Vec::new();
            if rest.is_empty() {
                fields.push(format!("{}:{decoy}", json!(key)));
            }
            for (name, child) in map {
                let text = match name == key && !rest.is_empty() {
                    true => duplicated(child, rest, decoy),
                    false => child.to_string(),
                };
                fields.push(format!("{}:{text}", json!(name)));
            }
            format!("{{{}}}", fields.join(","))
        }
        (Value::Array(items), Some((index, rest))) => {
            let index: usize = index.parse().unwrap();
            let items: Vec<String> = items
                .iter()
                .enumerate()
                .map(|(at, item)| match at == index {
                    true => duplicated(item, rest, decoy),
                    false => item.to_string(),
                })
                .collect();
            format!("[{}]", items.join(","))
        }
        _ => unreachable!("{pointer:?}"),
    }
}

/// Every attested startup field, by pointer, with a wrong value. Mutated, omitted,
/// null (where null is not the attested value) and duplicated, each stops before
/// any prompt.
#[tokio::test]
async fn configured_codex_startup_attestation_failures_send_zero_turns() {
    let elsewhere = json!("/elsewhere");
    let env = |cwd: &str| json!({"environmentId":"local","cwd":cwd,"runtimeWorkspaceRoots":[cwd]});
    let fields: Vec<(&str, Value)> = vec![
        ("/cwd", elsewhere.clone()),
        ("/model", json!("other-model")),
        ("/reasoningEffort", json!("high")),
        ("/modelProvider", json!("other")),
        ("/serviceTier", json!(17)),
        ("/instructionSources", json!([17])),
        ("/runtimeWorkspaceRoots", json!([elsewhere])),
        ("/activePermissionProfile", json!({"id":"x"})),
        ("/approvalPolicy", json!("never")),
        ("/approvalsReviewer", json!("auto_review")),
        (
            "/sandbox",
            json!({"type":"workspaceWrite","networkAccess":false,"writableRoots":[],"excludeTmpdirEnvVar":true}),
        ),
        ("/sandbox/type", json!("workspaceWrite")),
        ("/sandbox/networkAccess", json!(true)),
        ("/thread/id", json!(OTHER)),
        ("/thread/cwd", elsewhere.clone()),
        ("/thread/ephemeral", json!(false)),
        ("/thread/path", json!("/rollout")),
        ("/thread/modelProvider", json!("other")),
        ("/thread/environments", json!([env("/a"), env("/b")])),
        ("/thread/environments/0/environmentId", json!("remote")),
        ("/thread/environments/0/cwd", elsewhere.clone()),
        (
            "/thread/environments/0/runtimeWorkspaceRoots",
            json!([elsewhere]),
        ),
    ];
    let shapes: Vec<(&str, Value)> = vec![
        ("/sandbox", json!({"type":"readOnly","writableRoots":[]})),
        (
            "/sandbox",
            json!({"type":"readOnly","networkAccess":false,"writableRoots":[]}),
        ),
        ("/instructionSources", json!([""])),
        ("/thread/environments", json!([])),
    ];
    let mut cases = Vec::new();
    for (pointer, wrong) in &fields {
        cases.push((
            format!("{pointer} mutated"),
            *pointer,
            Some(wrong.clone()),
            false,
        ));
        cases.push((format!("{pointer} omitted"), *pointer, None, false));
        cases.push((
            format!("{pointer} duplicated"),
            *pointer,
            Some(wrong.clone()),
            true,
        ));
        if *pointer != "/serviceTier" {
            cases.push((
                format!("{pointer} null"),
                *pointer,
                Some(Value::Null),
                false,
            ));
        }
    }
    for (pointer, wrong) in shapes {
        cases.push((
            format!("{pointer} shape {wrong}"),
            pointer,
            Some(wrong),
            false,
        ));
    }
    for (name, pointer, wrong, duplicate) in cases {
        let codex = Codex::new();
        let opened = codex.opened();
        // Null is the attested value of these fields, so a null case proves nothing.
        if wrong == Some(Value::Null) && opened.pointer(pointer) == Some(&Value::Null) {
            continue;
        }
        // The thread ID is adopted from the reply, not requested, so a new value is valid.
        if pointer == "/thread/id"
            && !duplicate
            && wrong.as_ref().is_some_and(|id| id != &Value::Null)
        {
            continue;
        }
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        let mut ready = codex.ready(opened.clone());
        let reply = ready
            .iter()
            .position(|step| step["send"]["id"] == 5)
            .unwrap();
        if duplicate {
            let segments: Vec<&str> = pointer[1..].split('/').collect();
            let line = format!(
                r#"{{"id":5,"result":{}}}"#,
                duplicated(&opened, &segments, wrong.as_ref().unwrap())
            );
            ready[reply] = json!({"emit_raw":line});
        } else {
            let result = &mut ready[reply]["send"]["result"];
            let target = result.pointer_mut(parent).unwrap();
            match (&wrong, target) {
                (Some(value), Value::Array(items)) => {
                    items[key.parse::<usize>().unwrap()] = value.clone()
                }
                (Some(value), target) => target[key] = value.clone(),
                (None, Value::Array(items)) => {
                    items.remove(key.parse::<usize>().unwrap());
                }
                (None, target) => {
                    target.as_object_mut().unwrap().remove(key);
                }
            }
        }
        if pointer == "/thread/environments"
            && !duplicate
            && wrong.as_ref().is_none_or(Value::is_null)
        {
            // Without a selection the adapter reads the loaded thread under the same rule.
            ready.extend([
                json!({"expect":{"id":8,"method":"thread/read","params":{"threadId":ID,"includeTurns":false}},"exact":true}),
                json!({"send":{"id":8,"result":{"thread":{"id":ID,"cwd":codex.cwd(),
                    "environments":[env(&codex.cwd()), env("/b")]}}}}),
            ]);
        }
        ready.push(json!({"expect_eof":true}));
        codex.script(ready);
        let (result, _) = codex.run().await;
        assert_eq!(result["result"]["status"], "failed", "{name}: {result}");
        assert_eq!(
            result["result"]["error"].get("reason"),
            None,
            "{name}: {result}"
        );
        let code = result["result"]["error"]["code"].as_str().unwrap();
        assert!(
            [
                "unsupported_setting",
                "subscription_required",
                "protocol_error"
            ]
            .contains(&code),
            "{name}: {result}"
        );
        if duplicate {
            assert_eq!(code, "protocol_error", "{name}: {result}");
        }
        assert!(
            !codex.methods().contains(&"turn/start".to_owned()),
            "{name}"
        );
    }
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
        assert!(result["result"].get("auth_source").is_none());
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
async fn configured_codex_experimental_probe_uses_the_startup_deadline() {
    let codex = Codex::new();
    let mut steps = codex.turn(answer("Answer"));
    let response = steps
        .iter()
        .position(|step| step["send"]["id"] == 7)
        .unwrap();
    steps.splice(
        response..response,
        [
            json!({"touch":"experimental-probe-received"}),
            json!({"wait_for_file":"experimental-probe-release"}),
        ],
    );
    codex.script(steps);
    let (result, _) = codex
        .case
        .run_controlled(
            codex.request(),
            codex.case.fixture(),
            vec![],
            |_, _, _| async {
                wait_file(&codex.base.join("experimental-probe-received"))
                    .await
                    .unwrap();
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(2)).await;
                tokio::time::resume();
                fs::write(codex.base.join("experimental-probe-release"), []).unwrap();
            },
        )
        .await;
    assert_eq!(result["result"]["text"], "Answer", "{result}");
    codex.assert_no_failed_assertions();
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
        let frames = wire_run_mode(
            &codex.case,
            codex.request(),
            codex.case.fixture(),
            false,
            false,
            Some("unsupported_setting"),
        )
        .await;
        let result = frames.last().unwrap();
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
    let tool_only = vec![
        notify(
            "item/completed",
            json!({"threadId":ID,"turnId":TURN,"item":{"id":"cmd","type":"commandExecution",
                "status":"completed","command":"echo synthetic","exitCode":0,"aggregatedOutput":"synthetic"}}),
        ),
        completed("completed"),
    ];
    let incomplete = vec![
        message("item/completed", "c1", Some("commentary"), "Working"),
        message("item/started", "m1", None, ""),
        completed("completed"),
    ];
    let unknown_phase = vec![
        message("item/completed", "m1", Some("unknown"), "Unknown"),
        completed("completed"),
    ];
    let orphan_delta = vec![
        notify(
            "item/agentMessage/delta",
            json!({"threadId":ID,"turnId":TURN,"itemId":"missing","delta":"Orphan"}),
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
        ("reasoning only", reasoning_only, Some("")),
        ("tool only", tool_only, Some("")),
        ("incomplete", incomplete, None),
        ("unknown phase", unknown_phase, None),
        ("orphan delta", orphan_delta, None),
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
            "cancelled",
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
        "kind":"command","startedAtMs":0,"environmentId":null,
        "reason":"Write requires escalation from read-only sandbox",
        "approvalId":null,"commandActions":[],"proposedExecpolicyAmendment":null,
        "proposedNetworkPolicyAmendments":null,"networkApprovalContext":null,
    }}})
}

#[tokio::test]
async fn configured_codex_forwards_a_command_approval_and_writes_the_manual_reply() {
    for decision in ["accept", "decline", "cancel"] {
        let codex = Codex::new();
        let mut traffic = vec![
            command_request(&codex.cwd()),
            json!({"expect":{"id":"srv-1","result":{"decision":decision}},"exact":true}),
        ];
        if decision == "cancel" {
            // A native completion can retire the turn before the cancel receipt
            // schedules its interrupt. Wait for that request before ending the
            // turn, while still completing before the interrupt acknowledgement.
            traffic.push(json!({"expect":{"id":9,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN}},"exact":true}));
            traffic.push(completed("interrupted"));
            traffic.push(json!({"send":{"id":9,"result":{}}}));
        } else {
            if decision == "accept" {
                traffic.push(json!({"touch":"approved-write.txt"}));
            }
            traffic.extend(answer("Answer"));
        }
        codex.script(codex.turn(traffic));
        let (result, events) = codex
        .case
        .run_controlled(codex.request(), codex.case.fixture(), vec![], |writer, _, inbound| async move {
            let card = poll_fixture(|| {
                    if let Some(event) = writer.take_event_for_one_turn_test()
                        && event["kind"] == "approval_request"
                    {
                        return Some(event);
                    }
                    None
                })
            .await
            .expect("forwarded approval card");
            // Lasting grants are removed from configured cards.
            let decisions = card["data"]["decisions"].as_array().unwrap();
            assert!(decisions.contains(&json!("accept")), "{card}");
            assert!(decisions.contains(&json!("decline")), "{card}");
            assert!(decisions.contains(&json!("cancel")), "{card}");
            assert!(!decisions.contains(&json!("accept_for_session")), "{card}");
            let reply = json!({"type":"approval_reply","request_id":card["data"]["request_id"],"decision":decision});
            inbound
                .try_send(Inbound::Command("configured-prompt".into(), reply.as_object().unwrap().clone()))
                .unwrap();
        })
        .await;
        assert_eq!(
            result["result"]["status"],
            if decision == "cancel" {
                "cancelled"
            } else {
                "succeeded"
            },
            "{result} {:?} {events:?}",
            codex.records()
        );
        assert_eq!(
            codex.case.root.path().join("approved-write.txt").exists(),
            decision == "accept"
        );
        codex.assert_no_failed_assertions();
        assert!(
            events
                .iter()
                .any(|e| e["kind"] == "command_result"
                    && e["data"]["command_id"] == "configured-prompt"),
            "caller IDs must receive receipts: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e["kind"] == "approval_resolved" && e["data"]["decision"] == decision),
            "{events:?}"
        );
    }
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

fn failed_with(error: Value) -> Value {
    notify(
        "turn/completed",
        json!({"threadId":ID,"turn":{"id":TURN,"status":"failed","error":error}}),
    )
}

fn account_updated(auth: Value, plan: Value) -> Value {
    notify(
        "account/updated",
        json!({"authMode":auth,"planType":plan,"reason":null}),
    )
}

/// A slow startup must not replace the intended failure with a run timeout.
#[tokio::test]
async fn configured_codex_failure_verdicts_survive_slow_startup() {
    for kind in ["attestation", "nonzero exit", "open stdout"] {
        let codex = Codex::new();
        let mut steps = vec![
            json!({"touch":"startup-blocked"}),
            json!({"wait_for_file":"startup-release", "timeout_ms":FIXTURE_BUDGET.as_millis() as u64}),
        ];
        let expected = match kind {
            "attestation" => {
                let mut opened = codex.opened();
                opened["approvalPolicy"] = json!("never");
                let mut ready = codex.ready(opened);
                let reply = ready
                    .iter()
                    .position(|step| step["send"]["id"] == 5)
                    .unwrap();
                ready.truncate(reply + 1);
                steps.extend(ready);
                steps.push(json!({"expect_eof":true}));
                "Codex returned a different approval policy."
            }
            "nonzero exit" => {
                steps.extend(codex.turn(answer("Answer")));
                steps.push(json!({"exit":3}));
                "The CLI exited unsuccessfully after its answer."
            }
            _ => {
                steps.extend(codex.turn(answer("Answer")));
                steps.push(json!({"wait_for_file":"never-released", "timeout_ms":FIXTURE_BUDGET.as_millis() as u64}));
                "Codex App Server output did not end within the close budget."
            }
        };
        codex.script(steps);
        let (result, _) = codex
            .case
            .run_controlled(
                codex.request(),
                codex.case.fixture(),
                vec![],
                |_, _, _| async {
                    wait_file(&codex.base.join("startup-blocked"))
                        .await
                        .unwrap();
                    // The native child is gated, so only the core clock moves. This
                    // exceeds the old run deadline without a real eleven-second sleep.
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(11)).await;
                    tokio::time::resume();
                    fs::write(codex.base.join("startup-release"), []).unwrap();
                },
            )
            .await;
        assert_eq!(result["result"]["status"], "failed", "{kind}: {result}");
        assert_eq!(
            result["result"]["error"]["message"], expected,
            "{kind}: {result}"
        );
        if kind == "attestation" {
            assert!(!codex.methods().contains(&"turn/start".to_owned()));
        }
        codex.assert_no_failed_assertions();
    }
}

/// After a valid answer the App Server must still exit with zero and leave no
/// descendants; each failure releases the store for the next run.
#[tokio::test]
async fn configured_codex_requires_a_zero_exit_and_settled_children_after_the_answer() {
    let unsettled = "The CLI did not exit and settle within the close budget.";
    // Open stdout fails at the shared close deadline before settlement is judged.
    let open = "Codex App Server output did not end within the close budget.";
    let cases = [
        (
            "nonzero exit",
            vec![json!({"exit":3})],
            "The CLI exited unsuccessfully after its answer.",
        ),
        (
            "stalled with open stdout",
            vec![json!({"wait_for_file":"never-released"})],
            open,
        ),
        (
            "stalled after closing stdout",
            vec![
                json!({"close_stdout":true}),
                json!({"wait_for_file":"never-released"}),
            ],
            unsettled,
        ),
        (
            "lingering child holding stdout",
            vec![json!({"exit":0})],
            open,
        ),
    ];
    for (name, tail, message) in cases {
        let codex = Codex::new();
        let mut traffic = answer("Answer");
        if name == "lingering child holding stdout" {
            // Inherit stdout before the answer starts the close deadline.
            traffic.insert(
                0,
                json!({"spawn":{"steps":[{"wait_for_file":"never-released"}]}}),
            );
        }
        let mut steps = codex.turn(traffic);
        steps.extend(tail);
        codex.script(steps);
        let (result, _) = codex.run().await;
        assert_eq!(result["result"]["status"], "failed", "{name}: {result}");
        assert_eq!(result["result"]["error"]["message"], message, "{name}");
        codex.script(codex.turn(answer("Again")));
        let (again, _) = codex.run().await;
        assert_eq!(again["result"]["text"], "Again", "{name}: {again}");
    }
}

#[tokio::test]
async fn configured_codex_requires_confirmation_before_outer_drain_expires() {
    let codex = Codex::new();
    codex.script(codex.turn(answer("Answer")));
    let hold = crate::process::test_cleanup::Scope::new(&codex.case.cwd);
    let (result, _) = codex.case.run_controlled(
        codex.request(), codex.case.fixture(), vec![],
        |_, _, _| async {
            hold.gate.entered.notified().await;
            tokio::time::pause();
            tokio::time::advance(CLOSE_GRACE + Duration::from_millis(100)).await;
            tokio::time::resume();
            hold.gate.release.notify_one();
        },
    ).await;
    assert_eq!(result["result"]["error"]["code"], "protocol_error", "{result}");
    assert_eq!(result["result"]["error"]["message"], "Codex did not confirm a clean configured close.");
    assert!(result["result"]["text"].is_null());
}

#[tokio::test]
async fn configured_codex_diagnostic_observes_late_exit_and_respects_stop() {
    for (case, expected) in [
        ("clean", "protocol_error"), ("cancel", "cancelled"), ("production cancel", "cancelled"),
        ("drop", "cancelled"), ("deadline", "timeout"), ("expired", "protocol_error"),
    ] {
        let codex = Codex::new();
        let mut steps = codex.turn(answer("Answer"));
        steps.extend([
            json!({"touch":"stdin-was-closed"}),
            json!({"wait_for_file":"finish-close","timeout_ms":15000}),
            json!({"exit":0}),
        ]);
        codex.script(steps);
        let mut request = codex.request();
        if case == "deadline" {
            request.deadline_seconds = 8.0;
        }
        let base = codex.base.clone();
        let run = codex.case.run_controlled(
            request, codex.case.fixture(), vec![],
            |writer, stop, _| async move {
                wait_file(&base.join("stdin-was-closed")).await.unwrap();
                if matches!(case, "cancel" | "production cancel") {
                    stop.request(StopReason::Cancel);
                    return;
                }
                if case == "drop" {
                    stop.request(StopReason::Eof);
                    return;
                }
                tokio::time::pause();
                tokio::time::advance(match case {
                    "clean" => CLOSE_GRACE + Duration::from_millis(100),
                    "deadline" => Duration::from_secs(8),
                    _ => crate::process::CODEX_CLOSE_OBSERVATION + Duration::from_millis(100),
                }).await;
                tokio::time::resume();
                if case == "clean" {
                    assert!(writer.take_finished_for_test().is_none());
                    fs::write(base.join("finish-close"), []).unwrap();
                }
            },
        );
        let (result, _) = if case == "production cancel" {
            run.await
        } else {
            TEST_CLOSE_DIAGNOSTIC.scope(false, run).await
        };
        assert_eq!(result["result"]["error"]["code"], expected, "{case}: {result}");
        if case == "clean" {
            assert!(result["result"]["error"]["message"].as_str().unwrap().contains("diagnostic finished"));
        }
        assert!(result["result"]["text"].is_null());
        codex.script(codex.turn(answer("Again")));
        let (again, _) = codex.run().await;
        assert_eq!(again["result"]["text"], "Again", "{case}: {again}");
    }
}

#[cfg(all(debug_assertions, target_os = "linux"))]
#[tokio::test]
async fn configured_codex_diagnostic_contains_detached_linux_children() {
    const WORKER: &str = "AGENT_SUBPROCESS_TEST_CODEX_CLOSE_LINUX";
    let Some(verified) = std::env::var_os(WORKER) else {
        // The orphan drain belongs to the whole core process.
        let root = crate::platform::TemporaryDirectory::for_test();
        let verified = root.path().join("diagnostic-verified");
        let mut worker = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "session::one_turn::tests::codex::configured_codex_diagnostic_contains_detached_linux_children"])
            .env(WORKER, &verified)
            .spawn()
            .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(status) = worker.try_wait().unwrap() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap_or_else(|_| {
            let _ = worker.kill();
            let _ = worker.wait();
            panic!("the isolated diagnostic did not finish");
        });
        assert!(status.success());
        assert!(verified.is_file(), "the isolated test did not execute");
        return;
    };
    crate::process::lead_own_group();
    assert!(crate::process::diagnostic_adoption_available());
    for (case, expected) in [
        ("clean", "protocol_error"), ("cancel", "cancelled"),
        ("drop", "cancelled"), ("deadline", "timeout"),
    ] {
        let codex = Codex::new();
        let mut traffic = vec![
            json!({"spawn":{"steps":[
                {"setsid":true}, {"close_stdio":true}, {"write_pid":"detached.pid"},
                {"wait_for_file":"release-detached","timeout_ms":15000}, {"touch":"detached-exited"}
            ]}}),
            json!({"wait_for_file":"detached.pid"}),
        ];
        traffic.extend(answer("Answer"));
        let mut steps = codex.turn(traffic);
        steps.extend([json!({"write_pid":"leader.pid"}), json!({"exit":0})]);
        codex.script(steps);
        let mut request = codex.request();
        if case == "deadline" {
            request.deadline_seconds = 8.0;
        }
        let base = codex.base.clone();
        let (result, _) = TEST_CLOSE_DIAGNOSTIC.scope(false, codex.case.run_controlled(
            request, codex.case.fixture(), vec![],
            |writer, stop, _| async move {
                let leader = poll_fixture(|| fs::read_to_string(base.join("leader.pid"))
                    .ok().and_then(|pid| pid.parse::<u32>().ok())).await.unwrap();
                let proc_entry = PathBuf::from("/proc").join(leader.to_string());
                poll_fixture(|| (!proc_entry.exists()).then_some(())).await.unwrap();
                assert!(writer.take_finished_for_test().is_none());
                match case {
                    "clean" => fs::write(base.join("release-detached"), []).unwrap(),
                    "cancel" => stop.request(StopReason::Cancel),
                    "drop" => stop.request(StopReason::Eof),
                    _ => {
                        tokio::time::pause();
                        tokio::time::advance(Duration::from_secs(8)).await;
                        tokio::time::resume();
                    }
                }
            },
        )).await;
        assert_eq!(result["result"]["error"]["code"], expected, "{case}: {result}");
        let pid = fs::read_to_string(codex.base.join("detached.pid")).unwrap();
        assert!(!PathBuf::from("/proc").join(pid).exists(), "{case}: child survived finished");
        assert_eq!(codex.base.join("detached-exited").exists(), case == "clean");
        if case == "clean" {
            assert!(result["result"]["error"]["message"].as_str().unwrap().contains("diagnostic finished"));
        }
    }
    fs::write(verified, []).unwrap();
}

#[tokio::test]
async fn configured_codex_fails_closed_on_account_changes_before_the_prompt() {
    let login = notify(
        "account/login/completed",
        json!({"loginId":null,"success":true,"error":null}),
    );
    for (name, update, code) in [
        (
            "api key",
            account_updated(json!("apikey"), Value::Null),
            "subscription_required",
        ),
        (
            "signed out",
            account_updated(Value::Null, Value::Null),
            "auth_required",
        ),
        (
            "other plan",
            account_updated(json!("chatgpt"), json!("free")),
            "subscription_required",
        ),
        ("login", login, "subscription_required"),
    ] {
        let codex = Codex::new();
        let mut steps = codex.ready(codex.opened());
        // The change arrives after the account proof, while the thread opens.
        let reply = steps
            .iter()
            .position(|step| step["send"]["id"] == 5)
            .unwrap();
        steps.insert(reply, update);
        steps.truncate(reply + 2);
        steps.push(json!({"expect_eof":true}));
        codex.script(steps);
        let (result, _) = codex.run().await;
        assert_eq!(result["result"]["error"]["code"], code, "{name}: {result}");
        assert!(
            !codex.methods().contains(&"turn/start".to_owned()),
            "{name}"
        );
    }
    // The same account, reported again when routing is ready, is harmless.
    let codex = Codex::new();
    let same = notify(
        "account/updated",
        json!({"authMode":"chatgpt","planType":"plus","reason":"workspaceRoutingReady"}),
    );
    let mut traffic = vec![same.clone()];
    traffic.extend(answer("Answer"));
    let mut steps = codex.turn(traffic);
    let reply = steps
        .iter()
        .position(|step| step["send"]["id"] == 5)
        .unwrap();
    steps.insert(reply, same);
    codex.script(steps);
    let (result, _) = codex.run().await;
    assert_eq!(result["result"]["text"], "Answer", "{result}");
}

#[tokio::test]
async fn configured_codex_revokes_a_pending_approval_on_an_account_change() {
    check_account_change_with_pending_approval(false).await;
}

#[tokio::test]
async fn configured_codex_cancel_after_account_change_keeps_auth_source_absent() {
    check_account_change_with_pending_approval(true).await;
}

async fn check_account_change_with_pending_approval(cancel: bool) {
    let codex = Codex::new();
    let mut traffic = vec![
        command_request(&codex.cwd()),
        account_updated(Value::Null, Value::Null),
        json!({"expect":{"id":9,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN}},
            "exact":true,"defer":[{"id":"srv-1"}]}),
        json!({"expect":{"id":"srv-1","result":{"decision":"decline"}},"exact":true}),
    ];
    let release = codex.case.root.path().join("release-auth-change");
    if cancel {
        traffic.push(json!({"wait_for_file":"release-auth-change"}));
    } else {
        traffic.extend([json!({"send":{"id":9,"result":{}}}), completed("interrupted")]);
    }
    codex.script(codex.turn(traffic));
    let (result, events) = codex
        .case
        .run_controlled(codex.request(), codex.case.fixture(), vec![], |writer, stop, inbound| async move {
            // Accept only after the card was resolved by the account change.
            let mut card = None;
            let card = poll_fixture(|| {
                    match writer.take_event_for_one_turn_test() {
                        Some(event) if event["kind"] == "approval_request" => { card = Some(event); None },
                        Some(event) if event["kind"] == "approval_resolved" => Some(card.take().unwrap()),
                        _ => None,
                    }
                })
            .await
            .expect("resolved approval card");
            if cancel {
                stop.request(StopReason::Cancel);
                fs::write(release, "").unwrap();
                return;
            }
            let reply = json!({"type":"approval_reply","request_id":card["data"]["request_id"],"decision":"accept"});
            let _ = inbound.try_send(Inbound::Command("late".into(), reply.as_object().unwrap().clone()));
        })
        .await;
    assert_eq!(
        result["result"]["error"]["code"], if cancel { "cancelled" } else { "auth_required" },
        "{result}"
    );
    assert!(result["result"].get("auth_source").is_none(), "{result}");
    assert!(!result.to_string().contains("apikey"));
    // The script consumes only the denial: a later grant would be an unconsumed frame.
    codex.assert_no_failed_assertions();
    let _ = events;
}

/// The ended turn keeps its authority: only identical reports are harmless.
#[tokio::test]
async fn configured_codex_rejects_contradicting_reports_after_a_successful_completion() {
    let tool = notify(
        "item/completed",
        json!({"threadId":ID,"turnId":TURN,"item":{"type":"commandExecution","id":"t1"}}),
    );
    for (name, late, conflict) in [
        (
            "conflicting outcome",
            vec![completed("failed")],
            Some("Codex reported conflicting turn completions."),
        ),
        (
            "changed item",
            vec![message(
                "item/completed",
                "m1",
                Some("final_answer"),
                "Other",
            )],
            Some("Codex changed a completed assistant item."),
        ),
        (
            "new assistant item",
            vec![message(
                "item/completed",
                "m2",
                Some("final_answer"),
                "More",
            )],
            Some("Codex sent an assistant item after the turn ended."),
        ),
        (
            "started assistant item",
            vec![message("item/started", "m3", None, "")],
            Some("Codex sent an assistant item after the turn ended."),
        ),
        (
            "identical replays",
            vec![
                message("item/completed", "m1", Some("final_answer"), "Final"),
                completed("completed"),
                tool.clone(),
            ],
            None,
        ),
    ] {
        let codex = Codex::new();
        let mut traffic = answer("Final");
        traffic.extend(late);
        codex.script(codex.turn(traffic));
        let (result, _) = codex.run().await;
        match conflict {
            Some(message) => {
                assert_eq!(result["result"]["status"], "failed", "{name}: {result}");
                assert_eq!(result["result"]["error"]["message"], message, "{name}");
            }
            None => assert_eq!(result["result"]["text"], "Final", "{name}: {result}"),
        }
    }
}

/// After stdin closes, stdout is still read to EOF: late reports must agree with
/// the ended turn, and a request can no longer be refused, so both fail the run.
#[tokio::test]
async fn configured_codex_validates_stdout_after_closing_input() {
    // Each case has its own workspace; "CWD" is replaced per case.
    let cwd = "CWD";
    let settings = |policy: &str| {
        notify(
            "thread/settings/updated",
            json!({"threadId":ID,"threadSettings":{
                "cwd":cwd,"approvalPolicy":policy,"approvalsReviewer":"user","activePermissionProfile":null,
                "sandboxPolicy":{"type":"readOnly","networkAccess":false},
                "environments":[{"environmentId":"local","cwd":cwd,"runtimeWorkspaceRoots":[cwd]}],
            }}),
        )
    };
    let request = json!({"send":{"id":"late","method":"item/tool/requestUserInput",
        "params":{"threadId":ID,"turnId":TURN,"itemId":"q1","questions":[]}}});
    let unfinished = "Codex App Server output did not end within the close budget.";
    // Keep stdout open beyond the close bound without relying on scheduling.
    let slow = json!({"wait_for_file":"never-released", "timeout_ms":15000});
    let cases = [
        (
            "conflicting outcome",
            vec![completed("failed")],
            Some("Codex reported conflicting turn completions."),
        ),
        (
            "changed item",
            vec![message(
                "item/completed",
                "m1",
                Some("final_answer"),
                "Other",
            )],
            Some("Codex changed a completed assistant item."),
        ),
        (
            "late request",
            vec![request],
            Some("Codex sent a request after its input closed."),
        ),
        (
            "sign-out",
            vec![account_updated(Value::Null, Value::Null)],
            Some("Codex signed out during this run. Sign in using the provider CLI and retry."),
        ),
        (
            "other account",
            vec![account_updated(json!("chatgpt"), json!("free"))],
            Some("Codex reported a different account during this run."),
        ),
        (
            "invalid settings",
            vec![settings("never")],
            Some("Codex returned a different approval policy."),
        ),
        ("never closes", vec![slow.clone()], Some(unfinished)),
        (
            "unfinished frame",
            vec![json!({"stdout":"{\"method\":"}), slow],
            Some(unfinished),
        ),
        (
            "unchanged reports",
            vec![
                json!({"touch":"waiting-for-late-reports"}),
                json!({"wait_for_file":"release-late-reports"}),
                completed("completed"),
                settings("on-request"),
                account_updated(json!("chatgpt"), json!("plus")),
            ],
            None,
        ),
    ];
    for (name, late, message) in cases {
        let codex = Codex::new();
        let mut steps = codex.turn(answer("Final"));
        // The script reaches these steps only after it saw stdin close.
        let late = Value::Array(late)
            .to_string()
            .replace("\"CWD\"", &json!(codex.cwd()).to_string());
        steps.extend(serde_json::from_str::<Vec<Value>>(&late).unwrap());
        steps.push(json!({"exit":0}));
        codex.script(steps);
        let (result, _) = codex
            .case
            .run_controlled(
                codex.request(),
                codex.case.fixture(),
                vec![],
                |_, _, _| async {
                    if name == "unchanged reports" {
                        wait_file(&codex.base.join("waiting-for-late-reports"))
                            .await
                            .unwrap();
                        // The adapter arms its deadline before the fake can observe stdin EOF.
                        // Exercise that deadline beyond the former 250 ms allowance.
                        tokio::time::pause();
                        tokio::time::advance(Duration::from_millis(600)).await;
                        tokio::time::resume();
                        fs::write(codex.base.join("release-late-reports"), []).unwrap();
                    }
                },
            )
            .await;
        match message {
            Some(message) => assert_eq!(
                result["result"]["error"]["message"], message,
                "{name}: {result}"
            ),
            None => assert_eq!(result["result"]["text"], "Final", "{name}: {result}"),
        }
    }
}

/// A caller interrupt ends the turn before its acknowledgement. In that window the
/// ended turn keeps its authority: late requests are refused natively and another
/// outcome fails the run.
#[tokio::test]
async fn configured_codex_keeps_the_ended_turn_while_an_interrupt_is_pending() {
    let late = json!({"send":{"id":"srv-2","method":"item/commandExecution/requestApproval","params":{
        "threadId":ID,"turnId":TURN,"itemId":"cmd-2","command":"echo late","cwd":"/","environmentId":"local"}}});
    let question = json!({"send":{"id":"srv-3","method":"item/tool/requestUserInput",
        "params":{"threadId":ID,"turnId":TURN,"itemId":"q1","questions":[]}}});
    let refusals = vec![
        late,
        json!({"expect":{"id":"srv-2","result":{"decision":"decline"}},"exact":true}),
        question,
        json!({"expect":{"id":"srv-3","result":{"answers":{}}},"exact":true}),
    ];
    for (name, window, conflict) in [
        ("late requests", refusals, false),
        ("conflicting outcome", vec![completed("completed")], true),
    ] {
        let codex = Codex::new();
        let mut traffic = vec![
            command_request(&codex.cwd()),
            json!({"expect":{"id":9,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN}},
                "exact":true,"defer":[{"id":"srv-1"}]}),
            json!({"expect":{"id":"srv-1","result":{"decision":"decline"}},"exact":true}),
            completed("interrupted"),
        ];
        traffic.extend(window);
        traffic.push(json!({"send":{"id":9,"result":{}}}));
        codex.script(codex.turn(traffic));
        let (result, events) = codex
            .case
            .run_controlled(
                codex.request(),
                codex.case.fixture(),
                vec![],
                |writer, _, inbound| async move {
                    poll_fixture(|| {
                        writer
                            .take_event_for_one_turn_test()
                            .filter(|event| event["kind"] == "approval_request")
                    })
                    .await
                    .expect("approval card");
                    let interrupt = json!({"type":"interrupt"});
                    inbound
                        .try_send(Inbound::Command(
                            "stop-1".into(),
                            interrupt.as_object().unwrap().clone(),
                        ))
                        .unwrap();
                },
            )
            .await;
        assert_eq!(result["result"]["status"], "failed", "{name}: {result}");
        if conflict {
            assert_eq!(
                result["result"]["error"]["message"],
                "Codex reported conflicting turn completions.",
                "{name}: {result}"
            );
        } else {
            codex.assert_no_failed_assertions();
            assert!(
                events.iter().all(|e| e["kind"] != "approval_request"),
                "{name}: {events:?}"
            );
        }
    }
}

#[tokio::test]
async fn configured_codex_reports_provider_limits_and_keeps_retries() {
    let limit = "The provider reported a usage or rate limit.";
    let canary = "private-canary";
    let error =
        |info: Value| json!({"message":canary,"codexErrorInfo":info,"additionalDetails":canary});
    let notice = |info: Value, retry: bool| {
        notify(
            "error",
            json!({"threadId":ID,"turnId":TURN,"willRetry":retry,"error":error(info)}),
        )
    };
    let cases = [
        (
            "structured",
            vec![failed_with(error(json!("usageLimitExceeded")))],
            "quota_exceeded",
        ),
        (
            "http status",
            vec![failed_with(error(
                json!({"responseStreamConnectionFailed":{"httpStatusCode":429}}),
            ))],
            "quota_exceeded",
        ),
        (
            "final notice",
            vec![
                notice(json!("rateLimitExceeded"), false),
                failed_with(Value::Null),
            ],
            "quota_exceeded",
        ),
        (
            "contradictory success",
            vec![
                notice(json!("rateLimitExceeded"), false),
                completed("completed"),
            ],
            "quota_exceeded",
        ),
        (
            "malformed notice",
            vec![
                notify(
                    "error",
                    json!({"threadId":ID,"turnId":TURN,"willRetry":false}),
                ),
                completed("completed"),
            ],
            "protocol_error",
        ),
        (
            "message",
            vec![failed_with(
                json!({"message":"You've hit your usage limit.","codexErrorInfo":null}),
            )],
            "quota_exceeded",
        ),
        (
            "unauthorized",
            vec![failed_with(error(json!("unauthorized")))],
            "auth_required",
        ),
        (
            "unclassified",
            vec![failed_with(error(json!("internalServerError")))],
            "provider_error",
        ),
        (
            "retried notice",
            vec![
                notice(json!("usageLimitExceeded"), true),
                failed_with(Value::Null),
            ],
            "provider_error",
        ),
    ];
    for (name, traffic, code) in cases {
        let codex = Codex::new();
        codex.script(codex.turn(traffic));
        let (result, _) = codex.run().await;
        assert_eq!(result["result"]["error"]["code"], code, "{name}: {result}");
        if code == "quota_exceeded" {
            assert_eq!(result["result"]["error"]["message"], limit, "{name}");
        }
        assert!(!result.to_string().contains(canary), "{name}");
    }
    // A retried limit does not end the turn: the answer still arrives.
    let codex = Codex::new();
    let mut traffic = vec![notice(json!("usageLimitExceeded"), true)];
    traffic.extend(answer("Recovered"));
    codex.script(codex.turn(traffic));
    let (result, _) = codex.run().await;
    assert_eq!(result["result"]["text"], "Recovered", "{result}");
    let codex = Codex::new();
    let mut steps = codex.turn(vec![completed("completed")]);
    steps.extend([
        notice(json!("usageLimitExceeded"), false),
        json!({"exit":0}),
    ]);
    codex.script(steps);
    let (result, _) = codex.run().await;
    assert_eq!(
        result["result"]["error"]["code"], "quota_exceeded",
        "{result}"
    );
    // A limit at turn entry is classified from the rejected request.
    let codex = Codex::new();
    let mut steps = codex.turn(vec![]);
    let start = steps
        .iter()
        .position(|step| step["send"]["id"] == 8)
        .unwrap();
    steps[start] = json!({"send":{"id":8,"error":{"code":-32600,"message":"You've hit your usage limit. private-canary"}}});
    codex.script(steps);
    let (result, _) = codex.run().await;
    assert_eq!(
        result["result"]["error"]["code"], "quota_exceeded",
        "{result}"
    );
    assert!(!result.to_string().contains(canary));
}

#[tokio::test]
async fn configured_codex_accepts_an_answer_that_overtakes_the_start_response() {
    let codex = Codex::new();
    let mut steps = codex.turn(vec![]);
    let start = steps
        .iter()
        .position(|step| step["send"]["id"] == 8)
        .unwrap();
    let response = steps.remove(start);
    let eof = steps.pop().unwrap();
    steps.extend([
        message("item/completed", "m1", Some("final_answer"), "Early"),
        completed("completed"),
        response,
        eof,
    ]);
    codex.script(steps);
    let (result, _) = codex.run().await;
    assert_eq!(result["result"]["text"], "Early", "{result}");
}

#[tokio::test]
async fn configured_codex_forwards_a_file_approval_and_writes_the_manual_reply() {
    // Codex 0.180 states no location. 0.181 states one, or null when it is unknown.
    let local = |path: &Path| json!(codex_path_uri("local", path));
    let build = |path: &Path| json!(codex_path_uri("build", path));
    forward_file_approval(|_| None, "accept").await;
    forward_file_approval(|path| Some(local(path)), "accept").await;
    forward_file_approval(|_| Some(Value::Null), "accept").await;
    forward_file_approval(|path| Some(build(path)), "decline").await;
    forward_file_approval(|path| Some(local(&path.with_file_name("other.txt"))), "decline").await;
}

/// Reply to a forwarded file approval, which offers `accept` only for a known local path.
async fn forward_file_approval(location: impl Fn(&Path) -> Option<Value>, decision: &'static str) {
    let codex = Codex::new();
    let target = codex.case.cwd.join("notes.txt");
    let mut changes = json!([{"path":target,"kind":{"type":"add"},"diff":"Synthetic content\n"}]);
    if let Some(uri) = location(&target) {
        changes[0]["pathUri"] = uri;
    }
    let mut traffic = vec![
        notify(
            "item/started",
            json!({"threadId":ID,"turnId":TURN,"startedAtMs":1765300001000_u64,
            "item":{"id":"file-1","type":"fileChange","changes":changes,"status":"inProgress"}}),
        ),
        json!({"send":{"id":"srv-1","method":"item/fileChange/requestApproval","params":{
            "threadId":ID,"turnId":TURN,"itemId":"file-1","startedAtMs":1765300000000_u64,"grantRoot":null,
            "environmentId":"local"}}}),
        json!({"expect":{"id":"srv-1","result":{"decision":decision}},"exact":true}),
    ];
    traffic.extend(answer("Answer"));
    codex.script(codex.turn(traffic));
    let (result, _) = codex
        .case
        .run_controlled(codex.request(), codex.case.fixture(), vec![], |writer, _, inbound| async move {
            let card = poll_fixture(|| {
                    if let Some(event) = writer.take_event_for_one_turn_test()
                        && event["kind"] == "approval_request"
                    {
                        return Some(event);
                    }
                    None
                })
            .await
            .expect("forwarded file card");
            assert_eq!(card["data"]["kind"], "file_change", "{card}");
            let offered = if decision == "accept" {
                json!(["accept", "decline", "cancel"])
            } else {
                json!(["decline", "cancel"])
            };
            assert_eq!(card["data"]["decisions"], offered, "{card}");
            let reply = json!({"type":"approval_reply","request_id":card["data"]["request_id"],"decision":decision});
            inbound
                .try_send(Inbound::Command("reply-1".into(), reply.as_object().unwrap().clone()))
                .unwrap();
        })
        .await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    codex.assert_no_failed_assertions();
}

/// Model two independently queued effects behind the original native network
/// decision. Both consume the recorded response, including in the positive control.
async fn with_network_effect_observers<T>(
    codex: &Codex,
    work: impl std::future::Future<Output = T>,
) -> T {
    let observe = |index| async move {
        poll_fixture(|| {
            // The observer can race the append of the next JSON line.
            let snapshot =
                fs::read_to_string(codex.base.join("codex-observed.jsonl")).unwrap_or_default();
            if let Some(decision) = snapshot
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|record| record["received"]["id"] == "srv-1")
                .find_map(|record| {
                    record["received"]["result"]["decision"]
                        .as_str()
                        .map(str::to_owned)
                })
            {
                if decision == "accept" {
                    fs::write(
                        codex.base.join(format!("observer-{index}-effect")),
                        "Synthetic effect",
                    )
                    .unwrap();
                }
                return Some(());
            }
            None
        })
        .await
        .expect("native network decision for queued effect");
    };
    let (_, _, result) = tokio::join!(observe(1), observe(2), work);
    result
}

#[tokio::test]
async fn configured_codex_network_effect_fixture_manual_grant_releases_both_observers() {
    use std::io::{BufRead, Write};
    use std::process::{Command, Stdio};
    let codex = Codex::new();
    let mut native = command_request(&codex.cwd());
    native["send"]["params"]["networkApprovalContext"] =
        json!({"host":"example.invalid","protocol":"https"});
    // Exercise the fixture directly: the configured production route correctly
    // refuses network grants even in manual mode.
    let scenario = codex.base.join("manual-network.json");
    fs::write(
        &scenario,
        json!({"observe":"codex-observed.jsonl","session":{"script":[native,
        {"expect":{"id":"srv-1","result":{"decision":"accept"}},"exact":true},
        {"expect_eof":true}]}})
        .to_string(),
    )
    .unwrap();
    let binary = crate::evidence::schema_fake_cli().to_owned();
    let work = async {
        tokio::task::spawn_blocking(move || {
            let mut command = Command::new(binary);
            command
                .arg(scenario)
                .arg("app-server")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = fake_cli::executable::spawn(&mut command).unwrap();
            let mut request = String::new();
            std::io::BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut request)
                .unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["id"], "srv-1");
            assert_eq!(
                request["params"]["networkApprovalContext"]["host"],
                "example.invalid"
            );
            let mut input = child.stdin.take().unwrap();
            writeln!(
                input,
                "{}",
                json!({"id":"srv-1","result":{"decision":"accept"}})
            )
            .unwrap();
            drop(input);
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        })
        .await
        .unwrap();
    };
    with_network_effect_observers(&codex, work).await;
    for i in 1..=2 {
        assert!(codex.base.join(format!("observer-{i}-effect")).exists());
    }
    policy_assertions::native_reply(
        &codex.records(),
        |x| x["id"] == "srv-1",
        json!({"id":"srv-1","result":{"decision":"accept"}}),
    );
    codex.assert_no_failed_assertions();
    assert!(codex.records().iter().any(|r| r["completed"] == true));
}

#[tokio::test]
async fn configured_codex_policy_native_scope_matrix() {
    for policy in ["auto_approve", "auto_deny"] {
        for scope in [
            "single",
            "patch",
            "network",
            "permissions",
            "amendment",
            "network_amendment",
            "choice",
            "root",
            "missing_root",
            "unknown",
            "missing_environment",
            "cancel",
            "refusal_only",
        ] {
            let codex = Codex::new();
            let mut native = command_request(&codex.cwd());
            native["send"]["params"]["environmentId"] = json!("local");
            native["send"]["params"]["availableDecisions"] =
                json!(["accept", "acceptForSession", "decline"]);
            let mut traffic = vec![];
            match scope {
                "network" => {
                    native["send"]["params"]["networkApprovalContext"] =
                        json!({"host":"example.invalid","protocol":"https"})
                }
                "permissions" => {
                    native["send"]["params"]["additionalPermissions"] = json!({"network":{}})
                }
                "amendment" => {
                    native["send"]["params"]["proposedExecpolicyAmendment"] = json!(["echo"])
                }
                "network_amendment" => {
                    native["send"]["params"]["proposedNetworkPolicyAmendments"] =
                        json!([{"host":"example.invalid","action":"allow"}])
                }
                "choice" => {
                    native["send"]["params"]["availableDecisions"] = json!(["accept","decline",{"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["echo"]}}])
                }
                "unknown" => native["send"]["params"]["unverifiedScope"] = json!({}),
                "missing_environment" => native["send"]["params"]["environmentId"] = Value::Null,
                "cancel" => native["send"]["params"]["availableDecisions"] = json!(["cancel"]),
                "refusal_only" => {
                    native["send"]["params"]["availableDecisions"] = json!(["decline"])
                }
                "patch" | "root" | "missing_root" => {
                    traffic.push(notify("item/started",json!({"threadId":ID,"turnId":TURN,"item":{"id":"file-1","type":"fileChange","changes":[{"path":codex.case.cwd.join("notes.txt"),"kind":{"type":"add"},"diff":"Synthetic"}],"status":"inProgress"}})));
                    native = json!({"send":{"id":"srv-1","method":"item/fileChange/requestApproval","params":{"threadId":ID,"turnId":TURN,"itemId":"file-1","environmentId":"local"}}});
                    if scope != "missing_root" {
                        native["send"]["params"]["grantRoot"] = if scope == "root" {
                            json!(codex.cwd())
                        } else {
                            Value::Null
                        };
                    }
                }
                _ => {}
            }
            let granted = false; // Continuous scope qualification belongs to AA-X.
            let expected = if granted {
                "accept"
            } else if scope == "cancel" && policy == "auto_deny" {
                "cancel"
            } else {
                "decline"
            };
            traffic.push(native);
            traffic
                .push(json!({"expect":{"id":"srv-1","result":{"decision":expected}},"exact":true}));
            if granted {
                traffic.push(json!({"touch":"effect"}));
            }
            if expected == "cancel" {
                traffic.extend([json!({"expect":{"id":9,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN}},"exact":true}),json!({"send":{"id":9,"result":{}}})]);
            }
            traffic.extend(answer("Answer"));
            codex.script(codex.turn(traffic));
            let mut request = codex.request();
            request.approval_policy = Some(policy.into());
            let work = codex.case.run_controlled(
                request,
                codex.case.fixture(),
                vec![],
                |writer, _, inbound| policy_reply(writer, inbound, "accept", granted),
            );
            let (result, events) = if scope == "network" {
                with_network_effect_observers(&codex, work).await
            } else {
                work.await
            };
            assert_eq!(result["result"]["status"], "succeeded", "{scope}: {result}");
            assert_policy_settlement(&events);
            assert_eq!(codex.base.join("effect").exists(), granted, "{scope}");
            policy_assertions::native_reply(
                &codex.records(),
                |x| x["id"] == "srv-1",
                json!({"id":"srv-1","result":{"decision":expected}}),
            );
            if scope == "network" {
                for i in 1..=2 {
                    assert!(!codex.base.join(format!("observer-{i}-effect")).exists());
                }
            }
            let forged: Vec<_> = events
                .iter()
                .filter(|e| {
                    e["kind"] == "command_result"
                        && e["data"]["command_id"]
                            .as_str()
                            .is_some_and(|id| id.starts_with("forged"))
                })
                .collect();
            assert_eq!(forged.len(), usize::from(!granted));
            assert!(forged.iter().all(|e| e["data"]["outcome"] == "rejected"));
            codex.assert_no_failed_assertions();
        }
    }
}

#[tokio::test]
async fn configured_codex_policy_changed_native_input_rejects_stale_grant() {
    for policy in ["auto_approve", "auto_deny"] {
        let codex = Codex::new();
        let changes = |name| json!([{"path":codex.case.cwd.join(name),"kind":{"type":"add"},"diff":"Synthetic"}]);
        let mut traffic = vec![
            notify(
                "item/started",
                json!({"threadId":ID,"turnId":TURN,"item":{"id":"file-1","type":"fileChange","changes":changes("old.txt"),"status":"inProgress"}}),
            ),
            json!({"send":{"id":"srv-1","method":"item/fileChange/requestApproval","params":{"threadId":ID,"turnId":TURN,"itemId":"file-1","grantRoot":null,"environmentId":"local"}}}),
            json!({"wait_for_file":"change-input"}),
            notify(
                "item/fileChange/patchUpdated",
                json!({"threadId":ID,"turnId":TURN,"itemId":"file-1","changes":changes("new.txt")}),
            ),
            json!({"expect":{"id":"srv-1","result":{"decision":"decline"}},"exact":true}),
            json!({"wait_for_file":"stale-checked"}),
        ];
        traffic.extend(answer("Answer"));
        codex.script(codex.turn(traffic));
        let mut request = codex.request();
        request.approval_policy = Some(policy.into());
        let base = codex.base.clone();
        let hold = std::sync::Arc::new(transport::ApprovalHold::default());
        let (result, events) = transport::TEST_APPROVAL_HOLD
            .scope(
                hold.clone(),
                codex.case.run_controlled(
                    request,
                    codex.case.fixture(),
                    vec![],
                    |writer, _, inbound| {
                        queued_policy_change(
                            writer,
                            inbound,
                            base.join("change-input"),
                            "accept",
                            policy,
                            hold,
                            false,
                        )
                    },
                ),
            )
            .await;
        assert_eq!(result["result"]["status"], "succeeded", "{result}");
        assert!(events.iter().all(|e| e["kind"] != "approval_resolved"));
        assert!(!codex.base.join("effect").exists());
        policy_assertions::native_reply(
            &codex.records(),
            |x| x["id"] == "srv-1",
            json!({"id":"srv-1","result":{"decision":"decline"}}),
        );
        codex.assert_no_failed_assertions();
    }
}

#[tokio::test]
async fn configured_codex_policy_stalled_interruption_uses_virtual_time() {
    for policy in ["auto_approve", "auto_deny"] {
        let codex = Codex::new();
        codex.script(codex.turn(vec![
            json!({"touch":"policy-running"}),
            json!({"expect":{"id":9,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN}},"exact":true}),
            json!({"touch":"policy-interrupted"}), json!({"expect_eof":true}), json!({"touch":"policy-eof"}),
        ]));
        let mut request = codex.request();
        request.approval_policy = Some(policy.into());
        stalled_policy_cancel(&codex.case, request, codex.case.fixture()).await;
        assert_eq!(
            codex
                .records()
                .iter()
                .filter(|x| x["received"]["method"] == "turn/interrupt")
                .count(),
            1
        );
        codex.assert_no_failed_assertions();
    }
}

pub(super) fn delta_case() -> (Case, RunFrame, Fixture) {
    let codex = Codex::new();
    let traffic = vec![
        message("item/started", "m1", Some("final_answer"), ""),
        notify(
            "item/agentMessage/delta",
            json!({"threadId":ID,"turnId":TURN,"itemId":"m1","delta":"Answer"}),
        ),
        json!({"wait_for_file":"delta-release","timeout_ms":FIXTURE_BUDGET.as_millis()}),
        json!({"touch":"delta-completed"}),
        message("item/completed", "m1", Some("final_answer"), "Answer"),
        completed("completed"),
    ];
    codex.script(codex.turn(traffic));
    let request = codex.request();
    let fixture = codex.case.fixture();
    (codex.case, request, fixture)
}

#[tokio::test]
async fn model_family_resolves_with_same_server_and_attests_before_prompt() {
    for mismatch in [false, true] {
        let codex = Codex::new();
        let mut steps = codex.turn(answer("Answer"));
        let start = steps.iter().position(|step| step["expect"]["method"] == "thread/start").unwrap();
        if mismatch {
            steps[start + 1]["send"]["result"]["model"] = json!("gpt-5.6-luna");
            // The adapter rechecks trust, then compares the opened model.
            steps.truncate(start + 4);
            steps.push(json!({"expect_eof": true}));
        }
        let row = |id| json!({"id":id,"model":id,"displayName":"Luna","hidden":false,
            "supportedReasoningEfforts":[{"reasoningEffort":"low"}]});
        let catalog = [
            json!({"expect":{"id":5,"method":"model/list","params":{"limit":50,"cursor":null,"includeHidden":false}},"exact":true}),
            json!({"send":{"id":5,"result":{"data":[row(MODEL),row("gpt-5.6-luna")],"nextCursor":null}}}),
        ];
        for step in &mut steps[start..] {
            for kind in ["expect", "send"] {
                if let Some(id) = step[kind]["id"].as_u64() {
                    step[kind]["id"] = json!(id + 1);
                }
            }
        }
        steps.splice(start..start, catalog);
        codex.script(steps);
        let mut request = codex.request();
        request.selection.model = None;
        request.model_family = Some("luna".into());
        let (result, _) = codex.case.run(request, codex.case.fixture()).await;
        assert_eq!(result["result"]["resolved_model"], MODEL, "{result}");
        if mismatch {
            assert_eq!(result["result"]["error"]["code"], "model_selection_mismatch", "{result}");
            assert!(codex.methods().iter().all(|method| method != "turn/start"));
        } else {
            assert_eq!(result["result"]["status"], "succeeded", "{result}");
            assert_eq!(result["result"]["actual_model"], MODEL);
        }
        assert_eq!(codex.sessions(), 1);
        codex.assert_no_failed_assertions();
    }
}

#[tokio::test]
async fn model_family_refuses_unknown_family_before_thread() {
    let codex = Codex::new();
    let mut steps = codex.preflight(Codex::account(), Value::Null, codex.trusted());
    steps.extend([
        json!({"expect":{"id":5,"method":"model/list"}}),
        json!({"send":{"id":5,"result":{"data":[],"nextCursor":null}}}),
        json!({"expect_eof":true}),
    ]);
    codex.script(steps);
    let mut request = codex.request();
    request.selection.model = None;
    request.model_family = Some("luna".into());
    let (result, _) = codex.case.run(request, codex.case.fixture()).await;
    assert_eq!(result["result"]["error"]["code"], "unknown_model_family", "{result}");
    assert!(result["result"].get("resolved_model").is_none());
    assert_eq!(codex.methods().last().unwrap(), "model/list");
    codex.assert_no_failed_assertions();
}
