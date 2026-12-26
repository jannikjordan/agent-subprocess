use super::*;
use tokio::io::{BufReader, DuplexStream, duplex, split};
use tokio::time::{advance, timeout};

const TEST_TIMEOUT: Duration = Duration::from_secs(3);

impl Input for tokio::io::WriteHalf<DuplexStream> {}
impl Input for BlockedPipe<DuplexStream> {}

fn outgoing(capacity: usize) -> (Writer, BufReader<DuplexStream>) {
    let (output, peer) = duplex(capacity);
    (Writer::new(output), BufReader::new(peer))
}

async fn frames(peer: &mut BufReader<DuplexStream>, count: usize) -> Vec<Value> {
    timeout(TEST_TIMEOUT, async {
        let mut frames = Vec::new();
        for _ in 0..count {
            let mut line = Vec::new();
            assert!(peer.read_until(b'\n', &mut line).await.unwrap() > 0);
            assert_eq!(line.last(), Some(&b'\n'));
            frames.push(serde_json::from_slice(&line).unwrap());
        }
        frames
    })
    .await
    .expect("timed out waiting for outbound RPC frames")
}

fn deadline() -> Instant {
    Instant::now() + TEST_TIMEOUT
}

const INITIALIZE_RESULT: &str = r#"{"id":1,"result":{"userAgent":"fake","codexHome":"/scratch/codex","platformFamily":"unix","platformOs":"linux"}}"#;

