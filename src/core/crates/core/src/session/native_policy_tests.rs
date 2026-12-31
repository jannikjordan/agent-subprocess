//! Native adapters under the real session lifecycle, with a frozen control clock.
use super::*;
use crate::system::platform::TemporaryDirectory;
use std::fs;

const THREAD: &str = "00000000-0000-7000-8000-00000000c0de";
const TURN: &str = "00000000-0000-7000-8000-0000000000a1";

fn expect(frame: Value) -> Value {
    json!({"expect":frame})
}
fn send(frame: Value) -> Value {
    json!({"send":frame})
}

fn script(provider: Provider, cwd: &Path, home: &Path) -> Value {
    let (version, mut steps, interrupt) = if provider == Provider::Claude {
        (
            "2.1.340 (Claude Code)",
            vec![
                expect(json!({"type":"control_request","request_id":"initialize"})),
                send(
                    json!({"$template":"claude.initialize_response","response":{"request_id":"initialize"}}),
                ),
                expect(json!({"type":"user"})),
                send(json!({"$template":"claude.system_init"})),
            ],
            json!({"type":"control_request","request_id":"interrupt-1","request":{"subtype":"interrupt"}}),
        )
    } else {
        let config = json!({"config":{"projects":{cwd.to_str().unwrap():{"trust_level":"trusted"}}},"origins":{},"layers":[]});
        let thread = json!({"id":THREAD,"cwd":cwd,"environments":[{"environmentId":"local","cwd":cwd,"runtimeWorkspaceRoots":[cwd]}]});
        (
            "codex-cli 0.175.0",
            vec![
                expect(json!({"id":1,"method":"initialize"})),
                send(
                    json!({"$template":"codex.initialize_response","id":1,"result":{"codexHome":home}}),
                ),
                expect(json!({"method":"initialized"})),
                expect(json!({"id":2,"method":"configRequirements/read"})),
                send(json!({"id":2,"result":{"requirements":null}})),
                expect(json!({"id":3,"method":"config/read"})),
                send(json!({"id":3,"result":config})),
                expect(json!({"id":4,"method":"thread/start"})),
                send(
                    json!({"id":4,"result":{"model":"gpt-6-luna","reasoningEffort":"low","cwd":cwd,"approvalPolicy":"on-request","approvalsReviewer":"user",
                "thread":thread,"runtimeWorkspaceRoots":[cwd],"activePermissionProfile":null,
                "sandbox":{"type":"workspaceWrite","networkAccess":false,"writableRoots":[],"excludeTmpdirEnvVar":true,"excludeSlashTmp":false}}}),
                ),
                expect(json!({"id":5,"method":"config/read"})),
                send(json!({"id":5,"result":config})),
                expect(json!({"id":6,"method":"collaborationMode/list"})),
                send(json!({"id":6,"result":{"data":[]}})),
                expect(json!({"id":7,"method":"turn/start"})),
                send(json!({"$template":"codex.turn_response","id":7})),
            ],
            json!({"id":8,"method":"turn/interrupt","params":{"threadId":THREAD,"turnId":TURN}}),
        )
    };
    steps.extend([
        json!({"touch":"native-running"}),
        expect(interrupt),
        json!({"touch":"native-interrupted"}),
        // Withhold both acknowledgement and completion until the core closes stdin.
        json!({"expect_eof":true}),
    ]);
    json!({"version":version,"observe":"observations.jsonl","session":{"script":steps}})
}

