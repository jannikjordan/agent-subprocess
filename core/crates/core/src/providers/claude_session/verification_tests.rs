//! The writer verdict is held explicitly so event ordering needs no timing assumptions.

use super::*;
use crate::user_cli::screen::Screen;
use tokio::sync::oneshot;

const ID: &str = "00000000-0000-4000-8000-000000000c1a";

fn settings() -> Settings {
    let environment = crate::platform::Environment::default();
    Settings {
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
        let directory = crate::platform::TemporaryDirectory::for_test();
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
                crate::evidence::schema_fake_cli().into(),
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
            spec,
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
    for kind in ["success", "writer_failure", "missing_result"] {
        let settings = settings();
        let store = Store::new(Provider::Claude, None);
        let (events, mut received) = ProviderEvents::for_test();
        let (input, _peer) = input_pipe();
        let assistant = json!({"type":"assistant","session_id":ID,
            "message":{"model":"claude-managed-model","content":[{"type":"text","text":"Answer"}]}});
        let terminal = json!({"type":"result","session_id":ID,"subtype":"success",
            "is_error":false,"uuid":"result"});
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
        connection.attested = true;
        connection.turn = Some(Turn {
            id: 1,
            prompt_id: "prompt-1".into(),
            interrupt: None,
            interrupt_ack: false,
            outcome: None,
        });
        connection.configured_turn.prompt = Some("prompt-1".into());
        let release = pending_verification(&mut connection);
        let (_control, mut controls) = mpsc::channel(1);
        let mut drive = Box::pin(connection.drive(&mut controls));
        // Every stdout frame and EOF is already readable. Poll the driver until
        // it must wait for the verdict, with no scheduler or subprocess timing.
        tokio::select! {
            biased;
            result = &mut drive => panic!("{kind}: exited before writer verdict: {}", result.is_ok()),
            () = std::future::ready(()) => {},
        }
        assert!(
            received.try_recv().is_err(),
            "published before writer verdict"
        );
        let failure = Failure::new("unsupported_setting", "Writer verification failed.");
        release
            .send(if kind == "writer_failure" {
                Err(failure.clone().into())
            } else {
                Ok(())
            })
            .unwrap();
        let result = tokio::time::timeout(CONTROL_TIMEOUT, drive).await.unwrap();
        if kind == "success" {
            assert!(
                matches!(result, Ok(Next::Close)),
                "{:?}",
                result.as_ref().err()
            );
        } else {
            assert!(result.is_err(), "{kind}");
        }
        let mut attested = false;
        let mut finished = false;
        let mut failed = false;
        while let Ok(event) = received.try_recv() {
            match event {
                ProviderEvent::Attested(_, _) => attested = true,
                ProviderEvent::Finished(1, "completed") => finished = true,
                ProviderEvent::Failed(error) => {
                    assert_eq!(error, failure);
                    failed = true;
                }
                ProviderEvent::Event(_, _, _) if kind == "writer_failure" => {
                    panic!("published after failed verification")
                }
                _ => {}
            }
        }
        assert!(
            !attested,
            "an already attested connection needs no new claim"
        );
        assert_eq!(finished, kind == "success");
        assert_eq!(failed, kind == "writer_failure");
    }
}
