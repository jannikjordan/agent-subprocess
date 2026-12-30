//! Exit codes through the real runner: the number the provider process
//! exited with reaches the caller as the platform keeps it.
//!
//! The provider is the project's own fake CLI with an `exit` step, so no
//! shell, `AutoRun` command or interpreter takes part. These replace the
//! exit-code assertions of the removed Python process tests
//! (`test_exit_status_keeps_its_low_byte` and
//! `test_any_exit_code_belongs_to_the_provider`).

use super::{Invocation, Reply, run_child, start_test_spawner, stop_channel};
use std::ffi::OsString;
use std::time::Duration;
use tokio::time::Instant;

#[tokio::test(start_paused = true)]
async fn unpolled_reader_is_bounded_by_deadline_and_stop() {
    use super::{Output, ReadProgress, StopReason, drain_until_idle};
    for cancel in [false, true] {
        let (handle, stop) = stop_channel();
        if cancel {
            handle.request(StopReason::Cancel);
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        let held = std::future::pending::<crate::base::failure::Result<bool>>();
        tokio::pin!(held);
        let progress = ReadProgress::new();
        progress
            .draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        progress.observed(0, true, false);
        let result = drain_until_idle(held, &progress, super::GRACE, &stop, deadline).await;
        if cancel {
            assert!(
                matches!(result, Err(crate::base::failure::Error::Fail(f)) if f.code == "cancelled")
            );
            assert!(Instant::now() < deadline);
        } else {
            assert_eq!(result.unwrap(), Some(Output::CutOff));
            assert_eq!(Instant::now(), deadline);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn failed_stop_is_retried_while_completion_reads_wait_for_eof() {
    use super::{
        GRACE, ObservedRead, Output, ReadProgress, drain_until_idle, drain_with_stop_retries,
        read_records,
    };
    let (writer, reader) = tokio::io::duplex(16);
    let mut writer = Some(writer);
    let progress = ReadProgress::with_pending_is_empty(false);
    progress
        .draining
        .store(true, std::sync::atomic::Ordering::Relaxed);
    progress.observed(1, false, true);
    let (_handle, stop) = stop_channel();
    let start = Instant::now();
    let mut records = |_: &[u8]| Ok(Reply::Nothing);
    let read = read_records(
        Some(ObservedRead {
            inner: reader,
            progress: &progress,
            index: 0,
        }),
        &mut records,
        None,
        super::RecordMode::Text,
        start + GRACE * 8,
        Some(&progress),
    );
    tokio::pin!(read);
    let mut attempts = 0;
    let result = drain_with_stop_retries(
        drain_until_idle(read, &progress, GRACE, &stop, start + GRACE * 8),
        async {
            loop {
                tokio::time::sleep(GRACE).await;
                attempts += 1;
                if attempts == 3 {
                    drop(writer.take());
                }
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(result, Some(Output::Complete));
    assert_eq!(attempts, 3);
    assert_eq!(Instant::now() - start, GRACE * 3);
}

#[tokio::test(start_paused = true)]
async fn completion_pending_keeps_deadline_and_cancellation_responsive() {
    use super::{Output, ReadProgress, StopReason, drain_until_idle};
    for cancel in [false, true] {
        let progress = ReadProgress::with_pending_is_empty(false);
        progress
            .draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        progress.observed(0, true, false);
        progress.observed(1, true, false);
        let (handle, stop) = stop_channel();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(1);
        let held = std::future::pending::<crate::base::failure::Result<bool>>();
        tokio::pin!(held);
        let control = async {
            tokio::time::sleep(super::GRACE * 3).await;
            if cancel {
                handle.request(StopReason::Cancel);
            }
        };
        let (result, ()) = tokio::join!(
            drain_until_idle(held, &progress, super::GRACE, &stop, deadline),
            control,
        );
        if cancel {
            assert!(
                matches!(result, Err(crate::base::failure::Error::Fail(f)) if f.code == "cancelled")
            );
            assert_eq!(Instant::now() - start, super::GRACE * 3);
        } else {
            assert_eq!(result.unwrap(), Some(Output::CutOff));
            assert_eq!(Instant::now(), deadline);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn inherited_pipe_idle_progress_and_deadline_bounds() {
    use super::{Output, ReadProgress, drain_until_idle};
    use std::future::pending;
    // Both graceful and forced-stop rounds use this same drain.
    for _round in [false, true] {
        let progress = ReadProgress::with_pending_is_empty(true);
        progress
            .draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        progress.observed(0, true, false);
        progress.observed(1, true, false);
        let (_handle, stop) = stop_channel();
        let deadline = Instant::now() + Duration::from_secs(10);
        let silent = pending::<crate::base::failure::Result<bool>>();
        tokio::pin!(silent);
        let start = Instant::now();
        assert_eq!(
            drain_until_idle(silent, &progress, super::GRACE, &stop, deadline)
                .await
                .unwrap(),
            None
        );
        assert_eq!(Instant::now() - start, super::GRACE);

        let start = Instant::now();
        let deadline = start + Duration::from_secs(1);
        progress.mark();
        let writing = async {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                progress.mark();
            }
            #[allow(unreachable_code)]
            Ok(false)
        };
        tokio::pin!(writing);
        assert_eq!(
            drain_until_idle(writing, &progress, super::GRACE, &stop, deadline)
                .await
                .unwrap(),
            Some(Output::CutOff)
        );
        assert_eq!(Instant::now(), deadline);
    }
}

#[tokio::test]
async fn read_records_reassembles_a_split_utf8_scalar_before_decoding() {
    use crate::providers::{Decoder, EventKind, Permission, Provider};
    use tokio::io::AsyncReadExt;

    let native = "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"café\"}}\n";
    let (first, last) = native.as_bytes().split_at(native.find('é').unwrap() + 1);
    assert!(std::str::from_utf8(first).is_err());
    let mut decoder = Decoder::new(Provider::Codex, Permission::PromptOnly);
    let mut events = Vec::new();
    // The chain fills a read from its first slice before touching its second.
    super::read_records(
        Some(Box::new(first.chain(last))),
        &mut |record| {
            events.extend(decoder.decode(record)?);
            Ok(Reply::Nothing)
        },
        None,
        super::RecordMode::Json,
        Instant::now() + Duration::from_secs(5),
        None,
    )
    .await
    .unwrap();
    assert_eq!(events, vec![(EventKind::AnswerSnapshot, "café".into())]);
}

#[tokio::test(start_paused = true)]
async fn session_exit_uses_the_drivers_remaining_grace() {
    use super::{GRACE, POLL, poll_until, wait_for_session_exit};
    use std::{
        cell::Cell,
        future::Future,
        task::{Context, Poll, Waker},
    };

    for (graceful, settles) in [(false, false), (true, true), (true, false)] {
        let close_deadline = Instant::now() + crate::session::CLOSE_GRACE;
        tokio::time::advance(crate::session::CLOSE_GRACE / 2).await;
        let settled = Cell::new(false);
        let (_signal, stop) = stop_channel();
        let waiting =
            wait_for_session_exit(&stop, graceful.then_some(close_deadline), |limit| {
                poll_until(limit, || settled.get())
            });
        tokio::pin!(waiting);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());

        tokio::time::advance(GRACE + POLL).await;
        if !graceful {
            assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(false));
            continue;
        }
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        if settles {
            settled.set(true);
            tokio::time::advance(POLL * 2).await;
            assert!(Instant::now() < close_deadline);
        } else {
            tokio::time::advance(close_deadline - Instant::now() + POLL).await;
        }
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(settles));
    }
}

#[tokio::test(start_paused = true)]
async fn one_turn_exit_wait_is_bounded_and_respects_an_earlier_deadline() {
    use super::{GRACE, ONE_TURN_CLOSE, wait_for_session_exit};
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    for budget in [GRACE / 2, ONE_TURN_CLOSE] {
        let (_signal, stop) = stop_channel();
        let start = Instant::now();
        let waiting = wait_for_session_exit(&stop, Some(start + budget), |_| {
            std::future::pending::<bool>()
        });
        tokio::pin!(waiting);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(budget - Duration::from_millis(1)).await;
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(false));
        assert_eq!(Instant::now() - start, budget);
    }
}

#[tokio::test(start_paused = true)]
async fn worker_stop_ends_the_graceful_exit_wait_early() {
    use super::{StopReason, wait_for_session_exit};
    use std::{
        future::{Future, pending},
        task::{Context, Poll, Waker},
    };

    let (shutdown, stop) = stop_channel();
    let deadline = Instant::now() + crate::session::CLOSE_GRACE;
    let waiting = wait_for_session_exit(&stop, Some(deadline), |_| pending());
    tokio::pin!(waiting);
    let mut cx = Context::from_waker(Waker::noop());
    assert!(waiting.as_mut().poll(&mut cx).is_pending());

    shutdown.request(StopReason::Cancel);
    assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(false));
    assert!(Instant::now() < deadline);
}

#[cfg(unix)]
#[test]
fn feature_launch_e2big_is_an_invalid_request_without_discovery_retry() {
    // Discovery retries OS errors. The same refusal from a probe or
    // inference must remain a terminal request failure.
    let error = std::io::Error::from_raw_os_error(libc::E2BIG);
    let mapped = super::map_argument_size_error(error.into());
    assert_eq!(mapped.code(), Some("invalid_request"));
    assert_eq!(mapped.into_failure(), super::argument_size_failure());
}

#[test]
fn feature_launch_preserves_unrelated_os_errors() {
    #[cfg(unix)]
    let codes = [libc::ENAMETOOLONG, libc::ENOENT, libc::EACCES];
    #[cfg(windows)]
    let codes = {
        use windows_sys::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILENAME_EXCED_RANGE, ERROR_PATH_NOT_FOUND,
        };
        [
            ERROR_FILENAME_EXCED_RANGE as i32,
            ERROR_PATH_NOT_FOUND as i32,
            ERROR_ACCESS_DENIED as i32,
        ]
    };
    for code in codes {
        let original = std::io::Error::from_raw_os_error(code);
        let expected = crate::base::failure::os_failure(&original);
        let mapped = super::map_argument_size_error(original.into());
        assert!(matches!(&mapped, super::Error::Os(os) if os.raw_os_error() == Some(code)));
        assert_eq!(mapped.into_failure(), expected);
    }
}

/// Run the fake CLI, which exits with `status`, and return the exit code the runner reports.
async fn exit_code_of(status: i32) -> i32 {
    start_test_spawner();
    let directory =
        std::env::temp_dir().join(format!("exit-code-{}-{status}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("a scenario directory");
    let scenario = directory.join("scenario.json");
    let steps = format!(r#"{{"run": {{"steps": [{{"exit": {status}}}]}}}}"#);
    std::fs::write(&scenario, steps).expect("the scenario");
    let argv: Vec<OsString> = vec![crate::rules::evidence::schema_fake_cli().into(), scenario.into()];
    let invocation = Invocation {
        argv: &argv,
        cwd: &directory,
        input: Vec::new(),
        interactive: false,
        records: crate::system::process::RecordMode::Json,
        label: "version",
    };
    let (_stop_handle, stop) = stop_channel();
    let exit = run_child(
        (invocation, crate::system::process::StartGate::outside_local_only()),
        &mut |_| Ok(Reply::Nothing),
        &stop,
        Instant::now() + Duration::from_secs(30),
        None,
    )
    .await
    .expect("the process ran to its end");
    std::fs::remove_dir_all(&directory).ok();
    exit.code
}

/// Readers given a deadline that has passed, with output already waiting.
mod past_the_deadline {
    use super::super::{MAX_RECORD, RecordMode, Reply, read_records, read_stderr};
    use tokio::time::Instant;

    async fn read_stdout(data: Vec<u8>) -> (bool, usize) {
        let mut records = 0;
        let mut count = |_: &[u8]| {
            records += 1;
            Ok(Reply::Nothing)
        };
        let cut = read_records(
            Some(Box::new(std::io::Cursor::new(data))),
            &mut count,
            None,
            RecordMode::Json,
            Instant::now(),
            None,
        )
        .await
        .expect("output after the deadline is not judged");
        (cut, records)
    }

    /// An unfinished record over the size limit is not a protocol error.
    #[tokio::test]
    async fn an_oversized_record_is_not_read() {
        assert_eq!(read_stdout(vec![b'x'; MAX_RECORD + 1]).await, (true, 0));
    }

    /// A complete record is not handed to the decoder.
    #[tokio::test]
    async fn a_record_is_not_decoded() {
        assert_eq!(read_stdout(b"{}\n".to_vec()).await, (true, 0));
    }

    /// The end of the stream does not complete the output.
    #[tokio::test]
    async fn the_end_of_stdout_does_not_complete_it() {
        assert_eq!(read_stdout(Vec::new()).await, (true, 0));
    }

    /// Stderr bytes are not sampled, and its end does not complete it.
    #[tokio::test]
    async fn stderr_is_not_sampled() {
        for data in [&b"late"[..], b""] {
            let mut sample = Vec::new();
            assert!(
                read_stderr(
                    Some(Box::new(data)),
                    &mut sample,
                    Some(Instant::now()),
                    None,
                    false,
                )
                .await
                .unwrap()
            );
            assert!(sample.is_empty());
        }
    }
}

/// Windows keeps all 32 bits of the status, so any value belongs to the provider.
#[cfg(windows)]
#[tokio::test]
async fn windows_exit_code_keeps_all_32_bits() {
    let status: i32 = 0x5AF0_0002;
    assert_eq!(exit_code_of(status).await, status);
}

/// An exit(300) keeps its low byte: macOS `waitid` reports the full
/// argument, `waitpid` and Linux keep eight bits.
#[cfg(unix)]
#[tokio::test]
async fn posix_exit_status_keeps_its_low_byte() {
    assert_eq!(exit_code_of(300).await, 44);
}

/// An environment value that is not UTF-8 reaches the child byte for byte.
#[cfg(unix)]
#[tokio::test]
async fn posix_environment_values_reach_the_child_intact() {
    use std::os::unix::ffi::OsStrExt;
    use tokio::io::AsyncReadExt;
    let value = std::ffi::OsStr::from_bytes(b"caf\xe9");
    let spec = super::Spec {
        argv: ["/bin/sh", "-c", "printf %s \"$PROBE\""]
            .map(OsString::from)
            .into(),
        cwd: std::env::temp_dir(),
        env: vec![("PROBE".into(), value.into())],
        label: "version",
    };
    let mut child = super::sys::spawn(&spec, super::StdioMode::Pipes).unwrap();
    child.tree.start().await.unwrap();
    let mut output = Vec::new();
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_to_end(&mut output).await.unwrap();
    super::cleanup(&mut child).await;
    assert_eq!(output, b"caf\xe9");
}