async fn stalled(provider: Provider) {
    crate::system::process::start_test_spawner();
    // Build before freezing time. Only the installed fake executable is launched below.
    let executable = crate::rules::evidence::schema_fake_cli();
    let root = TemporaryDirectory::for_test();
    let cwd = root.path().join("workspace");
    let home = root.path().join("home");
    fs::create_dir(&cwd).unwrap();
    fs::create_dir(&home).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let cleanup_scope = crate::system::process::test_cleanup::Scope::new(&cwd);
    let scenario = root.path().join("scenario.json");
    fs::write(&scenario, script(provider, &cwd, &home).to_string()).unwrap();
    let mut environment =
        crate::screening::user_cli::launch_environment(&crate::system::platform::environment(), &[]).unwrap();
    for key in ["HOME", "USERPROFILE", "CODEX_HOME", "CLAUDE_CONFIG_DIR"] {
        environment.retain(|(name, _)| name != key);
        environment.push((key.into(), home.as_os_str().into()));
    }
    let request = OpenSession {
        local_only: crate::system::policy::LocalOnly::Off,
        child_requests: crate::session::authority::ChildRequests::AsBefore,
        provider_turns: false,
        context_events: false,
        context_window: None,
        sub_agents: Default::default(),
        app_tools: None,
        cwd: cwd.to_str().unwrap().into(),
        executable: Some(vec![
            executable.to_str().unwrap().into(),
            scenario.to_str().unwrap().into(),
        ]),
        mode: "ask".into(),
        family: None,
        selection: ModelSelection {
            model: Some(
                if provider == Provider::Claude {
                    "haiku"
                } else {
                    "gpt-6-luna"
                }
                .into(),
            ),
            effort: Some("low".into()),
        },
        title: None,
        resume: None,
        ephemeral: false,
        trust_workspace: true,
        environment,
        startup: 120.0,
        turn: None,
        approval_timeout: None,
        approval_policy: Some("auto_deny".into()),
        policy_decision: false,
        idle: None,
    };
    let id = RunIdentity {
        run_id: "native-stall".into(),
        provider,
    };
    let writer = Writer::new();
    let (_signal, stop) = crate::system::process::stop_channel();
    let (input, frames) = mpsc::channel(8);
    let (_close_tx, close) = watch::channel(None);
    let mut observed = Vec::new();
    let wall = std::time::Instant::now();
    let started = Instant::now();
    let driver = crate::system::claims::TEST_NAMESPACE.scope(
        home.clone(),
        run_open(id, Ok(request), &writer, frames, close, &stop, started, one_turn::Mode::Chat),
    );
    let publication_lock = Mutex::new(None);
    let caller = async {
        let (mut sent, mut interrupted, mut advanced, mut attested) = (false, false, false, false);
        loop {
            if wall.elapsed() > Duration::from_secs(30) {
                return false;
            }
            while let Some(frame) = writer.take_session_event() {
                attested |= frame["kind"] == "session" && frame["data"]["state"] == "attested";
                if !sent && frame["kind"] == "session" {
                    input
                        .send(Inbound::Command(
                            "send".into(),
                            json!({"type":"send","text":"Synthetic"})
                                .as_object()
                                .unwrap()
                                .clone(),
                        ))
                        .await
                        .unwrap();
                    sent = true;
                }
                observed.push(frame);
            }
            if !interrupted && attested && root.path().join("native-running").exists() {
                input
                    .send(Inbound::Command(
                        "interrupt".into(),
                        json!({"type":"interrupt"}).as_object().unwrap().clone(),
                    ))
                    .await
                    .unwrap();
                interrupted = true;
            }
            if !advanced && root.path().join("native-interrupted").exists() {
                // Freeze only after native startup and interrupt delivery. This keeps
                // filesystem and subprocess startup independent of the control clock.
                if provider == Provider::Codex {
                    let lock = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(root.path().join(".fake-observations/lock"))
                        .unwrap();
                    lock.lock().unwrap();
                    *publication_lock.lock().unwrap() = Some(lock);
                }
                assert_eq!(CONTROL_TIMEOUT, Duration::from_secs(30));
                tokio::time::pause();
                let frozen = Instant::now();
                tokio::time::advance(CONTROL_TIMEOUT).await;
                assert_eq!(Instant::now() - frozen, CONTROL_TIMEOUT);
                tokio::time::resume();
                advanced = true;
            }
            if let Some(terminal) = writer.take_finished_for_test() {
                assert!(advanced, "{terminal:?} {observed:?}");
                assert_eq!(terminal["session"]["status"], "failed", "{terminal}");
                assert_eq!(
                    terminal["session"]["error"]["code"], "provider_error",
                    "{terminal}"
                );
                return true;
            }
            tokio::task::yield_now().await;
        }
    };
    let observer = async {
        let entering = std::time::Instant::now();
        let entered = loop {
            if cleanup_scope
                .gate
                .arrived
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                break true;
            }
            if entering.elapsed() >= Duration::from_secs(30) {
                break false;
            }
            tokio::task::yield_now().await;
        };
        // Codex publication is blocked through the entire 250 ms settlement grace.
        drop(publication_lock.lock().unwrap().take());
        let records = if entered {
            eof_records(root.path()).await
        } else {
            None
        };
        cleanup_scope.gate.release.notify_one();
        records
    };
    let (_, caller_finished, records) = tokio::join!(driver, caller, observer);
    assert!(caller_finished, "native fixture stalled: {observed:?}");
    assert!(
        !cleanup_scope
            .gate
            .expired
            .load(std::sync::atomic::Ordering::SeqCst)
    );
    let records = records.expect("native fixture did not acknowledge EOF");
    for (command, outcome) in [("send", "accepted"), ("interrupt", "rejected")] {
        let receipts: Vec<_> = observed
            .iter()
            .filter(|f| f["kind"] == "command_result" && f["data"]["command_id"] == command)
            .collect();
        assert_eq!(receipts.len(), 1, "{observed:?}");
        assert_eq!(receipts[0]["data"]["outcome"], outcome);
        if command == "interrupt" {
            assert_eq!(receipts[0]["data"]["error"]["code"], "provider_error");
        }
    }
    let turns: Vec<_> = observed
        .iter()
        .filter(|f| f["kind"] == "turn_finished")
        .collect();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["data"]["outcome"], "failed");
    let interrupts: Vec<_> = records
        .iter()
        .filter(|r| {
            r["received"]["method"] == "turn/interrupt"
                || r["received"]["request"]["subtype"] == "interrupt"
        })
        .collect();
    assert_eq!(interrupts.len(), 1);
    assert!(!root.path().join("effect").exists());
}

