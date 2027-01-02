//! The writer verdict is held explicitly so event ordering needs no timing assumptions.

use super::*;
use crate::session::authority::ChildRequests;
use crate::system::process::ChildInput;
use crate::screening::user_cli::screen::Screen;
use std::io;
use std::task::Context;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, Lines};
use tokio::sync::oneshot;

const ID: &str = "00000000-0000-4000-8000-000000000c1a";

fn settings() -> Settings {
    let environment = crate::system::platform::Environment::default();
    Settings {
        child_requests: ChildRequests::AsBefore,
        provider_turns: false,
        context_events: false,
        context_window: None,
        sub_agents: Default::default(),
        configured: Some(configured::Policy::new(
            None,
            Arc::new(Screen::new(
                Provider::Claude,
                environment.clone(),
                Instant::now() + CONTROL_TIMEOUT,
            )),
            &environment,
        )),
        cwd: String::new(),
        selection: ModelSelection {
            model: None,
            effort: None,
        },
        environment: vec![],
        mode: "ask".into(),
        resume: None,
        title: None,
        generation: 1,
        ephemeral: true,
    }
}

#[cfg(not(windows))]
fn input_pipe() -> (ChildInput, tokio::io::DuplexStream) {
    let (input, peer) = tokio::io::duplex(8192);
    (Box::new(input), peer)
}

#[cfg(windows)]
fn input_pipe() -> (ChildInput, std::fs::File) {
    let (input, peer, _) = process::stdin_pipe_for_test().unwrap();
    (input, peer)
}

struct TestInput<const OVERLAPPED: bool> {
    pipe: DuplexStream,
    blocked: Arc<tokio::sync::Notify>,
}

