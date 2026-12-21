//! Operation-scoped revocation from the enrolled supervisor.

use crate::failure::{Failure, Result};
use crate::process::{self, Stop};
use crate::session::transport::Reader;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio::time::Instant;

fn unavailable() -> Failure {
    super::unsupported("The enrolled app tools supervisor control channel is unavailable.")
}

/// The caller authenticates the transport before sending an operation identity.
pub(super) async fn attach(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    operation: &str,
    generation: &str,
    fence: watch::Sender<bool>,
    stop: &Stop,
    deadline: Instant,
) -> Result<tokio::task::JoinHandle<()>> {
    let (read, mut write) = tokio::io::split(stream);
    let mut read = Reader::<_, Value>::with_limit(BufReader::new(read), 4096);
    let request = json!({"type":"subscribe","operation":operation,"generation":generation});
    let ready = json!({"type":"subscribed","operation":operation,"generation":generation});
    let revoke = json!({"type":"revoke","operation":operation,"generation":generation});
    process::before_stop(
        async {
            write
                .write_all(format!("{request}\n").as_bytes())
                .await
                .map_err(|_| unavailable())?;
            if read.next().await.ok().flatten() != Some(ready) {
                return Err(unavailable());
            }
            Ok(())
        },
        stop,
        deadline,
    )
    .await??;
    Ok(tokio::spawn(async move {
        let valid = read.next().await.ok().flatten() == Some(revoke);
        // The supervisor fences the broker before sending revoke. Lost or
        // malformed control also invalidates the writer locally.
        fence.send_replace(true);
        if valid {
            let _ = write.write_all(b"{\"type\":\"fenced\"}\n").await;
        }
    }))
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
    for mode in ["revoke", "wrong-operation", "disconnect"] {
        let (worker, supervisor) = tokio::io::duplex(8192);
        let (fence, mut revoked) = watch::channel(false);
        let (_stop_handle, stop) = process::stop_channel();
        let owner = async {
            let mut supervisor = BufReader::new(supervisor);
            let mut line = String::new();
            supervisor.read_line(&mut line).await.unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"type":"subscribe","operation":"app","generation":"fixture"})
            );
            supervisor
                .write_all(
                    b"{\"type\":\"subscribed\",\"operation\":\"app\",\"generation\":\"fixture\"}\n",
                )
                .await
                .unwrap();
            if mode != "disconnect" {
                let operation = if mode == "revoke" { "app" } else { "other" };
                let request = json!({"type":"revoke","operation":operation,"generation":"fixture"});
                supervisor
                    .write_all(format!("{request}\n").as_bytes())
                    .await
                    .unwrap();
                line.clear();
                supervisor.read_line(&mut line).await.unwrap();
                assert_eq!(
                    line,
                    if mode == "revoke" {
                        "{\"type\":\"fenced\"}\n"
                    } else {
                        ""
                    }
                );
            }
        };
        let operation = async {
            let task = attach(
                worker,
                "app",
                "fixture",
                fence,
                &stop,
                Instant::now() + std::time::Duration::from_secs(2),
            )
            .await
            .unwrap();
            revoked.wait_for(|closed| *closed).await.unwrap();
            task.await.unwrap();
        };
        tokio::join!(owner, operation);
    }
}