#[tokio::test]
async fn initialize_waits_for_matching_reply_and_negotiates_only_stable_rpc() {
    let input = format!(
        "{{\"method\":\"remoteControl/status/changed\",\"params\":{{\"status\":\"disabled\"}}}}\n{INITIALIZE_RESULT}\n"
    );
    let (writer, mut peer) = outgoing(4096);
    let mut observed = Vec::new();
    let (_, _writer, result) = initialize(
        Reader::new(input.as_bytes()),
        writer,
        deadline(),
        false,
        |event| observed.push(event),
    )
    .await
    .unwrap();
    assert_eq!(result.codex_home, "/scratch/codex");
    assert_eq!(result.user_agent, "fake");
    assert_eq!(result.platform_family, "unix");
    assert_eq!(result.platform_os, "linux");
    assert!(
        matches!(observed.as_slice(), [Received::Message(Message::Notification { method, .. })] if method == "remoteControl/status/changed")
    );

    assert_eq!(
        frames(&mut peer, 2).await,
        [
            json!({"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "agent_subprocess", "version": env!("CARGO_PKG_VERSION")}}}),
            json!({"method": "initialized"}),
        ]
    );
}

#[tokio::test]
async fn bad_or_missing_initialize_response_never_sends_initialized() {
    for input in [
        INITIALIZE_RESULT.replacen("\"id\":1", "\"id\":2", 1) + "\n",
        INITIALIZE_RESULT.replacen("\"id\":1", "\"id\":\"1\"", 1) + "\n",
        "{\"id\":1,\"result\":{}}\n".into(),
        "{\"id\":1,\"error\":{\"code\":-32603,\"message\":\"internal error\"}}\n".into(),
        String::new(),
    ] {
        let (client, peer) = duplex(4096);
        let (input_pipe, output_pipe) = split(client);
        let mut peer = BufReader::new(peer);
        let (result, ()) = tokio::join!(
            initialize(
                Reader::new(BufReader::new(input_pipe)),
                Writer::new(output_pipe),
                deadline(),
                false,
                |_| {}
            ),
            async {
                assert_eq!(frames(&mut peer, 1).await[0]["method"], "initialize");
                peer.write_all(input.as_bytes()).await.unwrap();
                peer.shutdown().await.unwrap();
                let mut later = Vec::new();
                assert_eq!(
                    timeout(TEST_TIMEOUT, peer.read_to_end(&mut later))
                        .await
                        .unwrap()
                        .unwrap(),
                    0
                );
            }
        );
        assert!(result.is_err());
    }
}

#[tokio::test]
async fn dispatch_preserves_rpc_kinds_and_ids_with_interleaved_messages() {
    let input = b"{\"id\":\"1\",\"method\":\"item/tool/requestUserInput\",\"params\":{\"questions\":[]},\"trace\":{}}\n\
                  {\"method\":\"serverRequest/resolved\",\"params\":{\"requestId\":\"1\"}}\n\
                  {\"id\":2,\"error\":{\"code\":-32600,\"message\":\"refused\",\"data\":{\"retry\":false}}}\n\
                  {\"id\":1,\"result\":null}\n";
    let mut reader = Reader::new(input.as_slice());
    let (mut writer, mut peer) = outgoing(4096);
    let first = writer
        .request("config/read", json!({"cwd": "/work"}))
        .unwrap();
    let second = writer
        .request("thread/resume", json!({"threadId": "thread"}))
        .unwrap();
    assert_eq!(first, RequestId::Number(1));
    assert_eq!(second, RequestId::Number(2));

    let handler = ["item/tool/requestUserInput"];
    let event = receive(&mut reader, &mut writer, &handler).await.unwrap();
    let Some(Received::Message(Message::Request {
        id, method, params, ..
    })) = event
    else {
        panic!("expected server request");
    };
    assert_eq!(id, RequestId::Text("1".into()));
    assert_eq!(method, handler[0]);
    assert_eq!(params, Some(json!({"questions": []})));
    writer.respond(&id, json!({"answers": {}})).unwrap();

    let Some(Message::Notification { method, params }) = reader.next().await.unwrap() else {
        panic!("expected notification");
    };
    assert_eq!(method, "serverRequest/resolved");
    assert_eq!(params, Some(json!({"requestId": "1"})));
    let Some(Message::Error { id, error }) = reader.next().await.unwrap() else {
        panic!("expected RPC error");
    };
    assert_eq!(id, second);
    assert_eq!(error.code, -32600);
    assert_eq!(error.message, "refused");
    assert_eq!(error.data, Some(json!({"retry": false})));
    assert!(
        matches!(reader.next().await.unwrap(), Some(Message::Response { id, result: Value::Null }) if id == first)
    );
    assert!(reader.next().await.unwrap().is_none());

    assert_eq!(
        frames(&mut peer, 3).await,
        [
            json!({"id": 1, "method": "config/read", "params": {"cwd": "/work"}}),
            json!({"id": 2, "method": "thread/resume", "params": {"threadId": "thread"}}),
            json!({"id": "1", "result": {"answers": {}}}),
        ]
    );
}

#[tokio::test]
async fn unknown_requests_get_method_not_found_with_original_ids() {
    let input =
        b"{\"method\":\"attestation/generate\",\"id\":-2,\"extension\":{\"marker\":true}}\n\
                  {\"method\":\"account/chatgptAuthTokens/refresh\",\"id\":\"refresh\"}\n\
                  {\"method\":\"future/notification\"}\n";
    let mut reader = Reader::new(input.as_slice());
    let (mut writer, mut peer) = outgoing(4096);
    for (name, id) in [
        ("attestation/generate", json!(-2)),
        ("account/chatgptAuthTokens/refresh", json!("refresh")),
    ] {
        assert!(matches!(
            receive(&mut reader, &mut writer, &[]).await.unwrap(),
            Some(Received::UnsupportedRequest { method }) if method == name
        ));
        assert_eq!(
            frames(&mut peer, 1).await.pop().unwrap(),
            json!({
                "id": id, "error": {"code": -32601, "message": "Method not found"}
            })
        );
    }
    assert!(matches!(
        receive(&mut reader, &mut writer, &[]).await.unwrap(),
        Some(Received::Message(Message::Notification { .. }))
    ));
    assert!(reader.next().await.unwrap().is_none());
}

#[tokio::test]
async fn malformed_or_ambiguous_envelopes_are_refused() {
    for line in [
        b"not-json\n".as_slice(),
        b"[]\n",
        b"{\"jsonrpc\":\"2.0\",\"method\":\"test\"}\n",
        b"{\"method\":\"test\",\"emittedAtMs\":1,\"emittedAtMs\":2}\n",
        b"{\"method\":\"test\",\"emittedAtMs\":1,\"result\":{}}\n",
        b"{\"id\":1,\"result\":{},\"emittedAtMs\":1}\n",
        b"{\"id\":null,\"method\":\"test\"}\n",
        b"{\"id\":9223372036854775808,\"result\":{}}\n",
        b"{\"id\":1,\"id\":2,\"result\":{}}\n",
        b"{\"id\":1,\"result\":{},\"error\":{\"code\":1,\"message\":\"ambiguous\"}}\n",
        b"{\"id\":1,\"method\":\"ambiguous\",\"result\":{}}\n",
        b"{\"id\":1,\"method\":\"ambiguous\",\"error\":{}}\n",
        b"{\"id\":1,\"method\":\"ambiguous\",\"extension\":true,\"extension\":false}\n",
        b"{\"id\":1,\"error\":{\"code\":1}}\n",
        b"{\"id\":1,\"error\":{\"code\":1,\"code\":2,\"message\":\"ambiguous\"}}\n",
    ] {
        assert!(matches!(
            Reader::new(line).next().await,
            Err(ReadError::InvalidMessage)
        ));
    }
}

#[tokio::test]
async fn line_limit_accepts_boundary_and_stops_before_reading_excess() {
    let message = br#"{"method":"bounded"}"#;
    let mut input = message.to_vec();
    input.resize(MAX_LINE_BYTES - 1, b' ');
    input.push(b'\n');
    input.extend_from_slice(message);
    input.resize(2 * MAX_LINE_BYTES + 32, b' ');
    let mut reader = Reader::new(input.as_slice());
    assert!(matches!(
        reader.next().await.unwrap(),
        Some(Message::Notification { .. })
    ));
    assert!(matches!(reader.next().await, Err(ReadError::LineTooLong)));
    assert_eq!(reader.input.len(), 32);

    let mut reader = Reader::new(message.as_slice());
    assert!(matches!(
        reader.next().await,
        Err(ReadError::UnterminatedLine)
    ));
}

#[tokio::test]
async fn cancelled_read_preserves_partial_frame_for_the_next_poll() {
    let (mut fake, output) = tokio::io::duplex(128);
    let mut reader = Reader::new(BufReader::new(output));
    fake.write_all(b"{\"method\":").await.unwrap();
    tokio::select! {
        biased;
        _ = reader.next() => panic!("a partial line ended the read"),
        _ = std::future::ready(()) => {}
    }
    fake.write_all(b"\"ready\"}\n").await.unwrap();
    assert!(
        matches!(reader.next().await.unwrap(), Some(Message::Notification { method, .. }) if method == "ready")
    );
}

#[tokio::test(start_paused = true)]
async fn initialize_times_out_with_a_silent_peer() {
    let (mut silent_peer, input) = duplex(128);
    let (writer, mut peer) = outgoing(4096);
    let (result, ()) = tokio::join!(
        initialize(
            Reader::new(BufReader::new(input)),
            writer,
            Instant::now() + Duration::from_millis(100),
            false,
            |_| {},
        ),
        async {
            assert_eq!(frames(&mut peer, 1).await[0]["method"], "initialize");
        }
    );
    assert!(matches!(result, Err(ExchangeError::Timeout)));
    let mut later = Vec::new();
    assert_eq!(
        timeout(TEST_TIMEOUT, peer.read_to_end(&mut later))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(silent_peer.write_all(b"{}\n").await.is_err());
}

#[tokio::test(start_paused = true)]
async fn initialize_timeout_closes_both_pipes_after_a_partial_write() {
    let (mut silent_peer, input) = duplex(128);
    let (writer, mut peer) = outgoing(8);
    let result = timeout(
        TEST_TIMEOUT,
        initialize(
            Reader::new(BufReader::new(input)),
            writer,
            Instant::now() + Duration::from_millis(100),
            false,
            |_| {},
        ),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(ExchangeError::Timeout)));
    let mut partial = Vec::new();
    timeout(TEST_TIMEOUT, peer.read_to_end(&mut partial))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(partial.len(), 8);
    assert!(!partial.ends_with(b"\n"));
    assert!(silent_peer.write_all(b"{}\n").await.is_err());
}

#[tokio::test(start_paused = true)]
async fn initialize_times_out_if_the_final_notification_cannot_flush() {
    let (writer, mut peer) = outgoing(8);
    let (mut fake_stdout, stdout) = duplex(256);
    let (result, ()) = tokio::join!(
        initialize(
            Reader::new(BufReader::new(stdout)),
            writer,
            Instant::now() + Duration::from_millis(100),
            false,
            |_| {},
        ),
        async {
            assert_eq!(frames(&mut peer, 1).await[0]["method"], "initialize");
            fake_stdout
                .write_all(INITIALIZE_RESULT.as_bytes())
                .await
                .unwrap();
            fake_stdout.write_all(b"\n").await.unwrap();
        },
    );
    assert!(matches!(result, Err(ExchangeError::Timeout)));
    let mut partial = Vec::new();
    timeout(TEST_TIMEOUT, peer.read_to_end(&mut partial))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(partial.len(), 8);
}

#[tokio::test]
async fn initialize_dispatches_stdout_before_finishing_a_blocked_flush() {
    let (writer, mut peer) = outgoing(8);
    let (mut fake_stdout, stdout) = duplex(16);
    let (notification_seen, wait_for_notification) = oneshot::channel();
    let mut notification_seen = Some(notification_seen);
    let mut observed = Vec::new();
    let (handshake, replies) = tokio::join!(
        initialize(
            Reader::new(BufReader::new(stdout)),
            writer,
            deadline(),
            false,
            |event| match event {
                Received::UnsupportedRequest { method } => observed.push(method),
                Received::Message(Message::Notification { method, .. }) => {
                    observed.push(method);
                    notification_seen.take().unwrap().send(()).unwrap();
                }
                _ => panic!("unexpected handshake event"),
            },
        ),
        async {
            assert_eq!(frames(&mut peer, 1).await[0]["method"], "initialize");
            fake_stdout
                .write_all(b"{\"id\":\"blocked\",\"method\":\"future/request\"}\n")
                .await?;
            fake_stdout.write_all(INITIALIZE_RESULT.as_bytes()).await?;
            fake_stdout.write_all(b"\n").await?;
            fake_stdout
                .write_all(b"{\"method\":\"ready\",\"params\":{\"state\":\"pending reply\"}}\n")
                .await?;
            timeout(TEST_TIMEOUT, wait_for_notification)
                .await
                .expect("notification blocked while the initialized flush was pending")
                .expect("startup dropped its notification callback");
            Ok::<_, io::Error>(frames(&mut peer, 2).await)
        },
    );
    let (_, _writer, _) = handshake.unwrap();
    assert_eq!(observed, ["future/request", "ready"]);
    assert_eq!(
        replies.unwrap(),
        [
            json!({"id": "blocked", "error": {"code": -32601, "message": "Method not found"}}),
            json!({"method": "initialized"}),
        ]
    );
}

#[tokio::test]
async fn reads_progress_while_a_method_not_found_reply_is_blocked() {
    let (mut fake_stdout, stdout) = duplex(128);
    let mut reader = Reader::new(BufReader::new(stdout));
    let (mut writer, mut peer) = outgoing(1);
    fake_stdout
        .write_all(b"{\"id\":\"unknown\",\"method\":\"future/request\"}\n")
        .await
        .unwrap();
    assert!(matches!(
        timeout(TEST_TIMEOUT, receive(&mut reader, &mut writer, &[])).await.unwrap().unwrap(),
        Some(Received::UnsupportedRequest { method }) if method == "future/request",
    ));
    tokio::task::yield_now().await;
    fake_stdout
        .write_all(b"{\"method\":\"ready\"}\n")
        .await
        .unwrap();
    assert!(matches!(
        timeout(TEST_TIMEOUT, receive(&mut reader, &mut writer, &[])).await.unwrap().unwrap(),
        Some(Received::Message(Message::Notification { method, .. })) if method == "ready",
    ));
    assert_eq!(frames(&mut peer, 1).await[0]["error"]["code"], -32601);
}

struct BlockedPipe<W> {
    pipe: W,
    blocked: Option<oneshot::Sender<()>>,
    #[cfg(windows)]
    watch: fn(&[u8]) -> bool,
    #[cfg(windows)]
    hold_completion: bool,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for BlockedPipe<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        #[cfg(windows)]
        let hold = self.hold_completion && bytes.is_empty();
        #[cfg(unix)]
        let hold = false;
        let result = if hold {
            Poll::Pending
        } else {
            Pin::new(&mut self.pipe).poll_write(cx, bytes)
        };
        #[cfg(windows)]
        let watched = (self.watch)(bytes);
        #[cfg(unix)]
        let watched = true;
        if watched
            && result.is_pending()
            && let Some(blocked) = self.blocked.take()
        {
            let _ = blocked.send(());
        }
        result
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

async fn queue_file_approval(
    writer: &Writer,
    id: RequestId,
    deadline: Option<Instant>,
) -> (
    Arc<ProviderEvents>,
    mpsc::Receiver<crate::session::ProviderEvent>,
    u64,
) {
    use crate::providers::codex_app_server::approvals::Kind;
    use crate::session::ProviderEvent;

    let (events, mut rx) = ProviderEvents::for_test();
    events
        .send(ProviderEvent::Approval(approval::Request {
            evidence: None,
            key: approval::Key {
                instance: 0,
                generation: 1,
                turn: 1,
                request: "native".into(),
                item: None,
                owner: None,
                ticket: None,
            },
            preview: json!({"kind":"file_change","preview_complete":true,"decisions":["accept","decline"],
                "action":{"changes":[{"path":"notes","kind":"update","diff":"patch"}],"grant_root":null}}),
            credit: None,
        }))
        .await
        .unwrap();
    let Some(ProviderEvent::Approval(request)) = rx.recv().await else {
        panic!("expected a live approval");
    };
    let instance = request.key.instance;
    writer
        .approval(
            Arc::clone(&events),
            approval::Dispatch {
                reply: approval::Reply {
                    key: request.key,
                    decision: "accept".into(),
                    fields: Default::default(),
                    credit: request.credit,
                },
                reason: "answered",
                deadline,
            },
            Some(Pending {
                thread: None,
                id,
                kind: Kind::File,
                item: "item-1".into(),
            }),
        )
        .unwrap();
    (events, rx, instance)
}

#[tokio::test(start_paused = true)]
async fn blocked_approval_write_closes_a_partial_frame_on_expiry_or_withdrawal() {
    use crate::session::ProviderEvent;

    for expires in [true, false] {
        let (pipe, mut peer) = duplex(1);
        let (blocked, wait_for_blocked) = oneshot::channel();
        let mut writer = Writer::new(BlockedPipe {
            pipe,
            blocked: Some(blocked),
            #[cfg(windows)]
            watch: |_| true,
            #[cfg(windows)]
            hold_completion: false,
        });
        let until = expires.then(|| Instant::now() + TEST_TIMEOUT * 2);
        let (events, mut rx, instance) =
            queue_file_approval(&writer, RequestId::Number(1), until).await;
        timeout(TEST_TIMEOUT, wait_for_blocked)
            .await
            .unwrap()
            .unwrap();

        if expires {
            advance(TEST_TIMEOUT * 2).await;
        } else {
            assert_eq!(
                events
                    .withdraw_requests(1, |id| id == "native")
                    .await
                    .unwrap(),
                ["native"]
            );
            assert!(matches!(rx.recv().await, Some(ProviderEvent::Withdraw(_))));
        }
        // The peer supplies no pipe readiness. Only the invalidation or timer
        // can wake the writer and abandon the partial RPC frame.
        assert_eq!(
            timeout(TEST_TIMEOUT, writer.failure())
                .await
                .unwrap()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        let Some(ProviderEvent::ApprovalDispatched(id, outcome)) = rx.try_recv().ok() else {
            panic!("expected an approval dispatch receipt");
        };
        assert_eq!(id, instance);
        assert!(if expires {
            matches!(outcome, approval::Outcome::Unwritable("timed_out"))
        } else {
            matches!(outcome, approval::Outcome::Gone)
        });
        let mut partial = Vec::new();
        timeout(TEST_TIMEOUT, peer.read_to_end(&mut partial))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(partial, b"{");
    }
}

#[cfg(windows)]
impl Input for BlockedPipe<crate::system::process::ChildInput> {
    const OVERLAPPED: bool = true;

    fn poll_write_completion(&mut self, cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self).poll_write(cx, &[]).map_ok(drop)
    }

    fn cancel_write(&mut self) {
        self.pipe.cancel_write();
        self.hold_completion = false;
    }

    fn abandon_write(&self) {
        self.pipe.abandon_write();
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_revokes_turn_start_on_a_quota_full_pipe() {
    use std::io::Read;
    for completed in [false, true] {
        let (pipe, mut peer, quota) = crate::system::process::stdin_pipe_for_test().unwrap();
        let (blocked, pending) = oneshot::channel();
        let mut writer = Writer::new(BlockedPipe {
            pipe,
            blocked: Some(blocked),
            watch: <[u8]>::is_empty,
            hold_completion: completed,
        });
        let (events, _) = ProviderEvents::for_test();
        let empty = encode(request_frame(1, "turn/start", json!(""))).unwrap();
        let padding = if completed {
            0
        } else {
            quota + 2 - empty.len()
        };
        let (_, revoked) = writer
            .turn_start(json!("p".repeat(padding)), Arc::clone(&events), 1)
            .unwrap();
        timeout(TEST_TIMEOUT, pending).await.unwrap().unwrap();
        if completed {
            // Prove kernel completion before the writer can observe it.
            let mut committed = vec![0; empty.len() - 1];
            peer.read_exact(&mut committed).unwrap();
            assert_eq!(committed, empty[..empty.len() - 1]);
        }
        // The full-pipe case leaves the peer unread through revocation.
        events.stop_grants(u64::MAX);
        if timeout(TEST_TIMEOUT, revoked).await.unwrap().is_ok() {
            assert!(!completed, "a completed write must retain its turn");
            assert_eq!(
                timeout(TEST_TIMEOUT, writer.failure())
                    .await
                    .unwrap()
                    .kind(),
                io::ErrorKind::BrokenPipe
            );
            let mut bytes = Vec::new();
            let _ = peer.read_to_end(&mut bytes);
            assert!(serde_json::from_slice::<Value>(&bytes).is_err());
        } else {
            let mut rest = vec![0; if completed { 1 } else { empty.len() + padding }];
            peer.read_exact(&mut rest).unwrap();
            assert_eq!(rest.last(), Some(&b'\n'));
            if !completed {
                assert_eq!(
                    serde_json::from_slice::<Value>(&rest).unwrap()["method"],
                    "turn/start"
                );
            }
        }
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_cancels_pending_approval_and_disconnects_partial_frame() {
    use crate::session::{ProviderEvent, Replacement};
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED};
    use windows_sys::Win32::System::Pipes::{PIPE_NOWAIT, SetNamedPipeHandleState};

    for (submitted_brace, completed_brace, reuse) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (true, false, true),
        (true, true, true),
    ] {
        let (pipe, mut peer, quota) = crate::system::process::stdin_pipe_for_test().unwrap();
        // Check the peer immediately after the receipt, without letting a
        // blocking read drain the write or hide a missing disconnect.
        // SAFETY: the synchronous peer is open and PIPE_NOWAIT lives for the call.
        assert_ne!(
            unsafe {
                SetNamedPipeHandleState(
                    peer.as_raw_handle(),
                    &PIPE_NOWAIT,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );

        let (blocked, wait_for_blocked) = oneshot::channel();
        let mut writer = Writer::new(BlockedPipe {
            pipe,
            blocked: Some(blocked),
            watch: if submitted_brace {
                <[u8]>::is_empty
            } else {
                |bytes| bytes == b"}"
            },
            hold_completion: completed_brace,
        });
        // A prefix that fills the quota leaves the brace in flight. A prefix
        // twice as large is itself still pending when the reply is withdrawn.
        let empty = encode(json!({"id":"","result":{"decision":"accept"}})).unwrap();
        let padding = if completed_brace {
            0
        } else {
            quota * if submitted_brace { 1 } else { 2 } - (empty.len() - 2)
        };
        let id = RequestId::Text("p".repeat(padding));
        let until = Instant::now() + TEST_TIMEOUT * 10;
        let (events, mut rx, instance) = queue_file_approval(
            &writer,
            id.clone(),
            (submitted_brace && !reuse).then_some(until),
        )
        .await;
        timeout(TEST_TIMEOUT, wait_for_blocked)
            .await
            .unwrap()
            .unwrap();

        if completed_brace {
            // The peer proves the write reached the kernel before expiry.
            // The writer is still holding its completion observation.
            let mut committed = vec![0; empty.len() - 1];
            peer.read_exact(&mut committed).unwrap();
            assert_eq!(committed, empty[..empty.len() - 1]);
        }
        if reuse {
            let replaced = timeout(TEST_TIMEOUT, events.replace_request(1, "native"))
                .await
                .expect("reuse did not settle the submitted write");
            if completed_brace {
                assert_eq!(replaced.unwrap(), Replacement::Delivered);
            } else {
                assert_eq!(replaced.unwrap_err().code, "provider_error");
            }
        } else if submitted_brace {
            tokio::time::pause();
            advance(until.saturating_duration_since(Instant::now())).await;
            tokio::time::resume();
        } else {
            events
                .withdraw_requests(1, |id| id == "native")
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(ProviderEvent::Withdraw(_))));
        }
        let Some(ProviderEvent::ApprovalDispatched(dispatched, outcome)) =
            timeout(TEST_TIMEOUT, rx.recv()).await.unwrap()
        else {
            panic!("expected a receipt before any peer reads");
        };
        assert_eq!(dispatched, instance);
        if completed_brace {
            assert!(matches!(outcome,
                approval::Outcome::Applied("answered", decision) if decision == "accept"
            ));
            let replacement = json!({"id":id.to_json(),"result":{"decision":"decline"}});
            if reuse {
                writer.respond(&id, replacement["result"].clone()).unwrap();
            }
            writer.finish().await.unwrap();
            let mut delimiter = [0];
            peer.read_exact(&mut delimiter).unwrap();
            assert_eq!(&delimiter, b"\n");
            if reuse {
                let mut line = vec![0; encode(replacement.clone()).unwrap().len()];
                peer.read_exact(&mut line).unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&line).unwrap(), replacement);
            }
            continue;
        }
        assert!(if reuse {
            matches!(outcome, approval::Outcome::Replaced)
        } else if submitted_brace {
            matches!(outcome, approval::Outcome::Unwritable(_))
        } else {
            matches!(outcome, approval::Outcome::Gone)
        });
        match peer.read(&mut [0]) {
            Ok(0) => {}
            Err(error)
                if error.raw_os_error().is_some_and(|code| {
                    code as u32 == ERROR_PIPE_NOT_CONNECTED || code as u32 == ERROR_BROKEN_PIPE
                }) => {}
            other => panic!("stdin remained readable or open after the receipt: {other:?}"),
        }
        assert_eq!(
            timeout(TEST_TIMEOUT, writer.failure())
                .await
                .unwrap()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
