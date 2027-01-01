use super::*;
use crate::system::platform::TemporaryDirectory;
use std::fs;

struct Case {
    root: TemporaryDirectory,
    cwd: PathBuf,
    home: PathBuf,
    adapter: PathBuf,
}
impl Case {
    fn new(turn: Vec<Value>) -> Self {
        let root = TemporaryDirectory::for_test();
        let base = crate::system::platform::resolve(root.path()).unwrap();
        let cwd = base.join("workspace");
        let home = base.join("home");
        crate::system::platform::create_private_directory(&cwd).unwrap();
        crate::system::platform::create_private_directory(&home).unwrap();
        fs::write(base.join("native.json"), json!({"observe":"native-observed.jsonl", "run":{"steps":[{"read_stdin":{"expect":"Synthetic\n\"escaped\""}}]}}).to_string()).unwrap();
        let adapter = base.join("adapter.json");
        fs::write(
            &adapter,
            json!({"case_dir": base, "adapter": {
                "start":[{"report":{}}], "turns":[turn], "mark_cleanup":true,
            }})
            .to_string(),
        )
        .unwrap();
        Self {
            root,
            cwd,
            home,
            adapter,
        }
    }
    fn fixture(&self) -> Fixture {
        Fixture {
            home: self.home.clone(),
            adapter: self.adapter.clone(),
            workspace_trusted: true,
            managed: Default::default(),
            environment: crate::account::auth::configured_environment(
                &[
                    ("HOME".into(), self.home.clone().into_os_string()),
                    ("USERPROFILE".into(), self.home.clone().into_os_string()),
                    // Windows Codex uses the account profile, not USERPROFILE.
                    (
                        "CODEX_HOME".into(),
                        self.home.join(".codex").into_os_string(),
                    ),
                ]
                .into(),
            )
            .unwrap(),
        }
    }
    fn request(&self) -> RunFrame {
        // S2a's typed serve seam is the only way past the public configured refusal.
        let Inbound::Run(mut request) = crate::wire::protocol::parse_frame(json!({
            "type":"run", "run_id":"configured", "provider":"claude", "cwd":self.cwd,
            "prompt":"Synthetic\n\"escaped\"", "permissions":"prompt_only", "deadline_seconds":FIXTURE_BUDGET.as_secs_f64(),
        }).to_string().as_bytes(), true) else { panic!("run frame"); };
        request.permissions = "user_cli".into();
        request.executable = Some(vec![
            crate::rules::evidence::schema_fake_cli().to_str().unwrap().into(),
            self.root
                .path()
                .join("native.json")
                .to_str()
                .unwrap()
                .into(),
        ]);
        request
    }
    async fn run(&self, request: RunFrame, fixture: Fixture) -> (Value, Vec<Value>) {
        self.run_with_frames(request, fixture, vec![]).await
    }
    async fn run_with_frames(
        &self,
        request: RunFrame,
        fixture: Fixture,
        extra: Vec<Inbound>,
    ) -> (Value, Vec<Value>) {
        self.run_controlled(request, fixture, extra, |_, _, _| std::future::ready(()))
            .await
    }
    async fn run_controlled<F, Fut>(
        &self,
        request: RunFrame,
        fixture: Fixture,
        extra: Vec<Inbound>,
        observe: F,
    ) -> (Value, Vec<Value>)
    where
        F: FnOnce(Writer, crate::system::process::StopHandle, mpsc::Sender<Inbound>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        crate::system::process::start_test_spawner();
        let output = Writer::new();
        let writer = output.clone();
        let (ready, receive) = tokio::sync::oneshot::channel();
        let (inbound, inbound_ready) = tokio::sync::oneshot::channel();
        let count = std::rc::Rc::new(std::cell::Cell::new(0));
        let finished = count.clone();
        let evidence = vec![(request.provider, crate::system::platform::current().unwrap())];
        let serve = Box::pin(crate::rules::evidence::TEST_CONFIGURED_ROUTES.scope(
            evidence,
            crate::run_test_hooks::BEFORE_FINISHED.scope(
                Box::new(move || {
                    let _ = crate::run_test_hooks::SCREENED.try_with(|probe| {
                        let held = probe.screen.borrow().upgrade().is_some();
                        probe.held_at_finish.set(Some(held));
                    });
                    finished.set(finished.get() + 1)
                }),
                FIXTURE.scope(
                    fixture,
                    crate::serve(|_, sender, _, stop| {
                        assert!(ready.send(stop).is_ok());
                        assert!(inbound.send(sender.clone()).is_ok());
                        sender.try_send(Inbound::Run(request)).unwrap();
                        for frame in extra {
                            sender.try_send(frame).unwrap();
                        }
                        // Retain the reader until completion, without sending EOF.
                        Ok((writer, move || drop(sender)))
                    }),
                ),
            ),
        ));
        let observer = async {
            let stop = receive.await.unwrap();
            observe(output.clone(), stop, inbound_ready.await.unwrap()).await;
        };
        tokio::time::timeout((FIXTURE_BUDGET * 2).max(CONTROL_TIMEOUT * 2), async {
            tokio::join!(serve, observer);
        })
        .await
        .expect("serve/observer barrier");
        assert_eq!(count.get(), 1, "exactly one terminal publication");
        let result = output.take_finished_for_test().unwrap();
        assert!(output.take_finished_for_test().is_none());
        let mut frames = Vec::new();
        // Inspect both ordinary and protected frames through the production encoder in later wire tests.
        while let Some(frame) = output.take_event_for_one_turn_test() {
            frames.push(frame);
        }
        (result, frames)
    }
}
/// Exercise the actual line parser and stdout serializer, including their threads.
async fn wire_run(
    case: &Case,
    request: RunFrame,
    fixture: Fixture,
    cancel_start: bool,
) -> Vec<Value> {
    wire_run_mode(case, request, fixture, cancel_start, false, None).await
}

async fn wire_run_mode(
    case: &Case,
    request: RunFrame,
    fixture: Fixture,
    cancel_start: bool,
    cancel_delta: bool,
    expected_error: Option<&str>,
) -> Vec<Value> {
    use std::io::{BufRead, BufReader, Write};
    crate::system::process::start_test_spawner();
    let (input, mut send) = std::io::pipe().unwrap();
    let (output, sink) = std::io::pipe().unwrap();
    let (events, mut receive) = mpsc::channel(128);
    let collector = std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            let frame: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if events.blocking_send(frame).is_err() {
                break;
            }
        }
    });
    let provider = request.provider;
    let frame = json!({"type":"run","run_id":request.run_id,"provider":provider.name(),"cwd":request.cwd,
        "prompt":request.prompt,"permissions":"user_cli","workspace_trusted":true,"deadline_seconds":request.deadline_seconds,
        "event_window":{"frames":1,"bytes":33554432}, "answer_deltas":request.answer_deltas,
        "model":request.selection.model,"effort":request.selection.effort,"executable":request.executable});
    let marker = case.root.path().join("wire-startup");
    let serve = Box::pin(crate::rules::evidence::TEST_CONFIGURED_DELTA_ROUTES.scope(
        if request.answer_deltas {
            vec![(provider, crate::system::platform::current().unwrap())]
        } else {
            vec![]
        },
        crate::rules::evidence::TEST_CONFIGURED_ROUTES.scope(
            vec![(provider, crate::system::platform::current().unwrap())],
            FIXTURE.scope(
                fixture,
                crate::serve(move |identity, sender, close, stop| {
                    let (writer, thread) = Writer::start_sink(identity, move || sink)?;
                    let reader_writer = writer.clone();
                    std::thread::spawn(move || {
                        crate::wire::protocol::read_frames(
                            &mut BufReader::new(input),
                            sender,
                            close,
                            stop,
                            reader_writer,
                        )
                    });
                    Ok((writer, move || thread.join().unwrap()))
                }),
            ),
        ),
    ));
    let release = case.root.path().join("delta-release");
    let completion = case.root.path().join("delta-completed");
    let observer = async move {
        let mut frames = Vec::new();
        assert_eq!(receive.recv().await.unwrap()["type"], "hello");
        writeln!(send, "{frame}").unwrap();
        if cancel_start {
            barrier(&marker).await;
            writeln!(send, "{{\"type\":\"cancel\"}}").unwrap();
        }
        let mut barrier = false;
        while let Some(frame) = receive.recv().await {
            if frame["type"] == "commands_done" {
                barrier = true;
            }
            if !barrier
                && matches!(
                    frame["kind"].as_str(),
                    Some("approval_request" | "approval_resolved" | "answer_delta")
                )
            {
                writeln!(send, "{}", json!({"type":"event_credit","session_ref":"configured","through":frame["sequence"]})).unwrap();
            }
            if frame["kind"] == "answer_delta" {
                assert_eq!(frame["text"], "Answer");
                assert!(
                    !completion.exists(),
                    "native completion preceded public wire delivery"
                );
                if cancel_delta {
                    writeln!(send, "{{\"type\":\"cancel\"}}").unwrap();
                } else {
                    fs::write(&release, []).unwrap();
                }
            }
            if frame["kind"] == "approval_request" {
                let decisions = frame["data"]["decisions"].as_array().unwrap();
                let decision = decisions
                    .iter()
                    .find(|d| *d == "deny" || *d == "decline")
                    .unwrap();
                writeln!(send, "{}", json!({"type":"approval_reply","command_id":"wire-reply","request_id":frame["data"]["request_id"],"decision":decision})).unwrap();
            }
            let finished = frame["type"] == "finished";
            frames.push(frame);
            if finished {
                break;
            }
        }
        assert!(barrier, "negotiated run must seal commands");
        frames
    };
    let (code, frames) =
        tokio::time::timeout(FIXTURE_BUDGET * 3, async { tokio::join!(serve, observer) })
            .await
            .expect("wire transport settled");
    assert_eq!(code, 0);
    collector.join().unwrap();
    assert_eq!(frames.iter().filter(|f| f["type"] == "finished").count(), 1);
    if let Some(code) = expected_error {
        assert_eq!(
            frames.last().unwrap()["result"]["error"]["code"],
            code,
            "{frames:?}"
        );
    } else if cancel_start || cancel_delta {
        assert_eq!(
            frames.last().unwrap()["result"]["status"],
            "cancelled",
            "{frames:?}"
        );
    } else {
        assert_eq!(
            frames.last().unwrap()["result"]["status"],
            "succeeded",
            "{frames:?}"
        );
        assert_eq!(
            frames.iter().filter(|f| f["kind"] == "started").count(),
            1,
            "{frames:?}"
        );
        assert!(
            frames
                .iter()
                .any(|f| f["kind"] == "answer_snapshot" && f["text"] == "Answer"),
            "{frames:?}"
        );
        assert!(
            request.answer_deltas
                || frames.iter().any(|f| f["kind"] == "command_result"
                    && f["data"]["command_id"] == "wire-reply"
                    && f["data"]["outcome"] == "accepted"),
            "{frames:?}"
        );
    }
    frames
}

fn success() -> Vec<Value> {
    vec![
        json!({"event":{"kind":"answer_snapshot","data":{"text":"Answer"}}}),
        json!({"finish":"completed"}),
    ]
}

/// Each installation has its own observations, so selection cannot hide an extra turn.
fn candidate_pair(case: &Case, provider: &str, old: &str, scenario: &Path) -> Vec<PathBuf> {
    let source: Value = serde_json::from_slice(&fs::read(scenario).unwrap()).unwrap();
    ["a", "b"]
        .into_iter()
        .map(|slot| {
            let root = case.root.path().join(slot);
            fs::create_dir(&root).unwrap();
            let executable = root.join(format!("{provider}.exe"));
            fake_cli::executable::copy(crate::rules::evidence::schema_fake_cli(), &executable).unwrap();
            let mut script = source.clone();
            script["observe"] = json!("candidate.jsonl");
            if slot == "a" {
                script["version"] = json!(old);
            }
            fs::write(
                root.join(format!("{provider}.exe.scenario.json")),
                script.to_string(),
            )
            .unwrap();
            executable
        })
        .collect()
}
fn assert_only_second_candidate_inferred(case: &Case, provider: &str) {
    for (slot, expected) in [("a", 0), ("b", 1)] {
        let records =
            fs::read_to_string(case.root.path().join(slot).join("candidate.jsonl")).unwrap();
        let runs = records
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|r| {
                let Some(argv) = r["argv"].as_array() else {
                    return false;
                };
                if provider == "claude" {
                    argv.iter().any(|a| a == "--print")
                } else {
                    argv.first().is_some_and(|a| a == "app-server") && argv.len() > 2
                }
            })
            .count();
        assert_eq!(
            runs, expected,
            "{provider} candidate {slot} inference count"
        );
    }
}

