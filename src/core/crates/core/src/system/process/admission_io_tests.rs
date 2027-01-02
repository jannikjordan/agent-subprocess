use super::*;
use crate::base::failure::Failure;
use std::{io, io::Cursor, pin::Pin, task::{Context, Poll}};
use tokio::io::{AsyncRead, AsyncWriteExt};
use tokio::time::Instant;

struct FailedRead(bool);

impl AsyncRead for FailedRead {
    fn poll_read(
        mut self: Pin<&mut Self>, _: &mut Context<'_>, output: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if std::mem::take(&mut self.0) {
            output.put_slice(b"{}\n");
            Poll::Ready(Ok(()))
        } else {
            Poll::Ready(Err(io::Error::other("synthetic read failure")))
        }
    }
}

#[tokio::test]
async fn bounded_probe_charges_blank_records_and_refuses_read_failures() {
    let mut callback = |_: &[u8]| panic!("Blank records are never sent to the parser");
    let deadline = Instant::now() + Duration::from_secs(2);
    assert!(read_records(Some(Cursor::new(b"\n\n\n\n\n")), &mut callback,
        None, RecordMode::BoundedJson(4), deadline, None).await.is_err());
    let mut replies = 0;
    let mut callback = |_: &[u8]| { replies += 1; Ok(Reply::Nothing) };
    assert!(read_records(Some(FailedRead(true)), &mut callback, None,
        RecordMode::BoundedJson(8), deadline, None).await.is_err());
    assert_eq!(replies, 1);
}

#[tokio::test]
async fn strict_stderr_rejects_a_read_failure_after_output() {
    for strict in [false, true] {
        let mut sample = Vec::new();
        let result = read_stderr(Some(FailedRead(true)), &mut sample, None, None, strict).await;
        assert_eq!(result.is_err(), strict);
        assert_eq!(sample, b"{}\n");
    }
}

#[tokio::test(start_paused = true)]
async fn expired_admission_refuses_to_deliver_a_queued_trigger() {
    use tokio::io::{AsyncReadExt, duplex};
    let (mut output, mut peer) = duplex(1);
    // Keep the entire trigger blocked until the proof expires.
    output.write_all(b"x").await.unwrap();
    let proof = Instant::now() + Duration::from_millis(5);
    let mut gate = || if Instant::now() >= proof {
        Err(Failure::new("usage_unavailable", "Synthetic proof expired."))
    } else {
        Ok(())
    };
    let delivery = write_guarded(&mut output, b"{\"type\":\"user\"}\n", &mut gate, None);
    let unblock = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(peer.read_u8().await.unwrap(), b'x');
    };
    let (result, ()) = tokio::join!(delivery, unblock);
    assert_eq!(result.unwrap_err().code(), Some("usage_unavailable"));
    drop(output);
    let mut leaked = Vec::new();
    peer.read_to_end(&mut leaked).await.unwrap();
    assert!(leaked.is_empty());
}
