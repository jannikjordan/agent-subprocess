//! Operation-scoped revocation from the enrolled supervisor.

use crate::failure::{Failure, Result};
use crate::process::{self, Stop};
use crate::session::transport::Reader;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

fn unavailable() -> Failure {
    super::unsupported("The enrolled app tools supervisor control channel is unavailable.")
}

pub(super) struct Control {
    pub(super) cgroup: String,
    task: tokio::task::JoinHandle<()>,
    writer: tokio::task::JoinHandle<()>,
    commands: mpsc::Sender<Command>,
    fenced: watch::Receiver<Option<bool>>,
}
type Command = (&'static str, &'static str, Option<String>, oneshot::Sender<()>);

impl Drop for Control {
    fn drop(&mut self) {
        self.task.abort();
        self.writer.abort();
    }
}

impl Control {
    pub(super) fn fenced(&self) -> watch::Receiver<Option<bool>> {
        self.fenced.clone()
    }

    pub(super) async fn seal(&self, stop: &Stop, deadline: Instant) -> Result<()> {
        self.request("seal", "sealed", None, stop, deadline).await
    }

    pub(super) async fn turn(&self, opening: bool, token: &str, stop: &Stop, deadline: Instant) -> Result<()> {
        let (send, receive) = if opening { ("open_turn", "turn_opened") } else { ("seal_turn", "turn_sealed") };
        self.request(send, receive, Some(token.to_owned()), stop, deadline).await
    }

    async fn request(&self, send: &'static str, receive: &'static str, turn: Option<String>, stop: &Stop, deadline: Instant) -> Result<()> {
        let (ack, sealed) = oneshot::channel();
        process::before_stop(
            async {
                self.commands.send((send, receive, turn, ack)).await.map_err(|_| super::revoked())?;
                sealed.await.map_err(|_| super::revoked())
            },
            stop,
            deadline,
        )
        .await??;
        Ok(())
    }
}

/// The caller authenticates the transport before sending an operation identity.
pub(super) async fn attach(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    operation: &str,
    generation: &str,
    lock: (u64, u64),
    relay: bool,
    fence: watch::Sender<bool>,
    stop: &Stop,
    deadline: Instant,
) -> Result<Control> {
    let (read, mut write) = tokio::io::split(stream);
    let mut read = Reader::<_, Value>::with_limit(BufReader::new(read), 4096);
    let operation = operation.to_owned();
    let generation = generation.to_owned();
    let message = move |kind: &str| json!({"type":kind,"operation":operation,"generation":generation,"generation_lock":lock});
    let subscription = |kind| {
        let mut frame = message(kind);
        if relay {
            frame["relay"] = json!(true);
        }
        frame
    };
    let request = subscription("subscribe");
    let ready = subscription("subscribed");
    let revoke = message("revoke");
    let cgroup = process::before_stop(
        async {
            write
                .write_all(format!("{request}\n").as_bytes())
                .await
                .map_err(|_| unavailable())?;
            let Some(Value::Object(mut reply)) = read.next().await.ok().flatten() else {
                return Err(unavailable());
            };
            let Some(Value::String(cgroup)) = reply.remove("cgroup") else {
                return Err(unavailable());
            };
            if Value::Object(reply) != ready {
                return Err(unavailable());
            }
            Ok(cgroup)
        },
        stop,
        deadline,
    )
    .await??;
    let (requests, mut commands) = mpsc::channel::<Command>(1);
    type Write = (Vec<u8>, Option<oneshot::Sender<bool>>);
    let (outbound, mut writes) = mpsc::channel::<Write>(2);
    let (fenced, fenced_state) = watch::channel(None);
    let writer_fence = fence.clone();
    let writer = tokio::spawn(async move {
        while let Some((bytes, sent)) = writes.recv().await {
            let written = write.write_all(&bytes).await.is_ok();
            if let Some(sent) = sent {
                let _ = sent.send(written);
            }
            if !written {
                writer_fence.send_replace(true);
                break;
            }
        }
    });
    let task = tokio::spawn(async move {
        let mut pending: Option<(Value, oneshot::Sender<()>)> = None;
        let valid_revoke = loop {
            tokio::select! {
                biased;
                reply = read.next() => match reply.ok().flatten() {
                    Some(frame) if frame == revoke => break true,
                    Some(frame) if pending.as_ref().is_some_and(|(expected, _)| frame == *expected) => {
                        if let Some((_, ack)) = pending.take() {
                            let _ = ack.send(());
                        }
                    }
                    _ => break false,
                },
                command = commands.recv(), if pending.is_none() => {
                    let Some((send, receive, turn, ack)) = command else { break false };
                    let mut request = message(send);
                    let mut expected = message(receive);
                    if let Some(turn) = turn {
                        request["turn_token"] = json!(turn);
                        expected["turn_token"] = json!(turn);
                    }
                    if outbound.try_send((format!("{request}\n").into_bytes(), None)).is_err() {
                        break false;
                    }
                    pending = Some((expected, ack));
                }
            }
        };
        // The supervisor closes broker and generation authority before revoke.
        fence.send_replace(true);
        let delivered = if valid_revoke {
            let (sent, delivery) = oneshot::channel();
            outbound
                .try_send((b"{\"type\":\"fenced\"}\n".to_vec(), Some(sent)))
                .is_ok()
                && matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(2), delivery).await,
                    Ok(Ok(true))
                )
        } else {
            false
        };
        fenced.send_replace(Some(delivered));
    });
    Ok(Control {
        cgroup,
        task,
        writer,
        commands: requests,
        fenced: fenced_state,
    })
}