#[tokio::test]
async fn configured_serve_sends_one_prompt_and_settles_before_finished() {
    for answer_deltas in [false, true] {
        let case = Case::new(success());
        let mut request = case.request();
        request.answer_deltas = answer_deltas;
        if answer_deltas {
            assert!(crate::rules::evidence::configured_deltas(
                request.provider,
                crate::system::platform::current().unwrap()
            ));
        }
        let probe = std::rc::Rc::new(crate::run_test_hooks::ScreenProbe::default());
        let run = case.run(request, case.fixture());
        let (result, events) = crate::run_test_hooks::SCREENED.scope(probe.clone(), run).await;
        assert_eq!(probe.held_at_finish.get(), Some(true), "screening released before publication");
        assert_eq!(result["result"]["status"], "succeeded", "{result}");
        assert_eq!(result["result"]["text"], "Answer");
        assert_eq!(result["result"]["native_session_id"], Value::Null);
        assert_eq!(events.iter().filter(|e| e["kind"] == "started").count(), 1);
        assert!(case.root.path().join("cleanup-started").exists());
        let report: Value = serde_json::from_slice(
            &fs::read(case.root.path().join("adapter-observed.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["turns"], 1);
        let native = fs::read_to_string(case.root.path().join("native-observed.jsonl")).unwrap();
        assert_eq!(
            native
                .lines()
                .filter(|line| serde_json::from_str::<Value>(line)
                    .unwrap()
                    .get("argv")
                    .is_some())
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn configured_screening_refuses_before_adapter_load() {
    let case = Case::new(success());
    fs::create_dir_all(case.home.join(".claude")).unwrap();
    fs::write(
        case.home.join(".claude/settings.json"),
        r#"{"apiKeyHelper":"private-canary"}"#,
    )
    .unwrap();
    let mut fixture = case.fixture();
    fixture.adapter = case.home.join("missing-adapter");
    let (result, events) = case.run(case.request(), fixture).await;
    assert_eq!(result["result"]["error"]["code"], "unsupported_setting");
    assert!(!result.to_string().contains("private-canary"));
    assert!(events.is_empty());
    assert!(!case.root.path().join("cleanup-started").exists());
}

#[tokio::test]
async fn configured_refuses_missing_consent_and_feature_combinations() {
    let case = Case::new(success());
    for variant in 0..5 {
        let mut request = case.request();
        let mut fixture = case.fixture();
        match variant {
            0 => fixture.workspace_trusted = false,
            1 => request.persistent = true,
            2 => {
                request.answer_deltas = true;
                request.output_schema = Some(serde_json::from_str(r#"{"type":"object"}"#).unwrap());
            }
            3 => request.resume_session_id = Some("opaque".into()),
            _ => request.prompt = "x".repeat(MAX_PROMPT_BYTES + 1),
        }
        let (result, events) = case.run(request, fixture).await;
        assert_eq!(result["result"]["status"], "failed", "{result}");
        if variant == 2 {
            let error = &result["result"]["error"];
            assert_eq!(error["code"], "unsupported_setting", "{result}");
            let message = error["message"].as_str().unwrap();
            assert!(message.contains("output_schema"), "{message}");
            assert!(message.contains("answer_deltas"), "{message}");
        }
        assert!(events.is_empty());
    }
}

#[tokio::test]
async fn configured_requires_successful_completion_even_without_text() {
    for (terminal, status) in [
        (json!({"exit":true}), "failed"),
        (json!({"finish":"completed"}), "succeeded"),
        (json!({"finish":"failed"}), "failed"),
    ] {
        let case = Case::new(vec![terminal]);
        let (result, _) = case.run(case.request(), case.fixture()).await;
        assert_eq!(result["result"]["status"], status, "{result}");
        assert_eq!(
            result["result"]["text"].as_str(),
            (status == "succeeded").then_some("")
        );
    }
}

#[tokio::test]
async fn configured_native_exit_and_record_limits_are_authoritative() {
    for (bytes, code, expected) in [
        (NATIVE_RECORD_LIMIT - 1, 0, "succeeded"),
        (NATIVE_RECORD_LIMIT, 0, "failed"),
        (0, 7, "failed"),
    ] {
        let case = Case::new(success());
        fs::write(case.root.path().join("native.json"), json!({"run":{
            "steps":[{"read_stdin":{"expect":"Synthetic\n\"escaped\""}}, {"stdout":format!("{}\n", "x".repeat(bytes))}, {"exit":code}]}
        }).to_string()).unwrap();
        let (result, _) = case.run(case.request(), case.fixture()).await;
        assert_eq!(result["result"]["status"], expected, "{result}");
    }
}

#[tokio::test]
async fn configured_answer_limit_boundary_and_overflow() {
    for bytes in [
        crate::run::operation::MAX_ANSWER_BYTES,
        crate::run::operation::MAX_ANSWER_BYTES + 1,
    ] {
        let case = Case::new(vec![
            json!({"event":{"kind":"answer_snapshot","data":{"text":"x".repeat(bytes)}}}),
            json!({"finish":"completed"}),
        ]);
        let (result, _) = case.run(case.request(), case.fixture()).await;
        assert_eq!(
            result["result"]["status"],
            if bytes == crate::run::operation::MAX_ANSWER_BYTES {
                "succeeded"
            } else {
                "failed"
            },
            "{}",
            result["result"]["error"]
        );
    }
}

#[tokio::test]
async fn configured_escaped_prompt_boundary_stays_on_stdin() {
    let case = Case::new(success());
    let mut request = case.request();
    request.prompt = "\"".repeat(MAX_PROMPT_BYTES);
    fs::write(case.root.path().join("native.json"), json!({"observe":"native-observed.jsonl", "run":{"steps":[{"read_stdin":{"expect":request.prompt}}]}}).to_string()).unwrap();
    let (result, _) = case.run(request, case.fixture()).await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    let observations = fs::read_to_string(case.root.path().join("native-observed.jsonl")).unwrap();
    // The scenario carries its synthetic expectation, argv never carries the prompt.
    assert!(observations.lines().all(|line| {
        serde_json::from_str::<Value>(line).unwrap()["argv"]
            .to_string()
            .len()
            < MAX_PROMPT_BYTES
    }));
}

#[tokio::test]
async fn configured_deadline_interrupts_stalled_script_and_cleans_up() {
    let case = Case::new(vec![
        json!({"await_interrupt":true}),
        json!({"await_close":true}),
    ]);
    let mut request = case.request();
    request.deadline_seconds = 0.5;
    let (result, _) = case.run(request, case.fixture()).await;
    assert_eq!(result["result"]["status"], "timed_out", "{result}");
    assert!(case.root.path().join("cleanup-started").exists());
    let report: Value =
        serde_json::from_slice(&fs::read(case.root.path().join("adapter-observed.json")).unwrap())
            .unwrap();
    assert_eq!(report["interrupted"], true);
}

#[tokio::test]
async fn configured_startup_mismatch_never_writes_prompt() {
    let case = Case::new(success());
    let mut script: Value = serde_json::from_slice(&fs::read(&case.adapter).unwrap()).unwrap();
    script["adapter"]["start"] = json!([{"report":{"cwd":"elsewhere"}}]);
    fs::write(&case.adapter, script.to_string()).unwrap();
    let (result, _) = case.run(case.request(), case.fixture()).await;
    assert_eq!(result["result"]["status"], "failed", "{result}");
    assert!(!case.root.path().join("native-observed.jsonl").exists());
}

#[tokio::test]
async fn typed_routes_preserve_restricted_permissions() {
    let case = Case::new(success());
    let mut request = case.request();
    request.permissions = "prompt_only".into();
    assert!(matches!(
        crate::providers::RunLaunch::select(&request, false).unwrap(),
        crate::providers::RunLaunch::Restricted(
            crate::providers::Permission::PromptOnly,
            crate::providers::Session::Ephemeral
        )
    ));
    request.permissions = "workspace_read".into();
    let selected = crate::providers::RunLaunch::select(&request, false);
    if crate::system::platform::current() == Some(crate::system::platform::Platform::Darwin) {
        assert!(matches!(
            selected.unwrap(),
            crate::providers::RunLaunch::Restricted(
                crate::providers::Permission::WorkspaceRead,
                crate::providers::Session::Ephemeral
            )
        ));
    }
}

#[tokio::test]
async fn configured_ordinary_overflow_keeps_the_final_snapshot() {
    let case = Case::new(vec![
        json!({"snapshots":{"count":1024,"text_bytes":16}}),
        json!({"event":{"kind":"answer_snapshot","data":{"text":"Final"}}}),
        json!({"finish":"completed"}),
    ]);
    let (result, events) = case.run(case.request(), case.fixture()).await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    assert_eq!(result["result"]["text"], "Final");
    assert_eq!(events.iter().filter(|e| e["kind"] == "started").count(), 1);
    assert!(events.len() <= crate::wire::protocol::WRITER_QUEUE + 2);
}

fn card(name: &str) -> Value {
    json!({"approval":{"kind":"tool","preview_complete":true,"decisions":["allow","deny","cancel"],
        "action":{"tool":"Write","input":{},"paths":[]}}, "as":name})
}

#[tokio::test]
async fn configured_pending_cards_resolve_without_reader_or_reply() {
    let mut turn = vec![
        json!({"snapshots":{"count":1024,"text_bytes":16}}),
        card("one"),
        card("two"),
    ];
    turn.extend(success());
    let case = Case::new(turn);
    let (result, events) = case.run(case.request(), case.fixture()).await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    let requests: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "approval_request")
        .collect();
    let resolutions: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "approval_resolved")
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(resolutions.len(), 2);
    for request in requests {
        assert_eq!(
            resolutions
                .iter()
                .filter(|e| e["data"]["request_id"] == request["data"]["request_id"])
                .count(),
            1
        );
    }
    let report: Value =
        serde_json::from_slice(&fs::read(case.root.path().join("adapter-observed.json")).unwrap())
            .unwrap();
    assert!(
        report["replies"]
            .as_array()
            .unwrap()
            .iter()
            .all(|reply| reply["decision"] == "deny")
    );
}

#[tokio::test]
async fn configured_malformed_input_is_invalid_request() {
    let case = Case::new(success());
    let extra = Inbound::Command(
        "second".into(),
        json!({"type":"send", "text":"Second prompt"})
            .as_object()
            .unwrap()
            .clone(),
    );
    let (result, _) = case
        .run_with_frames(case.request(), case.fixture(), vec![extra])
        .await;
    assert_eq!(result["result"]["status"], "failed");
    assert_eq!(result["result"]["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn configured_saturated_control_reserve_fails_closed() {
    for policy in [None, Some("auto_approve"), Some("auto_deny")] {
        let mut turn: Vec<_> = (0..260).map(|i| card(&format!("card-{i}"))).collect();
        turn.extend(success());
        let case = Case::new(turn);
        let mut request = case.request();
        request.approval_policy = policy.map(str::to_owned);
        let (result, _) = case.run(request, case.fixture()).await;
        assert_eq!(result["result"]["status"], "failed", "{result}");
        let report: Value = serde_json::from_slice(
            &fs::read(case.root.path().join("adapter-observed.json")).unwrap(),
        )
        .unwrap();
        assert!(
            report["replies"]
                .as_array()
                .unwrap()
                .iter()
                .all(|reply| reply["decision"] != "allow")
        );
    }
}

#[tokio::test]
async fn configured_blocked_input_early_eof_and_descendants_settle() {
    for steps in [
        json!([{"wait_for_file":"never-released"}]),
        json!([{"close_stdio":true},{"wait_for_file":"never-released"}]),
        json!([{"spawn":{"steps":[{"wait_for_file":"never-released"}]}},{"exit":0}]),
    ] {
        let case = Case::new(success());
        fs::write(
            case.root.path().join("native.json"),
            json!({"run":{"steps":steps}}).to_string(),
        )
        .unwrap();
        let mut request = case.request();
        request.deadline_seconds = 0.5;
        request.prompt = "x".repeat(MAX_PROMPT_BYTES);
        let (result, _) = case.run(request, case.fixture()).await;
        assert_ne!(result["result"]["status"], "succeeded", "{result}");
        assert!(case.root.path().join("cleanup-started").exists());
    }
}

#[tokio::test]
async fn configured_and_clean_serve_routes_keep_separate_environments_in_both_orders_and_overlap() {
    for (reverse, overlap, override_root) in [
        (false, false, false),
        (true, false, false),
        (false, true, true),
    ] {
        let case = Case::new(success());
        let setup = case.home.join(".claude");
        fs::create_dir_all(&setup).unwrap();
        fs::write(setup.join("settings.json"), "{}").unwrap();
        let profiles = if cfg!(windows) {
            case.home.join("roaming/Anthropic")
        } else if reverse {
            case.home.join("xdg/anthropic")
        } else {
            case.home.join(".config/anthropic")
        };
        fs::create_dir_all(profiles.join("configs")).unwrap();
        for file in ["active_config", "configs/default.json"] {
            fs::write(profiles.join(file), b"\xffSYNTHETIC_SELECTOR").unwrap();
        }
        fs::write(case.root.path().join("native.json"), json!({
            "observe":"native-observed.jsonl",
            "record_env":["HOME", "XDG_CONFIG_HOME", "APPDATA", "CLAUDE_CONFIG_DIR", "ANTHROPIC_CONFIG_DIR", "ANTHROPIC_PROFILE", "ANTHROPIC_API_KEY"],
            "account":{"result":{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"pro"}},
            "run":{"steps":[{"expect_anthropic_profiles":true},{"read_stdin":{"expect":"Synthetic\n\"escaped\""}},
                {"emit":{"type":"system","subtype":"init","tools":[],"mcp_servers":[]}},
                {"emit":{"type":"result","subtype":"success","is_error":false,"result":"Answer"}}]}
        }).to_string()).unwrap();
        let case_ref = &case;
        let setup_ref = &setup;
        let profiles_ref = &profiles;
        let run = |configured: bool| async move {
            let case = case_ref;
            let setup = setup_ref;
            let mut request = case.request();
            let mut fixture = case.fixture();
            let mut source = fixture.environment.clone();
            source.insert("CLAUDE_CONFIG_DIR".into(), setup.clone().into_os_string());
            if cfg!(windows) {
                source.insert("APPDATA".into(), case.home.join("roaming").into_os_string());
            } else if reverse {
                source.insert(
                    "XDG_CONFIG_HOME".into(),
                    case.home.join("xdg").into_os_string(),
                );
            }
            if override_root {
                source.insert(
                    "ANTHROPIC_CONFIG_DIR".into(),
                    profiles_ref.as_os_str().into(),
                );
                source.insert("ANTHROPIC_PROFILE".into(), "default".into());
            }
            source.insert("ANTHROPIC_API_KEY".into(), "synthetic-api-key".into());
            fixture.environment = configured_run_environment(&source, Provider::Claude).unwrap();
            if !configured {
                request.permissions = "prompt_only".into();
            }
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(result["result"]["status"], "succeeded", "{result}");
        };
        if overlap {
            tokio::join!(run(true), run(false));
        } else {
            run(reverse).await;
            run(!reverse).await;
        }
        let observations =
            fs::read_to_string(case.root.path().join("native-observed.jsonl")).unwrap();
        let runs: Vec<Value> = observations
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|frame| {
                frame["argv"]
                    .as_array()
                    .is_some_and(|argv| argv.iter().any(|a| a == "exec" || a == "--print"))
            })
            .collect();
        assert_eq!(runs.len(), 2);
        assert!(!observations.contains("SYNTHETIC_SELECTOR"));
        for frame in &runs {
            assert!(frame["env"]["ANTHROPIC_API_KEY"].is_null());
            if frame["env"]["CLAUDE_CONFIG_DIR"].is_null() {
                let root = Path::new(frame["env"]["ANTHROPIC_CONFIG_DIR"].as_str().unwrap());
                assert_ne!(root, profiles);
                assert!(root.is_absolute());
                assert!(
                    !root.parent().unwrap().exists(),
                    "restricted profile directory leaked"
                );
                assert!(frame["env"]["ANTHROPIC_PROFILE"].is_null());
                assert!(
                    frame["argv"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|a| a == "--restricted")
                );
            } else if override_root {
                assert_eq!(
                    Path::new(frame["env"]["ANTHROPIC_CONFIG_DIR"].as_str().unwrap()),
                    profiles
                );
                assert_eq!(frame["env"]["ANTHROPIC_PROFILE"], "default");
            } else {
                assert!(frame["env"]["ANTHROPIC_CONFIG_DIR"].is_null());
                assert!(frame["env"]["ANTHROPIC_PROFILE"].is_null());
                let (key, suffix) = if cfg!(windows) {
                    ("APPDATA", "Anthropic")
                } else if reverse {
                    ("XDG_CONFIG_HOME", "anthropic")
                } else {
                    ("HOME", ".config/anthropic")
                };
                assert_eq!(
                    Path::new(frame["env"][key].as_str().unwrap()).join(suffix),
                    profiles
                );
            }
        }
        if overlap {
            assert_eq!(
                runs.iter()
                    .filter(|frame| !frame["env"]["CLAUDE_CONFIG_DIR"].is_null())
                    .count(),
                1
            );
            continue;
        }
        for (frame, configured) in runs.iter().zip([reverse, !reverse]) {
            assert_eq!(!frame["env"]["CLAUDE_CONFIG_DIR"].is_null(), configured);
        }
    }
}

#[tokio::test]
async fn restricted_claude_removes_profile_directory_after_failure_and_cancellation() {
    for cancel in [false, true] {
        let case = Case::new(success());
        let next = if cancel {
            json!({"wait_for_file":"never-released"})
        } else {
            json!({"exit":1})
        };
        fs::write(case.root.path().join("native.json"), json!({
            "observe":"native-observed.jsonl",
            "record_env":["ANTHROPIC_CONFIG_DIR"],
            "account":{"result":{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"pro"}},
            "run":{"steps":[{"expect_anthropic_profiles":true}, {"touch":"profile-checked"}, next]}
        }).to_string()).unwrap();
        let mut request = case.request();
        request.permissions = "prompt_only".into();
        let marker = case.root.path().join("profile-checked");
        let (result, _) = case
            .run_controlled(request, case.fixture(), vec![], |_, stop, _| async move {
                if cancel {
                    while !marker.is_file() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    stop.request(StopReason::Cancel);
                }
            })
            .await;
        assert_eq!(
            result["result"]["status"],
            if cancel { "cancelled" } else { "failed" }
        );
        assert!(case.root.path().join("profile-checked").is_file());
        let observations =
            fs::read_to_string(case.root.path().join("native-observed.jsonl")).unwrap();
        let run = observations
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|frame| {
                frame["argv"]
                    .as_array()
                    .is_some_and(|argv| argv.iter().any(|arg| arg == "--print"))
            })
            .unwrap();
        let profile = Path::new(run["env"]["ANTHROPIC_CONFIG_DIR"].as_str().unwrap());
        assert!(!profile.parent().unwrap().exists());
    }
}

#[tokio::test]
async fn configured_accept_only_is_natively_denied_without_a_card() {
    let mut request = card("accept-only");
    request["approval"]["decisions"] = json!(["allow"]);
    let mut turn = vec![request];
    turn.extend(success());
    let case = Case::new(turn);
    let (result, events) = case.run(case.request(), case.fixture()).await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    assert!(events.iter().all(|e| e["kind"] != "approval_request"));
    let report: Value =
        serde_json::from_slice(&fs::read(case.root.path().join("adapter-observed.json")).unwrap())
            .unwrap();
    assert_eq!(report["replies"][0]["decision"], "deny");
}

#[test]
fn configured_scope_keeps_native_refusal_and_removes_lasting_grants() {
    for unsafe_scope in [false, true] {
        let mut request = approval::Request {
            evidence: None,
            key: approval::Key {
                instance: 0,
                generation: 1,
                turn: 1,
                request: "scope".into(),
                item: None,
                owner: None,
                ticket: None,
            },
            credit: None,
            preview: json!({"kind":"tool","preview_complete":!unsafe_scope,"_automatic_scope":!unsafe_scope,
                "decisions":["allow","allow_for_session","deny"], "action":{"tool":"Write","input":{},"paths":[],"rule":{"scope":"session","text":"rule"}}}),
        };
        restrict_request(&mut request);
        assert_eq!(
            request.preview["decisions"],
            if unsafe_scope {
                json!(["deny"])
            } else {
                json!(["allow", "deny"])
            }
        );
    }
}

#[tokio::test]
async fn configured_argument_budget_refuses_before_native_exec() {
    let case = Case::new(success());
    let mut request = case.request();
    request
        .executable
        .as_mut()
        .unwrap()
        .push("x".repeat(1024 * 1024));
    let (result, _) = case.run(request, case.fixture()).await;
    assert_eq!(
        result["result"]["error"]["code"], "invalid_request",
        "{result}"
    );
    assert!(!case.root.path().join("native-observed.jsonl").exists());
}

#[test]
fn configured_sdk_frame_boundary_including_newline_and_escaped_data() {
    use crate::wire::protocol::{MAX_SDK_FRAME, read_line};
    let prefix = b"{\"type\":\"cancel\",\"ignored\":\"";
    let suffix = b"\"}\n";
    let mut frame = prefix.to_vec();
    let remaining = MAX_SDK_FRAME - prefix.len() - suffix.len();
    for _ in 0..remaining / 2 {
        frame.extend_from_slice(b"\\\"");
    }
    if remaining % 2 == 1 {
        frame.push(b'x');
    }
    frame.extend_from_slice(suffix);
    assert_eq!(frame.len(), MAX_SDK_FRAME);
    assert!(matches!(
        crate::wire::protocol::parse_frame(
            &read_line(&mut std::io::Cursor::new(&frame))
                .unwrap()
                .unwrap(),
            false
        ),
        Inbound::Cancel
    ));
    frame.insert(prefix.len(), b'x');
    assert!(read_line(&mut std::io::Cursor::new(&frame)).is_err());
}

#[tokio::test]
async fn configured_source_change_before_prompt_refuses_native_launch() {
    let case = Case::new(success());
    fs::create_dir(case.cwd.join(".claude")).unwrap();
    let mut script: Value = serde_json::from_slice(&fs::read(&case.adapter).unwrap()).unwrap();
    script["adapter"]["start"] = json!([{"touch":"workspace/.claude/settings.json"},{"report":{}}]);
    fs::write(&case.adapter, script.to_string()).unwrap();
    let (result, _) = case.run(case.request(), case.fixture()).await;
    assert_eq!(
        result["result"]["error"]["code"], "unsupported_setting",
        "{result}"
    );
    assert!(!case.root.path().join("native-observed.jsonl").exists());
    assert!(case.root.path().join("cleanup-started").exists());
}

fn held_child(case: &Case, code: i32) {
    fs::write(case.root.path().join("native.json"), json!({"run":{"steps":[
        {"write_pid":"child-started"},{"wait_for_file":"release-child"},{"touch":"child-done"},{"exit":code}
    ]}}).to_string()).unwrap();
}
async fn barrier(path: &Path) {
    wait_file(path).await.expect("file barrier");
}

#[tokio::test]
async fn cancellation_interrupts_a_live_child_and_settles_once() {
    let case = Case::new(vec![
        json!({"await_file":"child-started"}),
        json!({"await_interrupt":true}),
        json!({"touch":"interrupt-observed"}),
        json!({"await_close":true}),
    ]);
    held_child(&case, 0);
    let (result, _) = case
        .run_controlled(case.request(), case.fixture(), vec![], |_, stop, _| {
            let case = &case;
            async move {
                barrier(&case.root.path().join("child-started")).await;
                assert!(!case.root.path().join("child-done").exists());
                stop.request(StopReason::Cancel);
            }
        })
        .await;
    assert_eq!(result["result"]["status"], "cancelled");
    assert_eq!(result["result"]["error"]["code"], "cancelled");
    assert!(case.root.path().join("interrupt-observed").exists());
    assert!(case.root.path().join("cleanup-started").exists());
    assert!(!case.root.path().join("child-done").exists());
}

#[tokio::test]
async fn published_answer_does_not_hide_a_later_nonzero_exit() {
    let mut turn = vec![json!({"await_file":"child-started"})];
    turn.extend(success());
    let case = Case::new(turn);
    held_child(&case, 7);
    let (result, _) = case
        .run_controlled(case.request(), case.fixture(), vec![], |writer, _, _| {
            let case = &case;
            async move {
                poll_fixture(|| {
                    if writer
                        .take_event_for_one_turn_test()
                        .is_some_and(|e| e["kind"] == "answer_snapshot")
                    {
                        return Some(());
                    }
                    None
                })
                .await
                .expect("answer while child alive");
                assert!(case.root.path().join("child-started").exists());
                assert!(!case.root.path().join("child-done").exists());
                fs::write(case.root.path().join("release-child"), "").unwrap();
            }
        })
        .await;
    assert_eq!(result["result"]["status"], "failed");
    assert_eq!(result["result"]["error"]["code"], "provider_error");
    assert!(case.root.path().join("child-done").exists());
}

#[tokio::test]
async fn approvals_and_saturation_are_processed_while_native_child_is_alive() {
    for count in [2, 260] {
        let mut turn = vec![json!({"await_file":"child-started"})];
        turn.extend((0..count).map(|i| card(&format!("live-{i}"))));
        turn.extend(success());
        let case = Case::new(turn);
        held_child(&case, 0);
        let (result, _) = case
            .run_controlled(case.request(), case.fixture(), vec![], |writer, _, _| {
                let case = &case;
                async move {
                    poll_fixture(|| {
                        if writer
                            .take_event_for_one_turn_test()
                            .is_some_and(|e| e["kind"] == "approval_request")
                        {
                            return Some(());
                        }
                        None
                    })
                    .await
                    .expect("approval while child alive");
                    assert!(case.root.path().join("child-started").exists());
                    assert!(!case.root.path().join("child-done").exists());
                    if count == 2 {
                        fs::write(case.root.path().join("release-child"), "").unwrap();
                    }
                }
            })
            .await;
        assert_eq!(
            result["result"]["status"],
            if count == 2 { "succeeded" } else { "failed" }
        );
        assert!(case.root.path().join("cleanup-started").exists());
    }
}

mod claude_configured {
    use super::*;
    const ID: &str = "00000000-0000-4000-8000-000000000c1a";
    pub(super) fn setup(caller: Option<&str>, managed: Option<Value>) -> (Case, RunFrame, Fixture) {
        let case = Case::new(vec![]);
        crate::system::platform::create_private_directory(&case.home.join(".claude")).unwrap();
        let mut fixture = case.fixture();
        fixture.adapter = PathBuf::new();
        let policy = case.home.join("managed-settings.json");
        if let Some(managed) = managed {
            fs::write(&policy, managed.to_string()).unwrap();
        }
        fixture.managed =
            crate::providers::claude_session::configured::Sources(Some(case.home.clone()));
        let mut request = case.request();
        request.selection.model = caller.map(str::to_owned);
        let model = "claude-managed-model";
        let init = json!({"type":"system","subtype":"init","permissionMode":"manual","cwd":case.cwd,
            "session_id":ID,"model":model,"tools":[],"mcp_servers":[],"apiKeySource":"none"});
        let script = json!([
            {"expect":{"type":"control_request","request_id":"initialize"}},
            {"send":{"type":"control_response","response":{"request_id":"initialize","subtype":"success",
                "response":{"current_permission_mode":"manual"}}}},
            {"expect":{"type":"user"}},
            {"send":init},
            {"send":{"type":"assistant","session_id":ID,"message":{"role":"assistant","model":model,
                "content":[{"type":"text","text":"Answer"}]}}},
            {"send":{"type":"result","session_id":ID,"subtype":"success","is_error":false,"uuid":"result"}}
        ]);
        fs::write(case.root.path().join("native.json"), json!({
            "version":"2.1.348 (Claude Code)", "observe":"native-observed.jsonl",
            "record_env":["HOME","CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"],
            "account":{"result":{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"pro"}},
            "session":{"script":script}
        }).to_string()).unwrap();
        (case, request, fixture)
    }
    fn records(case: &Case) -> Vec<Value> {
        fs::read_to_string(case.root.path().join("native-observed.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    pub(super) fn edit(case: &Case, update: impl FnOnce(&mut Value)) {
        let path = case.root.path().join("native.json");
        let mut value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        update(&mut value);
        fs::write(path, value.to_string()).unwrap();
    }

    #[tokio::test]
    async fn configured_claude_usage_requires_exact_attribution_and_keeps_failures() {
        for case_name in ["exact", "failure", "unattributed", "wrong_prompt", "wrong_session",
                          "missing_result_id", "nested", "unattributed_first", "replay"] {
            let (case, mut request, fixture) = setup(None, None);
            request.run_usage = true;
            edit(&case, |value| {
                let steps = value["session"]["script"].as_array_mut().unwrap();
                steps[2]["capture"] = json!({"prompt":"/uuid"});
                let frame = &mut steps[5]["send"];
                frame["user_message_uuid"] = json!({"$var":"prompt"});
                frame["usage"] = json!({"input_tokens":8,"cache_read_input_tokens":0,
                    "cache_creation_input_tokens":"bad","output_tokens":5});
                frame["num_turns"] = json!(2);
                match case_name {
                    "failure" => {
                        frame["is_error"] = json!(true);
                        frame["subtype"] = json!("error_during_execution");
                        frame["errors"] = json!(["rate limit"]);
                    }
                    "unattributed" => { frame.as_object_mut().unwrap().remove("user_message_uuid"); }
                    "missing_result_id" => { frame.as_object_mut().unwrap().remove("uuid"); }
                    "wrong_prompt" => frame["user_message_uuid"] = json!("other"),
                    "wrong_session" => frame["session_id"] = json!("other"),
                    "nested" => {
                        let top = steps[5].clone();
                        steps[5]["send"]["parent_tool_use_id"] = json!("parent");
                        steps[5]["send"]["is_error"] = json!(true);
                        steps[5]["send"]["subtype"] = json!("error_during_execution");
                        steps[5]["send"]["errors"] = json!(["rate limit"]);
                        steps[5]["send"]["usage"]["input_tokens"] = json!(99);
                        steps.push(top);
                    }
                    "unattributed_first" => {
                        let top = steps[5].clone();
                        let first = steps[5]["send"].as_object_mut().unwrap();
                        first.remove("user_message_uuid");
                        first.insert("uuid".into(), json!("earlier"));
                        steps.push(json!({"expect_eof":true}));
                        steps.push(top);
                    }
                    "replay" => frame["isReplay"] = json!(true),
                    _ => {}
                }
            });
            let (result, frames) = case.run(request, fixture).await;
            let summary = &result["result"]["usage_summary"];
            if matches!(case_name, "exact" | "failure" | "nested" | "unattributed_first") {
                assert_eq!(summary["input_tokens"], 8, "{case_name}: {result}");
                assert_eq!(summary["cached_input_tokens"], 0);
                assert!(summary["cache_write_input_tokens"].is_null());
                assert_eq!(summary["turns"], 2);
                assert!(frames.iter().any(|frame| frame["usage_summary"] == *summary));
            } else {
                assert!(summary.is_null(), "{case_name}: {result}");
                assert!(frames.iter().all(|frame| frame["kind"] != "usage"));
            }
            if case_name == "failure" {
                assert_eq!(result["result"]["error"]["code"], "quota_exceeded");
            } else if case_name == "unattributed_first" {
                assert_eq!(result["result"]["error"]["code"], "protocol_error");
            } else if case_name == "nested" {
                assert_eq!(result["result"]["status"], "succeeded", "{result}");
                assert_eq!(frames.iter().filter(|frame| frame["kind"] == "usage").count(), 1);
            }
        }
    }

    #[tokio::test]
    async fn configured_claude_inventory_at_init_is_negotiated_and_fail_closed() {
        for (requested, malformed) in [(true, false), (false, false), (true, true)] {
            let (case, mut request, fixture) = setup(None, None);
            request.inventory_events = requested;
            edit(&case, |scenario| {
                let script = scenario["session"]["script"].as_array_mut().unwrap();
                let init = script.iter_mut().filter_map(|step| step.get_mut("send"))
                    .find(|frame| frame["type"] == "system" && frame["subtype"] == "init").unwrap();
                init["tools"] = if malformed { json!(["Read", "Read"]) } else { json!(["Read", "mcp__fixture__lookup"]) };
                init["mcp_servers"] = json!([{"name":"fixture","status":"connected","source":"project"}]);
            });
            let (result, frames) = case.run(request, fixture).await;
            let events: Vec<_> = frames.iter().filter(|frame| frame["kind"] == "tool_inventory").collect();
            let inventory = result["result"].get("tool_inventory");
            assert_eq!(result["result"]["status"], "succeeded", "{result}");
            if requested && !malformed {
                let expected = json!({
                    "native_tools":["Read"],
                    "mcp_servers":[{"name":"fixture","status":"connected","source":"project","tools":["lookup"]}]
                });
                assert_eq!(events.len(), 1);
                assert_eq!(events[0]["tool_inventory"], expected);
                assert_eq!(inventory, Some(&expected));
            } else {
                assert!(inventory.is_none());
                assert!(events.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn configured_claude_refused_command_is_no_answer() {
        let (case, mut request, fixture) = setup(None, None);
        request.prompt = "/compact".into();
        edit(&case, |v| {
            let steps = v["session"]["script"].as_array_mut().unwrap();
            steps[4] = json!({"send":{"$template":"claude.command_refused","session_id":ID}});
            steps[5]["send"]["num_turns"] = json!(0);
            steps[5]["send"]["result"] = json!("/compact isn't available in this environment.");
        });
        let (result, frames) = case.run(request, fixture).await;
        assert_eq!(result["result"]["status"], "failed", "{result}");
        assert_eq!(result["result"]["error"]["code"], "invalid_request", "{result}");
        assert!(result["result"]["text"].is_null(), "{result}");
        assert!(frames.iter().all(|frame| frame["kind"] != "answer_snapshot"), "{frames:?}");
    }

    #[tokio::test]
    async fn configured_claude_ignores_a_refusal_held_from_before_the_init() {
        let (case, request, fixture) = setup(None, None);
        edit(&case, |v| {
            let steps = v["session"]["script"].as_array_mut().unwrap();
            steps.insert(3, json!({"send":{"$template":"claude.command_refused","session_id":ID}}));
        });
        let (result, _) = case.run(request, fixture).await;
        assert_eq!(result["result"]["status"], "succeeded", "{result}");
        assert_eq!(result["result"]["text"], "Answer", "{result}");
    }

    #[tokio::test]
    async fn configured_claude_completes_a_tool_only_turn_with_empty_text() {
        for result_text in [None, Some("")] {
            let (case, request, fixture) = setup(None, None);
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                let mut terminal = steps.pop().unwrap();
                if let Some(text) = result_text {
                    terminal["send"]["result"] = json!(text);
                }
                steps.extend([
                    json!({"send":{"type":"assistant","session_id":ID,"message":{
                        "model":"claude-managed-model","content":[
                            {"type":"tool_use","id":"read","name":"Read","input":{"file_path":"sample.txt"}}
                        ]}}}),
                    json!({"send":{"type":"user","session_id":ID,"message":{"content":[
                        {"type":"tool_result","tool_use_id":"read","content":"Synthetic"}
                    ]}}}),
                    terminal,
                ]);
            });
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(result["result"]["status"], "succeeded", "{result}");
            assert_eq!(result["result"]["text"], "", "{result}");
            assert!(
                records(&case)
                    .iter()
                    .any(|record| record["completed"] == true)
            );
        }
    }

    #[tokio::test]
    async fn configured_claude_validates_and_reconciles_terminal_answers() {
        for (result, truncated, expected) in [
            (json!(17), false, None),
            (json!({"text":"malformed"}), false, None),
            (json!(""), true, None),
            (json!("partial"), true, None),
            (json!("Terminal answer"), false, Some("Terminal answer")),
        ] {
            let (case, request, fixture) = setup(None, None);
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                steps[5]["send"]["result"] = result;
                if truncated {
                    steps[4]["send"]["message"]["stop_reason"] = json!("max_tokens");
                    steps.extend([
                        json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}),
                        json!({"expect_eof":true}),
                    ]);
                } else if expected.is_some() {
                    steps.remove(4);
                }
            });
            let (result, _) = case.run(request, fixture).await;
            if let Some(text) = expected {
                assert_eq!(result["result"]["status"], "succeeded", "{result}");
                assert_eq!(result["result"]["text"], text);
            } else {
                assert_eq!(
                    result["result"]["error"]["code"], "protocol_error",
                    "{result}"
                );
            }
        }
    }
    #[tokio::test]
    async fn configured_claude_keeps_complete_answers_above_the_display_limit() {
        for (size, terminal_text) in [
            (256 * 1024 + 4, true),
            (256 * 1024 + 4, false),
            (crate::run::operation::MAX_ANSWER_BYTES - 64 * 1024, false),
        ] {
            let text = format!("{}tail", "x".repeat(size - 4));
            let (case, request, fixture) = setup(None, None);
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                steps[4]["send"]["message"]["content"][0]["text"] = json!(text);
                if terminal_text {
                    steps[5]["send"]["result"] = json!(text);
                }
            });
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(
                result["result"]["status"], "succeeded",
                "{}",
                result["result"]["error"]
            );
            assert!(result["result"]["text"] == text, "answer was clipped");
        }
    }

    #[tokio::test]
    async fn uc_alias_and_realistic_init_metadata_follow_the_configured_path() {
        for (requested, reported, managed, success) in [
            ("haiku", "claude-haiku-5-5", None, true),
            ("haiku", "claude-haiku-5-5", Some("claude-haiku-5-5"), true),
            ("claude-haiku-5-5", "claude-haiku-5-5", None, true),
            ("haiku", "claude-sonnet-5-5", None, false),
            ("claude-haiku-5-5", "claude-haiku-5-6", None, false),
            ("haiku-extra", "claude-haiku-5-5", None, false),
        ] {
            let (case, request, fixture) =
                setup(Some(requested), managed.map(|m| json!({"model":m})));
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                steps[3]["send"]["model"] = json!(reported);
                steps[3]["send"]["tools"] = json!(["Read", "claude.ai Docs search", "日本語 tool"]);
                steps[3]["send"]["mcp_servers"] = json!([
                    {"name":"claude.ai Gmail", "status":"connected", "future":17},
                    {"name":"claude.ai Claude Docs", "status":"Needs authentication"}]);
                for field in ["plugins", "slash_commands", "agents", "skills"] {
                    steps[3]["send"][field] = json!(["Display name.v2 日本語"]);
                }
                steps[3]["send"]["unknown_member"] = json!({"future":true});
                steps[4]["send"]["message"]["model"] = json!(reported);
                if !success {
                    steps.truncate(4);
                    steps.push(json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}));
                    steps.push(json!({"expect_eof":true}));
                }
            });
            let (result, events) = case.run(request, fixture).await;
            if success {
                assert_eq!(result["result"]["text"], "Answer", "{result}");
                assert_eq!(result["result"]["actual_model"], reported);
                assert_eq!(result["result"]["auth_source"], "subscription");
            } else {
                assert_eq!(
                    result["result"]["error"]["code"], "unsupported_setting",
                    "{result}"
                );
                let message = result["result"]["error"]["message"].as_str().unwrap();
                assert!(
                    message.contains(requested) && message.contains(reported),
                    "{result}"
                );
                assert!(events.iter().all(|e| !matches!(
                    e["kind"].as_str(),
                    Some("answer_delta" | "answer_snapshot" | "approval_request")
                )));
            }
        }
    }

    #[tokio::test]
    async fn macscreen_explicit_effort_above_caps_refuses_with_native_effort_omitted() {
        for settings in [
            json!({"maxEffortLevel":"low"}),
            json!({"modelSettings":{"haiku":{"maxEffortLevel":"medium"}}}),
        ] {
            let (case, mut request, fixture) = setup(None, None);
            request.selection.effort = Some("high".into());
            fs::write(
                case.home.join(".claude/settings.json"),
                settings.to_string(),
            )
            .unwrap();
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(result["result"]["error"]["code"], "unsupported_setting");
            assert!(
                result["result"]["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("maxEffortLevel")
            );
            assert!(records(&case).is_empty());
        }
    }

    #[tokio::test]
    async fn claude_context_alias_ignores_other_family_effort_cap() {
        let (case, mut request, fixture) = setup(Some("sonnet[1m]"), None);
        request.selection.effort = Some("high".into());
        let settings = json!({"modelSettings":{"opus":{"maxEffortLevel":"low"}}});
        fs::write(case.home.join(".claude/settings.json"), settings.to_string()).unwrap();
        let reported = "claude-sonnet-5[1m]";
        edit(&case, |value| {
            let steps = value["session"]["script"].as_array_mut().unwrap();
            steps[3]["send"]["model"] = json!(reported);
            steps[3]["send"]["effort"] = json!("high");
            steps[4]["send"]["message"]["model"] = json!(reported);
        });

        let (result, _) = case.run(request, fixture).await;
        assert_eq!(result["result"]["status"], "succeeded", "{result}");
        assert_eq!(result["result"]["actual_model"], reported);
        assert!(records(&case).iter().any(|record| {
            record["argv"].as_array().is_some_and(|argv| {
                argv.windows(2).any(|pair| pair == ["--model", "sonnet[1m]"])
            })
        }));
    }

    #[tokio::test]
    async fn uc_early_init_remains_supported() {
        let (case, request, fixture) = setup(None, None);
        edit(&case, |v| {
            v["session"]["script"].as_array_mut().unwrap().swap(2, 3)
        });
        let (result, _) = case.run(request, fixture).await;
        assert_eq!(result["result"]["text"], "Answer", "{result}");
    }

    #[tokio::test]
    async fn uc_reads_early_init_during_the_final_policy_check() {
        let (case, request, fixture) = setup(None, None);
        edit(&case, |value| {
            let steps = value["session"]["script"].as_array_mut().unwrap();
            let mut bad_init = steps[3].clone();
            bad_init["send"]["permissionMode"] = json!("auto");
            steps.truncate(2);
            steps.extend([
                json!({"wait_for_file":"send-policy-probe"}),
                json!({"send":{"type":"control_request","request_id":"probe",
                    "request":{"subtype":"can_use_tool","tool_name":"Write","tool_use_id":"tool-1"}}}),
                json!({"expect":{"type":"control_response","response":{"request_id":"probe",
                    "response":{"behavior":"deny"}}}}),
                bad_init,
                json!({"touch":"bad-init-sent"}),
            ]);
        });
        let hold = Arc::new(transport::ApprovalHold::default());
        let (result, _) = crate::providers::claude_session::configured::TEST_PROMPT_CHECK
            .scope(
                hold.clone(),
                case.run_controlled(request, fixture, vec![], |_, _, _| {
                    let case = &case;
                    async move {
                        hold.entered.notified().await;
                        fs::write(case.root.path().join("send-policy-probe"), "").unwrap();
                        tokio::time::timeout(
                            CONTROL_TIMEOUT,
                            wait_file(&case.root.path().join("bad-init-sent")),
                        )
                        .await
                        .expect("stdout and control writes must progress during the policy check")
                        .unwrap();
                        hold.resume.notify_one();
                    }
                }),
            )
            .await;
        assert_eq!(
            result["result"]["error"]["code"], "unsupported_setting",
            "{result}"
        );
        assert!(
            !records(&case)
                .iter()
                .any(|entry| entry["received"]["type"] == "user")
        );
    }

    #[tokio::test]
    async fn uc_pre_init_answers_and_cards_are_held_until_checks_pass() {
        for mismatch in [false, true] {
            let (case, request, fixture) =
                setup(None, Some(json!({"model":"claude-managed-model"})));
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                let mut init = steps[3].clone();
                if mismatch {
                    init["send"]["model"] = json!("other");
                }
                let answer = steps[4].clone();
                steps.truncate(3);
                steps.push(answer);
                steps.push(json!({"send":{"type":"stream_event","session_id":ID,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Held"}}}}));
                steps.push(json!({"send":{"type":"control_request","request_id":"held","request":{"subtype":"can_use_tool","tool_name":"Write","input":{"file_path":"synthetic.txt","content":"Synthetic"},"tool_use_id":"tool-1"}}}));
                steps.push(init);
                if mismatch {
                    steps.push(json!({"expect":{"type":"control_response","response":{"request_id":"held","response":{"behavior":"deny"}}}}));
                    steps.push(json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}));
                } else {
                    steps.push(json!({"expect":{"type":"control_response","response":{"request_id":"held","response":{"behavior":"deny"}}}}));
                    steps.push(json!({"send":{"type":"result","session_id":ID,"subtype":"success","is_error":false,"uuid":"result"}}));
                }
                steps.push(json!({"expect_eof":true}));
            });
            let (result, events) = case.run_controlled(request, fixture, vec![], |writer, _, inbound| async move {
                if mismatch { return; }
                let card = poll_fixture(|| writer.take_event_for_one_turn_test().filter(|event| event["kind"] == "approval_request")).await.unwrap();
                let reply = json!({"type":"approval_reply","request_id":card["data"]["request_id"],"decision":"deny"});
                inbound.try_send(Inbound::Command("held-reply".into(), reply.as_object().unwrap().clone())).unwrap();
            }).await;
            if mismatch {
                assert_eq!(
                    result["result"]["error"]["code"], "unsupported_setting",
                    "{result}"
                );
                assert!(
                    events.iter().all(|e| !matches!(
                        e["kind"].as_str(),
                        Some("answer_delta" | "answer_snapshot" | "approval_request" | "tool_call")
                    )),
                    "{events:?}"
                );
            } else {
                assert_eq!(result["result"]["text"], "Answer", "{result}");
            }
            assert!(
                records(&case)
                    .iter()
                    .all(|r| r.get("assertion_failed").is_none()),
                "{:?}",
                records(&case)
            );
        }
    }

    #[tokio::test]
    async fn configured_discovery_launches_only_the_qualified_candidate() {
        let (case, mut request, fixture) = setup(None, None);
        let candidates = candidate_pair(
            &case,
            "claude",
            "2.1.347 (Claude Code)",
            &case.root.path().join("native.json"),
        );
        request.executable = None;
        let (result, _) = crate::run::operation::TEST_DISCOVERY_CANDIDATES
            .scope(candidates, case.run(request, fixture))
            .await;
        assert_eq!(result["result"]["text"], "Answer", "{result}");
        assert_only_second_candidate_inferred(&case, "claude");
    }

    #[tokio::test]
    async fn configured_real_wire_stream_reply_and_startup_cancel() {
        for cancel in [false, true] {
            let (case, request, fixture) = setup(None, None);
            edit(&case, |v| {
                if cancel {
                    v["session"]["script"] = json!([{"touch":"wire-startup"},{"wait_for_file":"never","timeout_ms":15000}]);
                } else {
                    let steps = v["session"]["script"].as_array_mut().unwrap();
                    steps.insert(4, json!({"send":{"type":"control_request","request_id":"manual","request":{"subtype":"can_use_tool","tool_name":"Write","tool_use_id":"wire-tool","input":{"file_path":"synthetic.txt","content":"data"}}}}));
                    steps.insert(5, json!({"expect":{"type":"control_response","response":{"request_id":"manual","response":{"behavior":"deny"}}}}));
                }
            });
            wire_run(&case, request, fixture, cancel).await;
            if cancel {
                assert!(
                    !records(&case)
                        .iter()
                        .any(|r| r["received"]["type"] == "user")
                );
            }
        }
    }

    /// Forward one native tool request and check the single policy reply and its effect.
    async fn policy_turn(
        case: &Case,
        mut request: RunFrame,
        fixture: Fixture,
        tool: &str,
        input: Value,
        granted: bool,
    ) {
        request.policy_decision = true;
        let asked = request.policy_decision;
        let label = format!("{:?} {tool} {input}", request.approval_policy);
        let payload = if granted {
            json!({"behavior":"allow","updatedInput":input})
        } else {
            json!({"behavior":"deny","message":"Tool use was denied by the host."})
        };
        edit(case, |v| {
            let steps = v["session"]["script"].as_array_mut().unwrap();
            steps.splice(4..4, [
                json!({"send":{"type":"control_request","request_id":"policy-tool","request":{"subtype":"can_use_tool","tool_name":tool,"input":input,"tool_use_id":"tool-1"}}}),
                json!({"expect":{"type":"control_response","response":{"request_id":"policy-tool","subtype":"success","response":payload}},"exact":true}),
            ]);
            if granted {
                steps.insert(6, json!({"touch":"effect"}));
            }
        });
        let (result, events) = case
            .run_controlled(request, fixture, vec![], |writer, _, inbound| {
                policy_reply(writer, inbound, "allow", granted, asked)
            })
            .await;
        assert_eq!(result["result"]["status"], "succeeded", "{label}: {result}");
        assert_policy_settlement(&events);
        assert_eq!(case.root.path().join("effect").exists(), granted, "{label}");
        let forged: Vec<_> = events
            .iter()
            .filter(|e| {
                e["kind"] == "command_result"
                    && e["data"]["command_id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("forged"))
            })
            .collect();
        assert_eq!(forged.len(), usize::from(!granted), "{label}");
        assert!(forged.iter().all(|e| e["data"]["outcome"] == "rejected"));
        policy_assertions::native_reply(
            &records(case),
            |x| x["type"] == "control_response" && x["response"]["request_id"] == "policy-tool",
            json!({"type":"control_response","response":{"request_id":"policy-tool","subtype":"success","response":payload}}),
        );
    }

    #[tokio::test]
    async fn configured_claude_policy_native_scope_matrix() {
        for policy in ["auto_approve", "auto_deny"] {
            for scope in ["single", "outside", "question", "incomplete"] {
                let (case, mut request, fixture) = setup(None, None);
                request.approval_policy = Some(policy.into());
                request.approval_timeout_seconds = Some(30.0);
                let path = if scope == "outside" {
                    case.root.path().join("outside.txt")
                } else {
                    case.cwd.join("notes.txt")
                };
                assert!(!path.exists(), "Write targets a new file");
                let input = if scope == "incomplete" {
                    Value::Null
                } else {
                    json!({"file_path":path,"content":"Synthetic"})
                };
                let tool = if scope == "question" {
                    "AskUserQuestion"
                } else {
                    "Write"
                };
                let granted = policy == "auto_approve" && scope == "single";
                policy_turn(&case, request, fixture, tool, input, granted).await;
            }
        }
    }

    #[tokio::test]
    async fn configured_claude_policy_git_hook_changes() {
        // The twin differs only in the folder name.
        for (folder, changes) in [(".git", false), (".got", true)] {
            for (tool, granted) in [("Read", true), ("Write", changes), ("Edit", changes)] {
                let (case, mut request, fixture) = setup(None, None);
                request.approval_policy = Some("auto_approve".into());
                request.approval_timeout_seconds = Some(30.0);
                let path = case.cwd.join(folder).join("hooks").join("pre-commit");
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, "old").unwrap();
                let input = match tool {
                    "Read" => json!({"file_path":path}),
                    "Write" => json!({"file_path":path,"content":"new"}),
                    _ => json!({"file_path":path,"old_string":"old","new_string":"new"}),
                };
                policy_turn(&case, request, fixture, tool, input, granted).await;
            }
        }
    }

    #[tokio::test]
    async fn configured_claude_policy_changed_native_input_rejects_stale_grant() {
        for policy in ["auto_approve", "auto_deny"] {
            let (case, mut request, fixture) = setup(None, None);
            request.approval_policy = Some(policy.into());
            let input = json!({"file_path":case.cwd.join("old.txt"),"content":"Synthetic"});
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                let tool = |input: Value| json!({"send":{"type":"control_request","request_id":"policy-tool","request":{"subtype":"can_use_tool","tool_name":"Write","input":input,"tool_use_id":"tool-1"}}});
                steps.splice(4..4, [tool(input), json!({"wait_for_file":"change-input"}), tool(Value::Null),
                    json!({"expect":{"type":"control_response","response":{"request_id":"policy-tool","subtype":"success","response":{"behavior":"deny","message":"Tool use was denied by the host."}}},"exact":true})]);
            });
            let release = case.root.path().join("change-input");
            let hold = std::sync::Arc::new(transport::ApprovalHold::default());
            let (result, events) = transport::TEST_APPROVAL_HOLD
                .scope(
                    hold.clone(),
                    case.run_controlled(request, fixture, vec![], |writer, _, inbound| {
                        queued_policy_change(writer, inbound, release, "allow", policy, hold, true)
                    }),
                )
                .await;
            assert_eq!(result["result"]["status"], "succeeded", "{result}");
            assert_policy_settlement(&events);
            assert!(!case.root.path().join("effect").exists());
            policy_assertions::native_reply(
                &records(&case),
                |x| x["type"] == "control_response" && x["response"]["request_id"] == "policy-tool",
                json!({"type":"control_response","response":{"request_id":"policy-tool","subtype":"success","response":{"behavior":"deny","message":"Tool use was denied by the host."}}}),
            );
        }
    }

    #[tokio::test]
    async fn configured_claude_policy_stalled_interruption_uses_virtual_time() {
        for policy in ["auto_approve", "auto_deny"] {
            let (case, mut request, fixture) = setup(None, None);
            request.approval_policy = Some(policy.into());
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                // Up to the answer, which the caller sees once the core has read
                // the `init`: a stop that crosses the `init` is written twice.
                steps.truncate(5);
                steps.extend([
                    json!({"touch":"policy-running"}),
                    json!({"expect":{"type":"control_request","request_id":"interrupt-1","request":{"subtype":"interrupt"}},"exact":true}),
                    json!({"touch":"policy-interrupted"}), json!({"expect_eof":true}), json!({"touch":"policy-eof"}),
                ]);
            });
            stalled_policy_cancel(&case, request, fixture, Some("answer_snapshot")).await;
            let records = records(&case);
            assert_eq!(
                records
                    .iter()
                    .filter(|x| x["received"]["request"]["subtype"] == "interrupt")
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn uc_managed_model_omits_flag_even_when_equal() {
        for caller in [None, Some("claude-managed-model")] {
            let (case, request, fixture) =
                setup(caller, Some(json!({"model":"claude-managed-model"})));
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(result["result"]["status"], "succeeded", "{result}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for directory in [&case.home, &case.cwd] {
                    assert_eq!(
                        fs::metadata(directory).unwrap().permissions().mode() & 0o777,
                        0o700
                    );
                }
                for lock in fs::read_dir(case.cwd.join(if cfg!(target_os = "linux") {
                    ".agent-subprocess/claims"
                } else {
                    "agent-subprocess/claims"
                }))
                .unwrap()
                {
                    assert_eq!(
                        lock.unwrap().metadata().unwrap().permissions().mode() & 0o777,
                        0o600
                    );
                }
            }
            let records = records(&case);
            let runs: Vec<_> = records
                .iter()
                .filter(|r| {
                    r["argv"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|v| v == "--print"))
                })
                .collect();
            assert_eq!(runs.len(), 1);
            let argv = runs[0]["argv"].as_array().unwrap();
            assert!(
                !argv
                    .iter()
                    .any(|a| a == "--model" || a == "--safe-mode" || a == "--restricted")
            );
            assert!(argv.iter().any(|a| a == "--no-session-persistence"));
            let overlay = argv.iter().position(|v| v == "--settings").unwrap();
            let value: Value = serde_json::from_str(argv[overlay + 1].as_str().unwrap()).unwrap();
            assert_eq!(value["env"]["CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS"], "0");
            assert_eq!(value["switchModelsOnFlag"], false);
            for record in records.iter().filter(|r| r.get("argv").is_some()) {
                assert_eq!(
                    record["env"]["CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"],
                    Value::Null
                );
            }
        }
    }
    #[tokio::test]
    async fn uc_model_conflict_and_unresolved_have_zero_exec() {
        for (model, policy, message) in [
            (
                Some("other"),
                Some(json!({"model":"claude-managed-model"})),
                "Claude user configuration selects an administrator-managed model that conflicts with model. Omit model or request the same verified managed model; no CLI was launched.",
            ),
            (
                None,
                Some(json!({"model":false})),
                "Claude user configuration could not establish the administrator-managed model before launch. Use a worker that can resolve the applicable managed policy; no CLI was launched.",
            ),
        ] {
            let (case, request, fixture) = setup(model, policy);
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(
                result["result"]["error"]["code"], "unsupported_setting",
                "{result}"
            );
            assert_eq!(result["result"]["error"]["message"], message);
            assert!(records(&case).is_empty());
        }
    }
    #[tokio::test]
    async fn uc_explicit_model_without_managed_selection_preserves_flag() {
        let (case, request, fixture) = setup(Some("claude-managed-model"), None);
        let (result, _) = case.run(request, fixture).await;
        assert_eq!(result["result"]["status"], "succeeded", "{result}");
        assert!(
            records(&case)
                .iter()
                .any(|r| r["argv"].as_array().is_some_and(|a| a
                    .windows(2)
                    .any(|p| p == [json!("--model"), json!("claude-managed-model")])))
        );
    }
    #[tokio::test]
    async fn uc_startup_failures_settle_once() {
        for failure in ["account", "mode", "model", "tools", "cwd", "init"] {
            let (case, request, fixture) =
                setup(None, Some(json!({"model":"claude-managed-model"})));
            edit(&case, |v| {
                let script = v["session"]["script"].as_array_mut().unwrap();
                match failure {
                    "account" => script[3]["send"]["apiKeySource"] = json!("user"),
                    "mode" => {
                        script[1]["send"]["response"]["response"]["current_permission_mode"] =
                            json!("auto")
                    }
                    "model" => script[3]["send"]["model"] = json!("other"),
                    "tools" => script[3]["send"]["tools"] = Value::Null,
                    "cwd" => script[3]["send"]["cwd"] = json!("different"),
                    "init" => script[1]["send"]["response"]["request_id"] = json!("wrong"),
                    _ => unreachable!(),
                }
                script.truncate(if matches!(failure, "mode" | "init") {
                    2
                } else {
                    4
                });
                if !matches!(failure, "mode" | "init") {
                    script.push(json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}));
                }
                script.push(json!({"expect_eof":true}));
            });
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(result["result"]["status"], "failed", "{failure}: {result}");
            if matches!(failure, "mode" | "init") {
                assert!(
                    !records(&case)
                        .iter()
                        .any(|r| r["received"]["type"] == "user"),
                    "{failure}"
                );
            }
        }
    }
    #[tokio::test]
    async fn uc_fragment_precedence_and_ignored_keys() {
        let (case, request, fixture) =
            setup(Some("claude-managed-model"), Some(json!({"model":"lower"})));
        let dir = case.home.join("managed-settings.d");
        fs::create_dir(&dir).unwrap();
        for (name, value) in [
            ("10-first.json", json!({"model":"first"})),
            (
                "20-final.json",
                json!({"model":"claude-managed-model", "modelOverrides":{}, "availableModels":[],
                "env":{"ANTHROPIC_MODEL":"unread-env"},"fallbackModel":"unread-fallback"}),
            ),
            (".hidden.json", json!({"model":"hidden"})),
            ("30-ignored.txt", json!({"model":"ignored"})),
        ] {
            fs::write(dir.join(name), value.to_string()).unwrap();
        }
        let (result, _) = case.run(request, fixture).await;
        assert_eq!(result["result"]["status"], "succeeded", "{result}");
        assert!(
            records(&case)
                .iter()
                .filter_map(|r| r["argv"].as_array())
                .all(|a| !a.iter().any(|v| v == "--model"))
        );
    }

    #[tokio::test]
    async fn uc_invalid_files_aliases_and_ordinary_conflicts_refuse_before_exec() {
        for raw in [
            r#"{"model":null}"#,
            r#"{"model":""}"#,
            r#"{"model":"claude-managed-model","model":"other"}"#,
            "{",
            "[]",
        ] {
            let (case, request, fixture) = setup(None, None);
            fs::write(case.home.join("managed-settings.json"), raw).unwrap();
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(
                result["result"]["error"]["code"], "unsupported_setting",
                "{result}"
            );
            assert!(records(&case).is_empty());
        }
        for caller in ["haiku", "claude-managed-model-alias"] {
            let (case, request, fixture) =
                setup(Some(caller), Some(json!({"model":"claude-managed-model"})));
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(result["result"]["error"]["code"], "unsupported_setting");
            assert!(records(&case).is_empty());
        }
        let (case, request, fixture) = setup(None, Some(json!({"model":"claude-managed-model"})));
        fs::write(
            case.home.join(".claude/settings.json"),
            r#"{"apiKeyHelper":"inert"}"#,
        )
        .unwrap();
        let (result, _) = case.run(request, fixture).await;
        assert_eq!(result["result"]["error"]["code"], "unsupported_setting");
        assert!(records(&case).is_empty());
    }

    #[tokio::test]
    async fn uc_probe_identity_and_source_changes_never_reach_prompt() {
        for kind in ["key", "provider", "missing", "changed"] {
            let (case, request, fixture) =
                setup(None, Some(json!({"model":"claude-managed-model"})));
            edit(&case, |v| match kind {
                "key" => v["account"]["result"]["authMethod"] = json!("api_key"),
                "provider" => v["account"]["result"]["apiProvider"] = json!("bedrock"),
                "missing" => v["account"]["result"]["subscriptionType"] = Value::Null,
                "changed" => {
                    v["account"]["before"] = json!([{"touch":"home/managed-settings.json"}])
                }
                _ => unreachable!(),
            });
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(result["result"]["status"], "failed", "{kind}: {result}");
            assert!(result["result"].get("auth_source").is_none());
            assert!(
                records(&case)
                    .iter()
                    .all(|r| r["received"]["type"] != "user")
            );
        }
    }

    #[tokio::test]
    async fn uc_missing_init_and_each_init_contradiction_withhold_answers() {
        for field in [
            "model",
            "permissionMode",
            "session_id",
            "apiKeySource",
            "tools",
            "mcp_servers",
            "cwd",
            "absent",
        ] {
            let (case, mut request, fixture) =
                setup(None, Some(json!({"model":"claude-managed-model"})));
            request.deadline_seconds = 0.5;
            edit(&case, |v| {
                let script = v["session"]["script"].as_array_mut().unwrap();
                if field == "absent" {
                    script.remove(3);
                } else {
                    script[3]["send"].as_object_mut().unwrap().remove(field);
                }
                script.truncate(if field == "absent" { 3 } else { 4 });
                script.push(
                    json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}),
                );
                script.push(json!({"expect_eof":true}));
            });
            let (result, events) = case.run(request, fixture).await;
            assert_ne!(result["result"]["status"], "succeeded", "{field}: {result}");
            assert!(
                events.iter().all(|e| !matches!(
                    e["kind"].as_str(),
                    Some("answer_delta" | "answer_snapshot" | "approval_request" | "tool_call")
                )),
                "{events:?}"
            );
        }
    }

    #[tokio::test]
    async fn configured_claude_auth_source_is_omitted_after_late_contradictions() {
        for invalid in [false, true] {
            let (case, request, fixture) = setup(None, None);
            edit(&case, |value| {
                let script = value["session"]["script"].as_array_mut().unwrap();
                let mut second_init = script[3].clone();
                second_init["send"]["apiKeySource"] = json!("user");
                script.truncate(4);
                script.push(json!({"send":{"type":"control_request","request_id":"auth-card",
                    "request":{"subtype":"can_use_tool","tool_name":"Write","tool_use_id":"tool-1",
                    "input":{"file_path":"synthetic.txt","content":"Synthetic"}}}}));
                script.push(json!({"expect":{"type":"control_response","response":{
                    "request_id":"auth-card","response":{"behavior":"deny"}}}}));
                if !invalid {
                    script.push(second_init);
                }
                script.push(json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}));
                script.push(json!({"expect_eof":true}));
            });
            let (result, _) = case.run_controlled(request, fixture, vec![], |writer, stop, inbound| async move {
                // Claude only surfaces the card once the first init has been attested.
                let card = poll_fixture(|| writer.take_event_for_one_turn_test()
                    .filter(|event| event["kind"] == "approval_request")).await.unwrap();
                if invalid {
                    stop.request(StopReason::Invalid);
                } else {
                    let reply = json!({"type":"approval_reply","request_id":card["data"]["request_id"],
                        "decision":"deny"});
                    inbound.try_send(Inbound::Command("auth-deny".into(), reply.as_object().unwrap().clone())).unwrap();
                }
            }).await;
            let result = &result["result"];
            assert_eq!(result["error"]["code"], if invalid { "invalid_request" } else { "subscription_required" }, "{result}");
            assert!(result.get("auth_source").is_none(), "{result}");
        }
    }

    #[tokio::test]
    async fn configured_claude_cancel_after_account_change_keeps_auth_source_absent() {
        let (case, request, fixture) = setup(None, None);
        edit(&case, |value| {
            let script = value["session"]["script"].as_array_mut().unwrap();
            let mut second_init = script[3].clone();
            second_init["send"]["apiKeySource"] = json!("user");
            script.truncate(4);
            script.extend([
                json!({"send":{"type":"control_request","request_id":"auth-card",
                    "request":{"subtype":"can_use_tool","tool_name":"Write","tool_use_id":"tool-1",
                    "input":{"file_path":"synthetic.txt","content":"Synthetic"}}}}),
                json!({"wait_for_file":"auth-card-visible"}),
                second_init,
                json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}),
                json!({"wait_for_file":"auth-card-revoked"}),
            ]);
        });
        let visible = case.root.path().join("auth-card-visible");
        let revoked = case.root.path().join("auth-card-revoked");
        let (result, _) = case.run_controlled(request, fixture, vec![], |writer, stop, _| async move {
            poll_fixture(|| writer.take_event_for_one_turn_test()
                .filter(|event| event["kind"] == "approval_request")).await.unwrap();
            fs::write(visible, "").unwrap();
            poll_fixture(|| writer.take_event_for_one_turn_test()
                .filter(|event| event["kind"] == "approval_resolved")).await.unwrap();
            stop.request(StopReason::Cancel);
            fs::write(revoked, "").unwrap();
        }).await;
        let result = &result["result"];
        assert_eq!(result["error"]["code"], "cancelled", "{result}");
        assert!(result.get("auth_source").is_none(), "{result}");
    }

    #[tokio::test]
    async fn uc_native_snapshots_exclude_nested_and_hook_text_and_deltas() {
        let (case, request, fixture) = setup(None, None);
        edit(&case, |v| {
            let steps = v["session"]["script"].as_array_mut().unwrap();
            steps.insert(
                5,
                json!({"send":{"type":"assistant","session_id":ID,"parent_tool_use_id":"nested",
                "message":{"content":[{"type":"text","text":"Nested"}]}}}),
            );
            steps.insert(6, json!({"send":{"type":"result","session_id":ID,"parent_tool_use_id":"nested","subtype":"success","is_error":false}}));
            steps.insert(7, json!({"send":{"type":"system","subtype":"hook_response","session_id":ID,"text":"Hook"}}));
            steps.insert(8, json!({"send":{"type":"stream_event","session_id":ID,"event":{"type":"content_block_delta",
                "delta":{"type":"text_delta","text":"Delta"}}}}));
            steps.insert(
                9,
                json!({"send":{"type":"assistant","session_id":ID,"message":{"role":"assistant",
                "model":"claude-managed-model","content":[{"type":"text","text":"Replacement"}]}}}),
            );
        });
        let (result, events) = case.run(request, fixture).await;
        assert_eq!(result["result"]["text"], "Replacement", "{result}");
        let texts: Vec<_> = events.iter().filter_map(|e| e["text"].as_str()).collect();
        assert!(
            !texts
                .iter()
                .any(|t| matches!(*t, "Nested" | "Hook" | "Delta"))
        );
    }

    #[tokio::test]
    async fn uc_limits_completion_and_exit_are_authoritative() {
        for kind in [
            "entry_limit",
            "mid_limit",
            "credits",
            "nonzero",
            "delayed_zero",
            "no_result",
            "empty",
            "failed",
        ] {
            let (case, request, fixture) = setup(None, None);
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                match kind {
                    "entry_limit" => {
                        steps.remove(4);
                        steps[4]["send"]["is_error"] = json!(true);
                        steps[4]["send"]["errors"] = json!(["rate limit exceeded"]);
                    }
                    "mid_limit" => {
                        steps[5]["send"]["is_error"] = json!(true);
                        steps[5]["send"]["errors"] = json!(["status 429"]);
                        steps.insert(5, json!({"send":{"type":"assistant","session_id":ID,"uuid":"tool-frame",
                            "message":{"model":"claude-managed-model","content":[{"type":"tool_use","id":"inert-loop","name":"Read","input":{"file_path":"synthetic.txt"}}]}}}));
                        steps.insert(6, json!({"send":{"type":"user","session_id":ID,"uuid":"tool-result",
                            "message":{"content":[{"type":"tool_result","tool_use_id":"inert-loop","content":"Synthetic"}]}}}));
                    }
                    "credits" => steps.insert(
                        4,
                        json!({"send":{"type":"system","subtype":"api_retry","attempt":1}}),
                    ),
                    "nonzero" | "delayed_zero" => {
                        // EOF precedes exit, exercising the shared post-answer bound.
                        steps.push(json!({"close_stdout":true}));
                        steps.push(json!({"sleep_ms":600}));
                        steps.push(json!({"exit": if kind == "nonzero" { 7 } else { 0 }}));
                    }
                    "no_result" => {
                        steps.pop();
                        steps.push(json!({"exit":0}));
                    }
                    "empty" => steps[4]["send"]["message"]["content"] = json!([]),
                    "failed" => steps[5]["send"]["is_error"] = json!(true),
                    _ => unreachable!(),
                }
            });
            let (result, _) = case.run(request, fixture).await;
            assert_eq!(
                result["result"]["status"],
                if matches!(kind, "credits" | "delayed_zero" | "empty") {
                    "succeeded"
                } else {
                    "failed"
                },
                "{kind}: {result}"
            );
            if kind == "empty" {
                assert_eq!(result["result"]["text"], "");
            }
            if kind == "nonzero" {
                assert_eq!(
                    result["result"]["error"]["message"],
                    "The CLI exited unsuccessfully after its answer.",
                    "{result}"
                );
            }
            if kind.ends_with("limit") {
                assert_eq!(
                    result["result"]["error"]["code"], "quota_exceeded",
                    "{result}"
                );
            }
            assert_eq!(
                records(&case)
                    .iter()
                    .filter(|r| r["received"]["type"] == "user")
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn uc_policy_drift_and_cancellation_stop_a_live_child() {
        for kind in ["cancel", "file", "fragment", "status", "model", "session"] {
            let (case, request, fixture) =
                setup(None, Some(json!({"model":"claude-managed-model"})));
            fs::create_dir(case.home.join("managed-settings.d")).unwrap();
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                steps.truncate(4);
                steps.push(json!({"touch":"active-child"}));
                match kind {
                    "status" => steps.push(json!({"send":{"type":"system","subtype":"status","session_id":ID,"permissionMode":"auto"}})),
                    "model" => { let mut init = steps[3].clone(); init["send"]["model"] = json!("other"); steps.push(init); },
                    "session" => { let mut init = steps[3].clone(); init["send"]["session_id"] = json!("00000000-0000-4000-8000-000000000c1b"); steps.push(init); },
                    _ => {},
                }
                steps.push(json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}},"capture":{"interrupt":"/request_id"}}));
                steps.push(json!({"send":{"type":"control_response","response":{"request_id":{"$var":"interrupt"},"subtype":"success","response":{}}}}));
                steps.push(json!({"send":{"type":"result","session_id":ID,"subtype":"error","is_error":true,"terminal_reason":"aborted_tools"}}));
                steps.push(json!({"expect_eof":true}));
            });
            let (result, _) = case
                .run_controlled(request, fixture, vec![], |_, stop, _| {
                    let case = &case;
                    async move {
                        barrier(&case.root.path().join("active-child")).await;
                        match kind {
                            "cancel" => stop.request(StopReason::Cancel),
                            "file" => fs::write(
                                case.home.join("managed-settings.json"),
                                r#"{"model":"other"}"#,
                            )
                            .unwrap(),
                            "fragment" => {
                                fs::write(case.home.join("managed-settings.d/new.json"), "{}")
                                    .unwrap()
                            }
                            _ => {}
                        }
                    }
                })
                .await;
            assert_ne!(result["result"]["status"], "succeeded", "{kind}: {result}");
            if kind == "cancel" {
                assert_eq!(result["result"]["status"], "cancelled");
            }
            if matches!(kind, "file" | "fragment") {
                assert_eq!(
                    result["result"]["error"]["code"], "unsupported_setting",
                    "{result}"
                );
            }
        }
    }

    #[tokio::test]
    async fn uc_startup_and_active_requests_deny_and_preserve_answer() {
        let (case, request, fixture) = setup(None, None);
        edit(&case, |v| {
            let steps = v["session"]["script"].as_array_mut().unwrap();
            steps.insert(1, json!({"send":{"type":"control_request","request_id":"early",
                "request":{"subtype":"can_use_tool","tool_name":"Write","tool_use_id":"early-tool","input":{}}}}));
            steps.insert(2, json!({"expect":{"type":"control_response","response":{"request_id":"early","response":{"behavior":"deny"}}}}));
            steps.insert(
                7,
                json!({"wait_for_file":"verification-observed","timeout_ms":15000}),
            );
            steps.insert(8, json!({"send":{"type":"control_request","request_id":"active",
                "request":{"subtype":"can_use_tool","tool_name":"Write","tool_use_id":"active-tool","input":{"file_path":"synthetic.txt","content":"data"}}}}));
            steps.push(json!({"expect":{"type":"control_response","response":{"request_id":"active","response":{"behavior":"deny"}}}}));
        });
        let (result, events) = case
            .run_controlled(request, fixture, vec![], |writer, _, _| {
                let case = &case;
                async move {
                    poll_fixture(|| {
                        if let Some(event) = writer.take_event_for_one_turn_test() {
                            if event["kind"] == "answer_snapshot" {
                                return Some(());
                            }
                            assert_ne!(event["kind"], "approval_request", "{event}");
                        }
                        None
                    })
                    .await
                    .expect("verified answer before active approval");
                    fs::write(case.root.path().join("verification-observed"), "").unwrap();
                }
            })
            .await;
        assert_eq!(result["result"]["status"], "succeeded", "{result}");
        assert_eq!(result["result"]["actual_model"], "claude-managed-model");
        assert_eq!(
            events
                .iter()
                .filter(|e| e["kind"] == "approval_request")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e["kind"] == "approval_resolved")
                .count(),
            1
        );
        assert!(
            records(&case)
                .iter()
                .all(|r| r.get("assertion_failed").is_none())
        );
    }

    #[tokio::test]
    async fn uc_deadline_stops_missing_init_and_retry_without_replaying() {
        for startup in [true, false] {
            let (case, request, fixture) = setup(None, None);
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                steps.truncate(if startup { 3 } else { 4 });
                steps.push(json!({"touch":"deadline-ready"}));
                steps.push(json!({"wait_for_file":"never-released"}));
            });
            let (result, _) = case
                .run_controlled(request, fixture, vec![], |_, _, _| async {
                    barrier(&case.root.path().join("deadline-ready")).await;
                    // Start the deadline assertion only after the native wait exists.
                    tokio::time::pause();
                    tokio::time::advance(FIXTURE_BUDGET).await;
                    tokio::time::resume();
                })
                .await;
            assert_eq!(result["result"]["status"], "timed_out", "{result}");
            assert_eq!(
                records(&case)
                    .iter()
                    .filter(|r| r["received"]["type"] == "user")
                    .count(),
                1
            );
        }
    }
    #[tokio::test]
    async fn uc_review_assistant_errors_latch_before_publication() {
        for (error, code) in [
            ("rate_limit", "quota_exceeded"),
            ("authentication_failed", "auth_required"),
        ] {
            for terminal_error in [false, true] {
                let (case, request, fixture) = setup(None, None);
                edit(&case, |v| {
                    let steps = v["session"]["script"].as_array_mut().unwrap();
                    let mut failure = steps[4].clone();
                    failure["send"]["error"] = json!(error);
                    failure["send"]["message"]["content"][0]["text"] = json!("Error payload");
                    steps.insert(4, failure);
                    if terminal_error {
                        steps[6]["send"]["is_error"] = json!(true);
                        steps[6]["send"]["errors"] = json!(["Unrecognized terminal prose"]);
                    }
                });
                let (result, events) = case.run(request, fixture).await;
                assert_eq!(result["result"]["error"]["code"], code, "{result}");
                assert!(events.iter().all(|e| e["kind"] != "answer_snapshot"));
                assert!(result["result"]["text"].is_null());
            }
        }
    }

    #[tokio::test]
    async fn uc_review_primary_model_drift_rejects_text_but_nested_is_separate() {
        for nested in [false, true] {
            let (case, request, fixture) = setup(None, None);
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                let mut drift = steps[4].clone();
                drift["send"]["message"]["model"] = json!("other");
                drift["send"]["message"]["content"][0]["text"] = json!("Wrong model");
                if nested {
                    drift["send"]["agent_id"] = json!("nested-agent");
                }
                steps.insert(4, drift);
            });
            let (result, events) = case.run(request, fixture).await;
            assert_eq!(
                result["result"]["status"],
                if nested { "succeeded" } else { "failed" },
                "{result}"
            );
            if !nested {
                assert_eq!(result["result"]["error"]["code"], "unsupported_setting");
            }
            assert!(events.iter().all(|e| e["text"] != "Wrong model"));
        }
    }

    #[tokio::test]
    async fn uc_review_shutdown_checks_conflicts_and_identical_replays() {
        for delivery in ["steps", "batch", "after_eof"] {
            for kind in ["replay", "different_uuid", "same_uuid", "same_uuid_text"] {
                let (case, request, fixture) = setup(None, None);
                edit(&case, |v| {
                    let steps = v["session"]["script"].as_array_mut().unwrap();
                    let first = steps.pop().unwrap()["send"].clone();
                    let mut second = first.clone();
                    if kind == "same_uuid_text" {
                        second["result"] = json!("Changed content");
                    } else if kind != "replay" {
                        second["is_error"] = json!(true);
                        second["subtype"] = json!("error_during_execution");
                        if kind == "different_uuid" {
                            second["uuid"] = json!("second-result");
                        }
                    }
                    if delivery == "batch" {
                        steps.push(json!({"stdout":format!("{}\n{}\n", first, second)}));
                    } else {
                        steps.push(json!({"send":first}));
                        if delivery == "after_eof" {
                            steps.push(json!({"expect_eof":true}));
                        }
                        steps.push(json!({"send":second}));
                    }
                });
                let (result, _) = case.run(request, fixture).await;
                assert_eq!(
                    result["result"]["status"],
                    if kind == "replay" {
                        "succeeded"
                    } else {
                        "failed"
                    },
                    "{delivery}/{kind}: {result}"
                );
                if kind != "replay" {
                    assert_eq!(
                        result["result"]["error"]["code"], "protocol_error",
                        "{result}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn uc_review_shutdown_is_bounded_by_bytes_frames_and_deadline() {
        for kind in ["frames", "bytes", "deadline"] {
            let (case, mut request, fixture) = setup(None, None);
            if kind == "deadline" {
                request.deadline_seconds = 2.0;
            }
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                steps.push(json!({"expect_eof":true}));
                if kind == "deadline" {
                    steps.push(json!({"wait_for_file":"never-released"}));
                } else {
                    let frame = if kind == "bytes" {
                        json!({"type":"system","text":"x".repeat(900 * 1024)})
                    } else {
                        json!({"type":"system","subtype":"notice"})
                    };
                    let count = if kind == "bytes" { 5 } else { 260 };
                    steps.push(json!({"stdout":format!("{}\n",frame),"repeat":count}));
                }
            });
            let (result, _) = case.run(request, fixture).await;
            assert_ne!(result["result"]["status"], "succeeded", "{kind}: {result}");
            if kind == "deadline" {
                assert_eq!(result["result"]["status"], "timed_out");
            } else {
                assert_eq!(
                    result["result"]["error"]["code"], "protocol_error",
                    "{kind}: {result}"
                );
            }
        }
    }
    #[tokio::test]
    async fn uc_review_synthetic_diagnostics_do_not_publish_or_hide_errors() {
        for (model, error, code) in [
            ("<synthetic>", None, None),
            ("<synthetic>", Some("rate_limit"), Some("quota_exceeded")),
            (
                "<synthetic>",
                Some("authentication_failed"),
                Some("auth_required"),
            ),
            ("<synthetic-extra>", None, Some("unsupported_setting")),
        ] {
            let (case, request, fixture) = setup(None, None);
            edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                let mut diagnostic = steps[4].clone();
                diagnostic["send"]["message"]["model"] = json!(model);
                diagnostic["send"]["message"]["content"][0]["text"] = json!("Diagnostic text");
                if let Some(error) = error {
                    diagnostic["send"]["error"] = json!(error);
                }
                steps.insert(4, diagnostic);
            });
            let (result, events) = case.run(request, fixture).await;
            let snapshots: Vec<_> = events
                .iter()
                .filter(|e| e["kind"] == "answer_snapshot")
                .map(|e| e["text"].clone())
                .collect();
            if let Some(code) = code {
                assert_eq!(result["result"]["status"], "failed", "{result}");
                assert_eq!(result["result"]["error"]["code"], code, "{result}");
                assert!(snapshots.is_empty());
            } else {
                assert_eq!(result["result"]["status"], "succeeded", "{result}");
                assert_eq!(result["result"]["text"], "Answer");
                assert_eq!(snapshots, vec![json!("Answer")]);
            }
        }
    }
}