impl<const OVERLAPPED: bool> AsyncWrite for TestInput<OVERLAPPED> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if OVERLAPPED {
            assert!(bytes.ends_with(b"\n"), "submit the full remaining line");
        }
        let result = Pin::new(&mut self.pipe).poll_write(cx, bytes);
        if result.is_pending() {
            self.blocked.notify_one();
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

impl<const OVERLAPPED: bool> transport::Input for TestInput<OVERLAPPED> {
    const OVERLAPPED: bool = OVERLAPPED;

    fn poll_write_completion(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        assert!(
            !OVERLAPPED,
            "Claude prompt writes must not probe overlapped completion"
        );
        Poll::Ready(Ok(()))
    }
}

async fn read_frame(lines: &mut Lines<BufReader<DuplexStream>>) -> Value {
    serde_json::from_str(&lines.next_line().await.unwrap().expect("native frame")).unwrap()
}

async fn write_frame(stdout: &mut DuplexStream, frame: Value) {
    stdout
        .write_all(&transport::encode(frame).unwrap())
        .await
        .unwrap();
}

async fn expect_event(
    events: &mut mpsc::Receiver<ProviderEvent>,
    matching: impl Fn(&ProviderEvent) -> bool,
) {
    while let Some(event) = events.recv().await {
        assert!(
            !matches!(event, ProviderEvent::Failed(_)),
            "unexpected provider failure"
        );
        if matching(&event) {
            return;
        }
    }
    panic!("provider closed before the expected event");
}

enum PromptCase {
    First,
    Interrupt,
    Burst,
}

async fn prompt_exchange<const OVERLAPPED: bool>(case: PromptCase) {
    let dir = crate::system::platform::TemporaryDirectory::for_test();
    let cwd = crate::system::platform::resolve(dir.path()).unwrap();
    let store = Store::new(Provider::Claude, Some(cwd.clone()))
        .with_fixture_namespace(dir.path().to_owned());
    store.bind(false, false).unwrap();
    let mut settings = settings();
    settings.configured = None;
    settings.cwd = cwd.to_str().unwrap().into();
    let (events, mut received) = ProviderEvents::for_test_with_store(store.clone());
    let (input, peer) = tokio::io::duplex(128);
    let (mut stdout, output) = tokio::io::duplex(64 * 1024);
    let blocked = Arc::new(tokio::sync::Notify::new());
    let mut connection = Connection::new(
        &settings,
        &events,
        &store,
        false,
        TestInput::<OVERLAPPED> {
            pipe: input,
            blocked: Arc::clone(&blocked),
        },
        Box::new(output),
    );
    let (control, mut controls) = mpsc::channel(1);
    let mut lines = BufReader::new(peer).lines();
    let burst = matches!(case, PromptCase::Burst);
    let interrupt = matches!(case, PromptCase::Interrupt);
    let text = if interrupt {
        "x".repeat(4096)
    } else {
        "first".to_owned()
    };
    if burst {
        let ready = json!({"type":"keep_alive"}).to_string() + "\n";
        stdout
            .write_all(ready.repeat(CONTROL_QUEUE * 3).as_bytes())
            .await
            .unwrap();
        connection.prompt = Some(Prompt {
            slash: false,
            input: Input::Turn(1, text.clone()),
            deadline: Instant::now() + CONTROL_TIMEOUT,
            store_check: None,
            policy_check: None,
            write: None,
        });
    }
    let initialized = AtomicBool::new(false);
    let drive = async {
        if burst {
            connection.drive(&mut controls).await
        } else {
            connection
                .exchange(
                    &mut controls,
                    Instant::now() + CONTROL_TIMEOUT,
                    &initialized,
                )
                .await
        }
    };
    let fake = async {
        if !burst {
            assert_eq!(
                read_frame(&mut lines).await,
                codec::control("initialize", "initialize")
            );
            write_frame(
                &mut stdout,
                json!({"type":"control_response","response":{
                    "request_id":"initialize","subtype":"success","response":{}
                }}),
            )
            .await;
        }
        expect_event(&mut received, |event| {
            matches!(event, ProviderEvent::Ready(_, _))
        })
        .await;
        if !burst {
            control
                .send(Control::Send {
                    turn: 1,
                    text: text.clone(),
                })
                .await
                .unwrap();
        }
        if interrupt {
            blocked.notified().await;
            events.stop_grants(1);
            control.send(Control::Interrupt(1)).await.unwrap();
            // The one-slot channel stays full until the adapter receives the interrupt.
            drop(control.reserve().await.unwrap());
        }
        let prompt = read_frame(&mut lines).await;
        assert_eq!(prompt["message"]["content"], text);
        assert_eq!(prompt["session_id"], "default");
        write_frame(
            &mut stdout,
            json!({"type":"system","subtype":"init",
            "permissionMode":"default","session_id":ID,"model":"claude-haiku-5-5","cwd":cwd}),
        )
        .await;
        expect_event(&mut received, |event| {
            matches!(event, ProviderEvent::Attested(_, _))
        })
        .await;
        if interrupt {
            assert_eq!(
                read_frame(&mut lines).await,
                codec::control("interrupt-1", "interrupt")
            );
            write_frame(
                &mut stdout,
                json!({"type":"control_response","response":{
                    "request_id":"interrupt-1","subtype":"success"
                }}),
            )
            .await;
            // Sent before `init`, so the stop is repeated once it arrives.
            assert_eq!(
                read_frame(&mut lines).await,
                codec::control("interrupt-1-again-1", "interrupt")
            );
            write_frame(
                &mut stdout,
                json!({"type":"control_response","response":{
                    "request_id":"interrupt-1-again-1","subtype":"success"
                }}),
            )
            .await;
            write_frame(
                &mut stdout,
                json!({"type":"result","subtype":"error_during_execution",
                "is_error":true,"terminal_reason":"aborted_tools","session_id":ID}),
            )
            .await;
            expect_event(&mut received, |event| {
                matches!(
                    event,
                    ProviderEvent::FinishedAfterInterrupt(1, "interrupted")
                )
            })
            .await;
        }
        if interrupt {
            control
                .send(Control::Send {
                    turn: 2,
                    text: "next".into(),
                })
                .await
                .unwrap();
            let next = read_frame(&mut lines).await;
            assert_eq!(next["message"]["content"], "next");
            assert_eq!(next["session_id"], ID);
        }
        write_frame(
            &mut stdout,
            json!({"type":"result","subtype":"success","is_error":false,"session_id":ID}),
        )
        .await;
        let turn = if interrupt { 2 } else { 1 };
        expect_event(
            &mut received,
            |event| matches!(event, ProviderEvent::Finished(id, "completed") if *id == turn),
        )
        .await;
        control.send(Control::Close).await.unwrap();
        assert!(lines.next_line().await.unwrap().is_none());
    };
    let (result, ()) = tokio::time::timeout(CONTROL_TIMEOUT, async { tokio::join!(drive, fake) })
        .await
        .expect("Claude exchange completed");
    assert!(matches!(result, Ok(Next::Close)), "{:?}", result.err());
}

#[tokio::test]
async fn overlapped_first_prompt_can_trigger_init() {
    prompt_exchange::<true>(PromptCase::First).await;
}

#[tokio::test]
async fn interrupt_during_backpressure_keeps_stdin_usable() {
    prompt_exchange::<false>(PromptCase::Interrupt).await;
}

#[tokio::test]
async fn a_buffered_stdout_burst_does_not_fill_stdin_queue() {
    prompt_exchange::<false>(PromptCase::Burst).await;
}

fn tool_use() -> Value {
    json!({"type":"assistant","session_id":ID,"uuid":"tool-start",
        "message":{"model":"claude-managed-model","content":[{"type":"tool_use",
            "id":"read-1","name":"Read","input":{"file_path":"synthetic.txt"}}]}})
}

fn tool_result() -> Value {
    json!({"type":"user","session_id":ID,"uuid":"tool-finish",
        "message":{"content":[{"type":"tool_result","tool_use_id":"read-1","content":"Synthetic output"}]}})
}

fn pending_verification(connection: &mut Connection<'_>) -> oneshot::Sender<Result<()>> {
    let (release, verdict) = oneshot::channel();
    connection.verification = Some(Box::pin(async move { verdict.await.unwrap() }));
    release
}

async fn assert_pending(connection: &mut Connection<'_>) {
    tokio::select! {
        biased;
        _ = checked(connection.verification.as_mut()) => panic!("writer verdict was not held"),
        () = std::future::ready(()) => {},
    }
}

fn take_tools(received: &mut mpsc::Receiver<ProviderEvent>) -> Vec<Value> {
    let mut tools = vec![];
    while let Ok(event) = received.try_recv() {
        match event {
            ProviderEvent::Event(_, kind, data) if kind == "tool_call" => tools.push(data),
            ProviderEvent::Event(_, kind, _) => panic!("unexpected visible event: {kind}"),
            ProviderEvent::Approval(_) => panic!("unexpected approval"),
            _ => {}
        }
    }
    tools
}

#[tokio::test]
async fn writer_verification_orders_tool_use_and_results_and_discards_on_failure() {
    for existing_call in [false, true] {
        for success in [false, true] {
            let settings = settings();
            let store = Store::new(Provider::Claude, None);
            let (events, mut received) = ProviderEvents::for_test();
            let (input, _peer) = input_pipe();
            let mut connection = Connection::new(
                &settings,
                &events,
                &store,
                false,
                input,
                Box::new(std::io::Cursor::new(Vec::<u8>::new())),
            );
            connection.native_id = Some(ID.into());
            connection.model = Some("claude-managed-model".into());
            connection.ready = true;
            // Exercise a new writer check after init, with either an empty
            // call registry or a tool whose start was already published.
            connection.attested = true;
            connection.turn = Some(Turn {
                id: 1,
                prompt_id: "prompt-1".into(),
                interrupt: None,
                interrupt_ack: false,
                outcome: None,
                pending_usage: None,
                initialized: false,
                refused: false,
                answered: false,
                slash: false,
                compaction: Default::default(),
                requested: None,
            });
            if existing_call {
                connection.receive(tool_use(), false).await.unwrap();
                let tools = take_tools(&mut received);
                assert_eq!(tools.len(), 1);
                assert_eq!(tools[0]["status"], "started");
            }
            let release = pending_verification(&mut connection);
            assert_pending(&mut connection).await;
            if !existing_call {
                connection.receive(tool_use(), false).await.unwrap();
            }
            connection.receive(tool_result(), false).await.unwrap();
            assert_pending(&mut connection).await;
            assert!(
                take_tools(&mut received).is_empty(),
                "published before writer verdict"
            );
            let failure = Failure::new("unsupported_setting", "Writer verification failed.");
            release
                .send(if success {
                    Ok(())
                } else {
                    Err(failure.clone().into())
                })
                .unwrap();
            let verdict = checked(connection.verification.as_mut()).await;
            connection.verification = None;
            if success {
                verdict.unwrap();
                connection.complete_verification().await.unwrap();
                let tools = take_tools(&mut received);
                let statuses: Vec<_> = tools
                    .iter()
                    .map(|t| t["status"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    statuses,
                    if existing_call {
                        vec!["completed"]
                    } else {
                        vec!["started", "completed"]
                    }
                );
                assert!(tools.iter().all(|t| t["call_id"] == "read-1"));
                assert_eq!(tools.last().unwrap()["output"], "Synthetic output");
            } else {
                connection.fail(verdict.unwrap_err()).await.unwrap();
                assert!(connection.deferred.is_empty());
                assert!(
                    matches!(received.try_recv(), Ok(ProviderEvent::Failed(error)) if error == failure)
                );
                assert!(
                    take_tools(&mut received).is_empty(),
                    "published after failed verification"
                );
            }
        }
    }
}

#[tokio::test]
async fn writer_verification_barrier_bounds_all_non_control_frames() {
    let settings = settings();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let (input, _peer) = input_pipe();
    let mut connection = Connection::new(
        &settings,
        &events,
        &store,
        false,
        input,
        Box::new(std::io::Cursor::new(Vec::<u8>::new())),
    );
    let _release = pending_verification(&mut connection);
    for index in 0..CONTROL_QUEUE {
        connection
            .receive(
                if index % 2 == 0 {
                    tool_result()
                } else {
                    json!({"type":"future_output","text":"Synthetic"})
                },
                false,
            )
            .await
            .unwrap();
    }
    assert_pending(&mut connection).await;
    assert_eq!(connection.deferred.len(), CONTROL_QUEUE);
    let error = connection.receive(tool_result(), false).await.unwrap_err();
    assert_eq!(error.code(), Some("protocol_error"));
    connection.fail(error).await.unwrap();
    assert!(connection.deferred.is_empty());
    assert!(
        matches!(received.try_recv(), Ok(ProviderEvent::Failed(error)) if error.code == "protocol_error")
    );
    assert!(take_tools(&mut received).is_empty());
}

#[tokio::test]
async fn macscreen_omitted_native_effort_is_not_attested() {
    let mut settings = settings();
    settings.selection.effort = Some("high".into());
    let store = Store::new(Provider::Claude, None);
    let (events, _) = ProviderEvents::for_test();
    let (input, _peer) = input_pipe();
    let mut connection = Connection::new(
        &settings,
        &events,
        &store,
        false,
        input,
        Box::new(std::io::Cursor::new(Vec::<u8>::new())),
    );
    connection.observe_effort(&Value::Null).unwrap();
    assert_eq!(connection.effort, None);
    assert!(connection.observe_effort(&json!("low")).is_err());
}

/// Keep Close unavailable so EOF must be observed before the delayed exit status.
#[tokio::test]
async fn configured_stdout_eof_before_close_uses_the_delayed_exit_verdict() {
    process::start_test_spawner();
    for code in [7, 0] {
        let directory = crate::system::platform::TemporaryDirectory::for_test();
        let scenario = directory.path().join("eof.json");
        std::fs::write(
            &scenario,
            json!({"session":{"script":[
                {"close_stdout":true}, {"sleep_ms":600}, {"exit":code}
            ]}})
            .to_string(),
        )
        .unwrap();
        let spec = process::Spec {
            argv: vec![
                crate::rules::evidence::schema_fake_cli().into(),
                scenario.into(),
                "--input-format".into(),
                "stream-json".into(),
            ],
            cwd: directory.path().to_owned(),
            env: vec![],
            label: "session",
        };
        let settings = settings();
        let store = Store::new(Provider::Claude, None);
        let (events, _received) = ProviderEvents::for_test();
        let (_control, mut controls) = mpsc::channel(1);
        let (_signal, stop) = process::stop_channel();
        let result = process::with_one_turn_child(
            (spec, crate::system::process::StartGate::off()),
            &stop,
            Instant::now() + CONTROL_TIMEOUT,
            |input, output| async {
                let mut connection =
                    Connection::new(&settings, &events, &store, false, input, output);
                // Seed the state after a validated successful turn. The control
                // sender stays alive and never supplies Close.
                connection.ready = true;
                connection.attested = true;
                connection.configured_turn.terminal = Some(json!({
                    "type":"result", "subtype":"success", "is_error":false,
                }));
                connection.drive(&mut controls).await
            },
        )
        .await;
        if code == 0 {
            assert!(matches!(result, Ok(Next::Close)));
        } else {
            let error = result.err().expect("nonzero exit fails").into_failure();
            assert_eq!(error.code, "provider_error", "{error:?}");
            assert_eq!(
                error.message,
                "The CLI exited unsuccessfully after its answer."
            );
        }
    }
}

#[tokio::test]
async fn stdout_eof_waits_for_writer_verification_and_deferred_result() {
    for initially_attested in [false, true] {
        for kind in [
            "success",
            "writer_timeout",
            "writer_failure",
            "failed_result",
            "missing_result",
            "non_configured",
        ] {
            let mut settings = settings();
            if kind == "non_configured" {
                settings.configured = None;
            }
            let directory = crate::system::platform::TemporaryDirectory::for_test();
            let store = Store::new(Provider::Claude, Some(directory.path().to_owned()))
                .with_fixture_namespace(directory.path().to_owned());
            store.bind(false, false).unwrap();
            let (events, mut received) = ProviderEvents::for_test_with_store(store.clone());
            // Production verification holds this claim before publishing attestation.
            events
                .confirm_writer_claim(ID, Instant::now() + CONTROL_TIMEOUT)
                .await
                .unwrap();
            if kind == "writer_timeout" {
                tokio::time::pause();
            }
            let started = Instant::now();
            let (input, _peer) = input_pipe();
            let assistant = json!({"type":"assistant","session_id":ID,
                "message":{"model":"claude-managed-model","content":[{"type":"text","text":"Answer"}]}});
            let failed_result = kind == "failed_result";
            let terminal = json!({"type":"result","session_id":ID,
                "subtype":if failed_result { "error_during_execution" } else { "success" },
                "is_error":failed_result,"uuid":"result"});
            let wire = if kind == "missing_result" {
                format!("{assistant}\n")
            } else {
                format!("{assistant}\n{terminal}\n")
            };
            let mut connection = Connection::new(
                &settings,
                &events,
                &store,
                false,
                input,
                Box::new(std::io::Cursor::new(wire.into_bytes())),
            );
            connection.native_id = Some(ID.into());
            connection.model = Some("claude-managed-model".into());
            connection.ready = true;
            connection.attested = initially_attested;
            connection.turn = Some(Turn {
                id: 1,
                prompt_id: "prompt-1".into(),
                interrupt: None,
                interrupt_ack: false,
                outcome: None,
                pending_usage: None,
                initialized: false,
                refused: false,
                answered: false,
                slash: false,
                compaction: Default::default(),
                requested: None,
            });
            connection.configured_turn.prompt = Some("prompt-1".into());
            let release = pending_verification(&mut connection);
            if kind == "writer_timeout" {
                let verdict = connection.verification.take().unwrap();
                // The real writer check owns its deadline. Keep the verdict
                // pending here and reproduce that bound without wall-clock time.
                connection.verification = Some(Box::pin(async move {
                    timeout_at(started + CONTROL_TIMEOUT, verdict)
                        .await
                        .unwrap_or_else(|_| Err(Failure::timeout().into()))
                }));
            }
            let (_control, mut controls) = mpsc::channel(1);
            let mut drive = Box::pin(connection.drive(&mut controls));
            // Every stdout frame and EOF is already readable. Poll the driver
            // until it waits for verification; ordinary sessions fail at EOF.
            let early = tokio::select! {
                biased;
                result = &mut drive => Some(result),
                () = std::future::ready(()) => None,
            };
            assert_eq!(early.is_some(), kind == "non_configured", "{kind}");
            if kind != "non_configured" {
                assert!(
                    received.try_recv().is_err(),
                    "{kind}: published before verdict"
                );
            }
            let failure = match kind {
                "writer_failure" => Some(Failure::new(
                    "unsupported_setting",
                    "Writer verification failed.",
                )),
                "writer_timeout" => Some(Failure::timeout()),
                _ => None,
            };
            let result = if let Some(result) = early {
                result
            } else {
                if kind == "writer_timeout" {
                    tokio::time::advance(CONTROL_TIMEOUT).await;
                } else {
                    release
                        .send(match &failure {
                            Some(failure) => Err(failure.clone().into()),
                            None => Ok(()),
                        })
                        .unwrap();
                }
                // Allow the writer check and the subsequent writer shutdown
                // their separate production bounds.
                timeout_at(started + CONTROL_TIMEOUT * 2, drive)
                    .await
                    .expect("EOF must complete within the writer bounds")
            };
            assert!(
                Instant::now() - started <= CONTROL_TIMEOUT * 2,
                "{kind}: unbounded EOF"
            );
            if kind == "writer_timeout" {
                assert!(Instant::now() - started >= CONTROL_TIMEOUT);
            }
            if kind == "success" {
                assert!(
                    matches!(result, Ok(Next::Close)),
                    "{kind}: {:?}",
                    result.err()
                );
            } else {
                let error = result
                    .err()
                    .expect("EOF must fail without a verified success");
                assert_eq!(error.code(), Some("provider_error"), "{kind}: {error:?}");
            }
            let mut attestations = 0;
            let mut finished = vec![];
            let mut failures = vec![];
            while let Ok(event) = received.try_recv() {
                match event {
                    ProviderEvent::Attested(report, _) => {
                        assert_eq!(report["state"], "attested", "{kind}");
                        assert_eq!(report["native_session_id"], ID, "{kind}");
                        attestations += 1;
                    }
                    ProviderEvent::Finished(1, status) => finished.push(status),
                    ProviderEvent::Failed(error) => failures.push(error),
                    ProviderEvent::Event(_, _, _) if failure.is_some() => {
                        panic!("{kind}: published after failed verification")
                    }
                    _ => {}
                }
            }
            let verified = matches!(kind, "success" | "failed_result" | "missing_result");
            assert_eq!(
                attestations,
                usize::from(verified && !initially_attested),
                "{kind}"
            );
            let expected_status = match kind {
                "success" => vec!["completed"],
                "failed_result" => vec!["failed"],
                _ => vec![],
            };
            assert_eq!(finished, expected_status, "{kind}");
            assert_eq!(failures, failure.into_iter().collect::<Vec<_>>(), "{kind}");
            if kind == "writer_timeout" {
                tokio::time::resume();
            }
        }
    }
}

#[tokio::test]
async fn session_turn_usage_preserves_legacy_usage_before_writer_verification() {
    for failed in [false, true] {
        let mut settings = settings();
        settings.configured = None;
        let store = Store::new(Provider::Claude, None);
        let (events, mut received) = ProviderEvents::for_test();
        let (input, _peer) = input_pipe();
        let mut connection = Connection::new(
            &settings, &events, &store, false, input,
            Box::new(std::io::Cursor::new(Vec::<u8>::new())),
        );
        connection.native_id = Some(ID.into());
        connection.ready = true;
        connection.turn = Some(Turn {
            id: 1,
            prompt_id: "prompt-1".into(),
            interrupt: None,
            interrupt_ack: false,
            outcome: None,
            pending_usage: None,
            initialized: false,
            refused: false,
            answered: false,
            slash: false,
            compaction: Default::default(),
            requested: None,
        });
        let release = pending_verification(&mut connection);
        let usage = json!({"input_tokens":11, "cache_read_input_tokens":9, "output_tokens":2});
        connection.receive(json!({
            "type":"result", "session_id":ID, "uuid":"result", "user_message_uuid":"prompt-1",
            "subtype":if failed { "error_during_execution" } else { "success" },
            "is_error":failed, "usage":usage,
        }), false).await.unwrap();
        assert!(matches!(received.try_recv(), Ok(ProviderEvent::Event(1, kind, data))
            if kind == "usage" && data == json!({"usage":usage})));
        if failed {
            assert!(matches!(received.try_recv(), Ok(ProviderEvent::Finished(1, "failed"))));
        }
        let failure = Failure::new("unsupported_setting", "Writer verification failed.");
        release.send(Err(failure.into())).unwrap();
        let error = checked(connection.verification.as_mut()).await.unwrap_err();
        connection.verification = None;
        connection.fail(error).await.unwrap();
        assert!(matches!(received.try_recv(), Ok(ProviderEvent::Failed(_))));
    }
}

/// Hold `held` main requests behind a writer verification, then end the session
/// by `failure` and return the IDs of the frames the CLI got.
#[cfg(not(windows))]
async fn refused_after(
    held: usize,
    failure: impl AsyncFnOnce(&mut Connection<'_>) -> Failure,
) -> Vec<String> {
    let mut settings = settings();
    settings.configured = None;
    settings.child_requests = ChildRequests::Detached;
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let (input, peer) = input_pipe();
    let mut connection = Connection::new(
        &settings,
        &events,
        &store,
        false,
        input,
        Box::new(std::io::Cursor::new(Vec::<u8>::new())),
    );
    connection.native_id = Some(ID.into());
    connection.ready = true;
    connection.attested = true;
    connection.turn = Some(Turn {
        id: 1,
        prompt_id: "prompt-1".into(),
        interrupt: None,
        interrupt_ack: false,
        outcome: None,
        pending_usage: None,
        initialized: false,
        refused: false,
        answered: false,
        slash: false,
        compaction: Default::default(),
        requested: None,
    });
    events.ledger(|ledger| ledger.verifying());
    let _release = pending_verification(&mut connection);
    for number in 0..held {
        let frame = json!({
            "type": "control_request", "request_id": format!("q-{number}"),
            "request": {"subtype": "can_use_tool", "tool_name": "Bash",
                        "input": {"command": "true"}, "tool_use_id": format!("toolu-{number}")},
        });
        // The one over the limit is the failure the caller expects.
        if connection.receive(frame, false).await.is_err() {
            assert_eq!(number + 1, held);
        }
    }
    let failure = failure(&mut connection).await;
    assert_eq!(failure.code, "protocol_error");
    connection.fail(failure.into()).await.unwrap();
    while received.try_recv().is_ok() {}
    let read = async {
        let mut lines = BufReader::new(peer).lines();
        let mut answered = vec![];
        while let Some(line) = lines.next_line().await.unwrap() {
            let frame: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(frame["response"]["response"]["behavior"], "deny", "{frame}");
            answered.push(frame["response"]["request_id"].as_str().unwrap().to_owned());
        }
        answered
    };
    // Finishing drops the pipe, which ends the read.
    let (written, mut answered) = tokio::join!(connection.writer.finish(), read);
    written.unwrap();
    answered.sort();
    answered
}

#[cfg(not(windows))]
fn ids(count: usize) -> Vec<String> {
    let mut ids: Vec<_> = (0..count).map(|number| format!("q-{number}")).collect();
    ids.sort();
    ids
}

#[cfg(not(windows))]
#[tokio::test]
async fn a_request_limit_failure_refuses_every_request_that_waits() {
    let held = CONTROL_QUEUE + 1;
    let answered = refused_after(held, async |_| {
        Failure::new("protocol_error", "Too many approval requests.")
    })
    .await;
    assert_eq!(answered, ids(held));
}

#[cfg(not(windows))]
#[tokio::test]
async fn a_failed_publication_refuses_the_requests_without_a_card() {
    // The test events hold four live cards: the fifth cannot be published.
    let answered = refused_after(10, async |connection| {
        connection.events.ledger(|ledger| ledger.verified());
        connection.verification = None;
        let error = connection.sweep().await.unwrap_err();
        error.into_failure()
    })
    .await;
    // The driver answers the four cards.
    assert_eq!(answered, ids(10)[4..]);
}

#[cfg(not(windows))]
#[tokio::test]
async fn a_refusal_that_cannot_be_queued_leaves_its_request_to_be_refused() {
    let mut settings = settings();
    settings.configured = None;
    settings.child_requests = ChildRequests::Detached;
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    let (input, _peer) = input_pipe();
    let mut connection = Connection::new(
        &settings,
        &events,
        &store,
        false,
        input,
        Box::new(std::io::Cursor::new(Vec::<u8>::new())),
    );
    connection.turn = Some(Turn {
        id: 1,
        prompt_id: "prompt-1".into(),
        interrupt: None,
        interrupt_ack: false,
        outcome: None,
        pending_usage: None,
        initialized: false,
        refused: false,
        answered: false,
        slash: false,
        compaction: Default::default(),
        requested: None,
    });
    events.ledger(|ledger| ledger.verifying());
    let _release = pending_verification(&mut connection);
    let frame = json!({
        "type": "control_request", "request_id": "q",
        "request": {"subtype": "can_use_tool", "tool_name": "Bash",
                    "input": {"command": "true"}, "tool_use_id": "toolu"},
    });
    connection.receive(frame, false).await.unwrap();
    // The writer task has not run, so the queue fills.
    while connection.send(json!({"type": "filler"})).is_ok() {}
    events.ledger(|ledger| ledger.refuse_unshown());
    connection.sweep().await.unwrap_err();
    assert_eq!(connection.asked.len(), 1);
}

#[tokio::test]
async fn a_reset_whose_refusals_cannot_be_queued_fails_the_session() {
    let mut settings = settings();
    settings.configured = None;
    let root = crate::system::platform::TemporaryDirectory::for_test();
    let path = crate::system::platform::resolve(root.path()).unwrap();
    let store = Store::new(Provider::Claude, Some(path.clone())).with_fixture_namespace(path);
    let (events, _received) = ProviderEvents::for_test_with_store(store.clone());
    let (input, _unread) = input_pipe();
    let (_stdout, output) = tokio::io::duplex(64);
    let mut connection = Connection::new(&settings, &events, &store, false, input, Box::new(output));
    // Frames larger than the pipe, so that the writer cannot drain the queue.
    let filler = json!({"type":"keep_alive", "pad":"x".repeat(10_000)});
    while connection.send(filler.clone()).is_ok() {}
    // The writer takes one and blocks on the full pipe.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    while connection.send(filler.clone()).is_ok() {}
    connection.asked.insert(1, json!({"request_id":"held"}));
    assert!(connection.revoke_old_session(ID).await.is_err());
}

#[tokio::test]
async fn a_failed_clean_up_does_not_replace_the_first_error() {
    let settings = settings();
    let store = Store::new(Provider::Claude, None);
    let (events, mut received) = ProviderEvents::for_test();
    let (input, _peer) = input_pipe();
    let mut connection = Connection::new(
        &settings,
        &events,
        &store,
        false,
        input,
        Box::new(std::io::Cursor::new(Vec::<u8>::new())),
    );
    connection.turn = Some(Turn {
        id: 1,
        prompt_id: "prompt-1".into(),
        interrupt: None,
        interrupt_ack: false,
        outcome: None,
        pending_usage: None,
        initialized: false,
        refused: false,
        answered: false,
        slash: false,
        compaction: Default::default(),
        requested: None,
    });
    // Nothing can be written any more, so the stop of the clean-up fails.
    connection.writer.finish().await.unwrap();
    let first = Failure::new("protocol_error", "Synthetic.");
    let error = connection.fail(first.clone().into()).await.unwrap_err();
    assert_eq!(error.into_failure(), first);
    assert!(matches!(received.try_recv(), Ok(ProviderEvent::Failed(error)) if error == first));
}

/// The clean-up waits for room to report a withdrawn rename. The grants have
/// to be gone by then.
#[tokio::test]
async fn a_failure_ends_the_grants_before_anything_is_awaited() {
    let mut settings = settings();
    settings.configured = None;
    let store = Store::new(Provider::Claude, None);
    let (events, _received) = ProviderEvents::for_test();
    events.ledger(|ledger| ledger.turn_opened(1));
    let (input, _peer) = input_pipe();
    let mut connection = Connection::new(
        &settings,
        &events,
        &store,
        false,
        input,
        Box::new(std::io::Cursor::new(Vec::<u8>::new())),
    );
    connection.rename_builtin = true;
    connection.queue_input(Input::Rename("Synthetic".into()), "test", "test");
    connection.dispatch_prompt().await.unwrap();
    // The writer drops the prompt of a failed attestation unwritten.
    connection.prompt_gate.attest(transport::Attestation::Failed, None);
    let write = connection.prompt.as_mut().and_then(|prompt| prompt.write.as_mut()).unwrap();
    assert!(!std::future::poll_fn(|cx| write.receipt.started(cx)).await);
    connection.rename_builtin = false;
    let short = std::time::Duration::from_millis(50);
    while tokio::time::timeout(short, events.send(ProviderEvent::AgentsChanged)).await.is_ok() {}
    assert!(!events.grants_stopped(1));
    let failing = connection.fail(Failure::timeout().into());
    tokio::time::timeout(short, failing).await.unwrap_err();
    assert!(events.grants_stopped(1));
}

/// A CLI that takes the stop of a close and exits: the next write or the end of
/// its output shows that, and both say the same.
#[tokio::test]
async fn a_cli_that_goes_at_a_stop_of_the_close_ends_its_connection_either_way() {
    // A close has begun, the stop reaches the CLI, what is seen first, and the mark.
    for (close, stop_taken, seen, ended) in [
        (true, true, "write", true),
        (true, true, "end", true),
        (true, true, "broken line", false),
        (false, true, "end", false),
        (true, false, "write", false),
        (true, false, "end", false),
    ] {
        let mut settings = settings();
        settings.configured = None;
        let store = Store::new(Provider::Claude, None);
        let (events, mut received) = ProviderEvents::for_test();
        let (input, peer) = tokio::io::duplex(8192);
        let (mut stdout, output) = tokio::io::duplex(64);
        let mut connection = Connection::new(&settings, &events, &store, false, input, Box::new(output));
        let mut peer = Some(tokio::io::BufReader::new(peer).lines());
        if close {
            events.begin_close_for_test();
        }
        if !stop_taken {
            peer = None;
        }
        connection.send(codec::control("stop", "interrupt")).unwrap();
        if let Some(peer) = &mut peer {
            // The line arrives only once the stop is written.
            assert!(peer.next_line().await.unwrap().unwrap().contains("interrupt"));
        }
        match seen {
            "write" => {
                drop(peer);
                let _ = connection.send(codec::control("late", "interrupt"));
            }
            "end" => drop(stdout),
            _ => {
                stdout.write_all(b"{").await.unwrap();
                drop(stdout);
            }
        }
        let error = connection.read().await.unwrap_err();
        events.send(ProviderEvent::Failed(error.into_failure())).await.unwrap();
        assert!(
            matches!(received.try_recv(), Ok(ProviderEvent::Failed(error)) if error.connection_ended() == ended),
            "{close} {stop_taken} {seen}",
        );
    }
}

#[tokio::test]
async fn a_configured_run_follows_no_reset() {
    let settings = settings();
    let (events, _received) = ProviderEvents::for_test();
    let store = Store::new(Provider::Claude, None);
    let (input, _peer) = input_pipe();
    let (_stdout, output) = tokio::io::duplex(64);
    let mut connection = Connection::new(&settings, &events, &store, false, input, Box::new(output));
    connection.native_id = Some(ID.into());
    connection.turn = Some(Turn {
        id: 1,
        prompt_id: "prompt-1".into(),
        interrupt: None,
        interrupt_ack: false,
        outcome: None,
        pending_usage: None,
        initialized: false,
        refused: false,
        answered: false,
        slash: false,
        compaction: Default::default(),
        requested: None,
    });
    let mut reset = json!({"type":"conversation_reset", "trigger":"clear", "session_id":ID,
        "user_message_uuid":"prompt-1"});
    assert!(!connection.observe_clear(&mut reset, false).await.unwrap());
    assert_eq!(connection.native_id.as_deref(), Some(ID));
    assert!(!connection.cleared.awaits_init());
}