#[cfg(target_os = "linux")]
pub(super) async fn connect(
    socket: &std::path::Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<tokio::net::UnixStream> {
    let stream = process::before_stop(tokio::net::UnixStream::connect(socket), stop, deadline)
        .await?
        .map_err(|_| unavailable())?;
    if stream.peer_cred().ok().is_none_or(|peer| peer.uid() != 0) {
        return Err(unavailable().into());
    }
    Ok(stream)
}

#[cfg(test)]
#[tokio::test]
async fn operation_bound_revocation_and_control_loss_close_the_fence() {
    use tokio::io::AsyncBufReadExt;
    for mode in [
        "revoke",
        "wrong-operation",
        "disconnect",
        "seal-then-revoke",
        "revoke-during-seal",
        "endpoint-mismatch",
    ] {
        let (worker, supervisor) = tokio::io::duplex(8192);
        let (fence, mut revoked) = watch::channel(false);
        let (_stop_handle, stop) = process::stop_channel();
        let owner = async {
            let mut supervisor = BufReader::new(supervisor);
            let mut line = String::new();
            supervisor.read_line(&mut line).await.unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"type":"subscribe","operation":"app","generation":"fixture","generation_lock":[1,2],
                    "relay":true})
            );
            let reply = json!({"type":"subscribed","operation":"app","generation":"fixture","generation_lock":[1,2],
                "relay":mode != "endpoint-mismatch","cgroup":"/op"});
            supervisor
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            if !matches!(mode, "disconnect" | "endpoint-mismatch") {
                if matches!(mode, "seal-then-revoke" | "revoke-during-seal") {
                    line.clear();
                    supervisor.read_line(&mut line).await.unwrap();
                    assert_eq!(
                        serde_json::from_str::<Value>(&line).unwrap(),
                        json!({"type":"seal","operation":"app","generation":"fixture","generation_lock":[1,2]})
                    );
                    if mode == "seal-then-revoke" {
                        supervisor.write_all(b"{\"type\":\"sealed\",\"operation\":\"app\",\"generation\":\"fixture\",\"generation_lock\":[1,2]}\n").await.unwrap();
                    }
                }
                let operation = if mode == "wrong-operation" {
                    "other"
                } else {
                    "app"
                };
                let request = json!({"type":"revoke","operation":operation,"generation":"fixture","generation_lock":[1,2]});
                supervisor
                    .write_all(format!("{request}\n").as_bytes())
                    .await
                    .unwrap();
                line.clear();
                supervisor.read_line(&mut line).await.unwrap();
                assert_eq!(
                    line,
                    if mode != "wrong-operation" {
                        "{\"type\":\"fenced\"}\n"
                    } else {
                        ""
                    }
                );
            }
        };
        let operation = async {
            let result = attach(
                worker,
                "app",
                "fixture",
                (1, 2),
                true,
                fence,
                &stop,
                Instant::now() + std::time::Duration::from_secs(2),
            )
            .await;
            if mode == "endpoint-mismatch" {
                assert!(result.is_err());
                return;
            }
            let control = result.unwrap();
            assert_eq!(control.cgroup, "/op");
            if matches!(mode, "seal-then-revoke" | "revoke-during-seal") {
                let result = control
                    .seal(&stop, Instant::now() + std::time::Duration::from_secs(2))
                    .await;
                assert_eq!(result.is_ok(), mode == "seal-then-revoke");
            }
            revoked.wait_for(|closed| *closed).await.unwrap();
            let mut delivery = control.fenced();
            assert_eq!(
                *delivery.wait_for(Option::is_some).await.unwrap(),
                Some(!matches!(mode, "wrong-operation" | "disconnect"))
            );
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while !control.task.is_finished() || !control.writer.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        };
        tokio::join!(owner, operation);
    }
}