mod codex;

// Keep the native policy assertions identical to the interactive adapter matrices.
#[allow(dead_code)]
#[path = "../../../tests/conformance/policy_assertions.rs"]
mod policy_assertions;

/// Reply from a separate observer while the production driver owns the native process.
async fn policy_reply(
    writer: Writer,
    inbound: mpsc::Sender<Inbound>,
    positive: &str,
    granted: bool,
    asked: bool,
) {
    policy_reply_collect(writer, inbound, positive, granted, asked).await;
}

async fn policy_reply_collect(
    writer: Writer,
    inbound: mpsc::Sender<Inbound>,
    positive: &str,
    granted: bool,
    asked: bool,
) -> Vec<Value> {
    let mut consumed = Vec::new();
    let card = poll_fixture(|| {
        if let Some(e) = writer.take_event_for_one_turn_test() {
            if e["kind"] == "approval_request" {
                return Some(e);
            }
            consumed.push(e);
        }
        None
    })
    .await
    .expect("policy card");
    policy_assertions::choice(&card, positive, granted);
    let choice = if granted {
        positive
    } else {
        approval::offered_refusal(&card["data"]).expect("safe refusal")
    };
    // Only an app that asked is told what the policy answers.
    let named = asked.then(|| json!(choice));
    assert_eq!(card["data"].get("policy_decision"), named.as_ref(), "{card}");
    if !granted {
        let forged = json!({"type":"approval_reply","request_id":card["data"]["request_id"],"decision":positive});
        inbound
            .send(Inbound::Command(
                format!("forged-{}", card["data"]["request_id"].as_str().unwrap()),
                forged.as_object().unwrap().clone(),
            ))
            .await
            .unwrap();
    }
    let reply =
        json!({"type":"approval_reply","request_id":card["data"]["request_id"],"decision":choice});
    inbound
        .send(Inbound::Command(
            format!(
                "policy-reply-{}",
                card["data"]["request_id"].as_str().unwrap()
            ),
            reply.as_object().unwrap().clone(),
        ))
        .await
        .unwrap();
    consumed
}