#[tokio::test]
async fn claude_native_stalled_interruption_uses_virtual_time() {
    stalled(Provider::Claude).await;
}
#[tokio::test]
async fn codex_native_stalled_interruption_uses_virtual_time() {
    stalled(Provider::Codex).await;
}

/// Wait for native stdin EOF evidence, independent of later script completion.
async fn eof_records(root: &Path) -> Option<Vec<Value>> {
    let started = Instant::now();
    // Cleanup may kill the fake after its reader records EOF but before the
    // script resumes or completes. Only the reader's observation is required.
    let records = loop {
        let source = fs::read_to_string(root.join("observations.jsonl")).unwrap();
        // Observer publishes whole snapshots atomically, even if cleanup kills a writer.
        let records: Vec<Value> = source
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        if records.iter().any(|record| record["stdin_eof"] == true) {
            break records;
        }
        if started.elapsed() >= crate::system::process::test_cleanup::BOUND {
            return None;
        }
        tokio::task::yield_now().await;
    };
    assert!(records.iter().any(|record| record["stdin_eof"] == true));
    Some(records)
}

#[tokio::test(start_paused = true)]
async fn native_eof_assertion_waits_for_acknowledgement() {
    let root = TemporaryDirectory::for_test();
    let observations = root.path().join("observations.jsonl");
    fs::write(&observations, b"").unwrap();
    let setup_started = Instant::now();
    tokio::time::advance(Duration::from_secs(11)).await;
    assert!(setup_started.elapsed() > Duration::from_secs(10));
    let reader = eof_records(root.path());
    let fake = async {
        // Evidence can arrive after setup consumed an entire wait budget.
        tokio::task::yield_now().await;
        // Model termination after the reader observed EOF: no marker or completion.
        fs::write(&observations, b"{\"stdin_eof\":true}\n").unwrap();
    };
    let (records, ()) = tokio::join!(reader, fake);
    assert!(records.is_some());
}

#[tokio::test(start_paused = true)]
async fn native_eof_wait_still_requires_evidence_within_its_own_bound() {
    let root = TemporaryDirectory::for_test();
    fs::write(root.path().join("observations.jsonl"), b"").unwrap();
    let reader = eof_records(root.path());
    let expire = async {
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(11)).await;
    };
    let (records, ()) = tokio::join!(reader, expire);
    assert!(records.is_none());
}

#[tokio::test(start_paused = true)]
async fn native_cleanup_gate_expires_without_eof() {
    let root = TemporaryDirectory::for_test();
    let scope = crate::system::process::test_cleanup::Scope::new(root.path());
    let cleanup = async {
        scope.gate.wait().await;
        fs::write(root.path().join("cleanup-released"), b"").unwrap();
    };
    let expire = async {
        scope.gate.entered.notified().await;
        tokio::time::advance(crate::system::process::test_cleanup::BOUND + Duration::from_secs(1)).await;
    };
    tokio::join!(cleanup, expire);
    assert!(scope.gate.expired.load(std::sync::atomic::Ordering::SeqCst));
    assert!(root.path().join("cleanup-released").exists());
}