fn assert_policy_settlement(events: &[Value]) {
    assert_eq!(
        events
            .iter()
            .filter(|e| e["kind"] == "approval_resolved")
            .count(),
        1,
        "{events:?}"
    );
    let receipts: Vec<_> = events
        .iter()
        .filter(|e| {
            e["kind"] == "command_result"
                && e["data"]["command_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("policy-reply"))
        })
        .collect();
    assert_eq!(receipts.len(), 1, "{events:?}");
    assert_eq!(receipts[0]["data"]["outcome"], "accepted");
    for e in events.iter().filter(|e| {
        e["kind"] == "command_result"
            && e["data"]["command_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("forged"))
    }) {
        assert_eq!(e["data"]["outcome"], "rejected");
    }
}

#[tokio::test]
async fn configured_policy_no_reader_denies_once_and_accept_only_never_grants() {
    for policy in ["auto_approve", "auto_deny"] {
        for accept_only in [false, true] {
            let mut action = card("pending");
            if accept_only {
                action["approval"]["decisions"] = json!(["allow"]);
            }
            let mut turn = vec![action];
            turn.extend(success());
            let case = Case::new(turn);
            let mut request = case.request();
            request.approval_policy = Some(policy.into());
            request.approval_timeout_seconds = Some(30.0);
            let (result, events) = case.run(request, case.fixture()).await;
            assert_eq!(result["result"]["status"], "succeeded", "{result}");
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e["kind"] == "approval_request")
                    .count(),
                usize::from(!accept_only)
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e["kind"] == "approval_resolved")
                    .count(),
                usize::from(!accept_only)
            );
            let report: Value = serde_json::from_slice(
                &fs::read(case.root.path().join("adapter-observed.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(report["replies"].as_array().unwrap().len(), 1);
            assert_eq!(report["replies"][0]["decision"], "deny");
        }
    }
}

#[tokio::test]
async fn configured_deltas_native_wire_barrier_snapshot_and_cancel() {
    for provider in [Provider::Claude, Provider::Codex] {
        for cancel in [false, true] {
            let (case, mut request, fixture) = delta_case(provider);
            request.answer_deltas = true;
            let frames = wire_run_mode(&case, request, fixture, false, cancel, None).await;
            let deltas: Vec<_> = frames
                .iter()
                .filter(|f| f["kind"] == "answer_delta")
                .collect();
            assert_eq!(deltas.len(), 1, "{provider:?}: {frames:?}");
            assert_eq!(deltas[0]["run_id"], "configured", "{provider:?}: {frames:?}");
            let result = &frames.last().unwrap()["result"];
            assert_eq!(result["run_id"], "configured", "{provider:?}: {frames:?}");
            assert_eq!(
                result["status"],
                if cancel { "cancelled" } else { "succeeded" },
                "{frames:?}"
            );
            if !cancel {
                assert_eq!(result["text"], "Answer");
                let snapshots: Vec<_> = frames
                    .iter()
                    .filter(|f| f["kind"] == "answer_snapshot")
                    .map(|f| (&f["run_id"], &f["text"]))
                    .collect();
                assert_eq!(snapshots, [(&json!("configured"), &json!("Answer"))], "{provider:?}: {frames:?}");
                assert!(case.root.path().join("delta-completed").exists());
            }
        }
    }
}

fn delta_case(provider: Provider) -> (Case, RunFrame, Fixture) {
    match provider {
        Provider::Claude => {
            let (case, request, fixture) = claude_configured::setup(None, None);
            claude_configured::edit(&case, |v| {
                let steps = v["session"]["script"].as_array_mut().unwrap();
                let stream = |event: Value| json!({"send":{"type":"stream_event","session_id":"00000000-0000-4000-8000-000000000c1a","parent_tool_use_id":null,"event":event}});
                steps.splice(4..4, [
                            stream(json!({"type":"message_start","message":{"id":"a1","model":"claude-managed-model"}})),
                            stream(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
                            stream(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Answer"}})),
                            json!({"wait_for_file":"delta-release","timeout_ms":FIXTURE_BUDGET.as_millis()}),
                            json!({"touch":"delta-completed"}),
                        ]);
                steps.insert(10, stream(json!({"type":"message_stop"})));
            });
            (case, request, fixture)
        }
        Provider::Codex => codex::delta_case(),
    }
}

/// Run public Python iteration against the candidate serve loop, with typed isolated inputs.
#[tokio::test]
async fn configured_deltas_public_python_native_barrier() {
    use std::io::BufReader;
    use std::process::{Command, Stdio};
    crate::system::process::start_test_spawner();
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(4)
        .unwrap();
    let python = std::env::var("AGENT_SUBPROCESS_TEST_PYTHON")
        .unwrap_or_else(|_| if cfg!(windows) { "python" } else { "python3" }.into());
    for provider in [Provider::Claude, Provider::Codex] {
        for cancel in [false, true] {
            let (case, request, fixture) = delta_case(provider);
            let descriptor = json!({"root":case.root.path(), "cwd":case.cwd, "argv":request.executable,
                "provider":provider.name(), "cancel":cancel,
                "model":request.selection.model,"effort":request.selection.effort,
                "deadline_seconds":request.deadline_seconds});
            let mut child = Command::new(&python)
                .args([
                    "-m",
                    "unittest",
                    "test_configured_deltas.NativePublicTest",
                    "-q",
                ])
                .env(
                    "PYTHONPATH",
                    std::env::join_paths([
                        repository.join("src/sdks/python/src"),
                        repository.join("tests/sdks/python"),
                    ])
                    .unwrap(),
                )
                .env("AGENT_SUBPROCESS_D2B_BRIDGE", descriptor.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("Python SDK test interpreter");
            let input = child.stdout.take().unwrap();
            let output = child.stdin.take().unwrap();
            let scope = vec![(provider, crate::system::platform::current().unwrap())];
            let code = crate::rules::evidence::TEST_CONFIGURED_DELTA_ROUTES
                .scope(
                    scope.clone(),
                    crate::rules::evidence::TEST_CONFIGURED_ROUTES.scope(
                        scope,
                        FIXTURE.scope(
                            fixture,
                            crate::serve(move |identity, sender, close, stop| {
                                let (writer, thread) =
                                    Writer::start_sink(identity, move || output)?;
                                let read_writer = writer.clone();
                                std::thread::spawn(move || {
                                    crate::wire::protocol::read_frames(
                                        &mut BufReader::new(input),
                                        sender,
                                        close,
                                        stop,
                                        read_writer,
                                    )
                                });
                                Ok((writer, move || thread.join().unwrap()))
                            }),
                        ),
                    ),
                )
                .await;
            assert_eq!(code, 0);
            let output = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

async fn queued_policy_change(
    writer: Writer,
    inbound: mpsc::Sender<Inbound>,
    release: PathBuf,
    positive: &str,
    policy: &str,
    hold: std::sync::Arc<transport::ApprovalHold>,
    replacement: bool,
) {
    let next = |writer: Writer| async move {
        poll_fixture(|| writer.take_event_for_one_turn_test())
            .await
            .unwrap()
    };
    let card = loop {
        let e = next(writer.clone()).await;
        if e["kind"] == "approval_request" {
            break e;
        }
    };
    let choice = if policy == "auto_approve"
        && card["data"]["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == positive)
    {
        positive
    } else {
        approval::offered_refusal(&card["data"]).unwrap()
    };
    let reply =
        json!({"type":"approval_reply","request_id":card["data"]["request_id"],"decision":choice});
    inbound
        .send(Inbound::Command(
            "queued".into(),
            reply.as_object().unwrap().clone(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(FIXTURE_BUDGET, hold.entered.notified())
        .await
        .unwrap();
    fs::write(&release, "").unwrap();
    let mut settled = policy_assertions::Settlement::default();
    let mut resolved = false;
    let mut rejected = false;
    let mut new_card = None;
    while !resolved || !rejected || (replacement && new_card.is_none()) {
        let e = next(writer.clone()).await;
        settled.observe(&e, &card, "queued", None, true, &[&card]);
        if e["kind"] == "approval_resolved" {
            assert!(!resolved);
            resolved = true;
        }
        if e["kind"] == "command_result" && e["data"]["command_id"] == "queued" {
            assert!(!rejected);
            rejected = true;
        }
        if e["kind"] == "approval_request" {
            new_card = Some(e);
        }
    }
    hold.resume.notify_one();
    if let Some(new_card) = new_card {
        let reply = json!({"type":"approval_reply","request_id":new_card["data"]["request_id"],"decision":"deny"});
        inbound
            .send(Inbound::Command(
                "policy-reply".into(),
                reply.as_object().unwrap().clone(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(FIXTURE_BUDGET, hold.entered.notified())
            .await
            .unwrap();
        hold.resume.notify_one();
    }
    fs::write(release.parent().unwrap().join("stale-checked"), "").unwrap();
}

/// Stop the run while the CLI stalls. `read` is the event that shows how far
/// the core has read when the file of the fake alone would not.
async fn stalled_policy_cancel(case: &Case, request: RunFrame, fixture: Fixture, read: Option<&str>) {
    let (result, _) = case
        .run_controlled(request, fixture, vec![], |writer, stop, _| async move {
            wait_file(&case.root.path().join("policy-running"))
                .await
                .unwrap();
            if let Some(kind) = read {
                poll_fixture(|| writer.take_event_for_one_turn_test().filter(|event| event["kind"] == kind))
                    .await
                    .unwrap();
            }
            // Only `advance` moves the close deadlines from here on, so a slow
            // child cannot miss the end of its input.
            tokio::time::pause();
            stop.request(StopReason::Cancel);
            wait_on_paused_clock(case.root.path().join("policy-interrupted")).await;
            // One tick more: a timer fires at the next whole millisecond.
            tokio::time::advance(CLOSE_GRACE / 2 + Duration::from_millis(1)).await;
            wait_on_paused_clock(case.root.path().join("policy-eof")).await;
            tokio::time::resume();
        })
        .await;
    assert_eq!(result["result"]["status"], "cancelled", "{result}");
}

/// Await a fixture-owned file while the paused clock stands still: a blocking
/// task keeps it from advancing on its own, and the give-up is wall time.
async fn wait_on_paused_clock(path: PathBuf) {
    tokio::task::spawn_blocking(move || {
        let give_up = std::time::Instant::now() + FIXTURE_BUDGET;
        while !path.exists() {
            assert!(std::time::Instant::now() < give_up, "missing {}", path.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    })
    .await
    .unwrap();
}

mod auto_approve_claude;
mod auto_approve_codex;
