//! Exchange records with a running CLI and drain its streams after its exit.

use crate::base::failure::{Failure, Result};
use crate::base::hooks;
use crate::base::time::at;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};
#[cfg(test)]
use super::records::CompletionRead;
use super::records::{Input, ObservedRead, PromptWrite, ReadProgress, read_records, read_stderr, write_input};
#[cfg(test)]
use super::{TEST_COMPLETION_READ, TEST_DELAYED_READ_LABEL, TEST_FIRST_READ_DELAY, TEST_RECORD_PAUSE};
use super::{
    CHILD_SECRET, Child, ChildOutput, Exit, GRACE, Invocation, Output, RecordMode, Reply, Stop, before_stop,
    check_deadline, sys,
};

/// Exchange records with the CLI until it exits and its streams end.
///
/// The deadline bounds the CLI and the output that can decide its result.
/// Readers check the clock after every read, before they accept a record,
/// stderr bytes or the end of a stream, so output that is ready only after
/// the deadline never counts, even when the core runs late. An exit
/// observed within the budget keeps its status; draining a stream a
/// descendant still holds then ends at the deadline or after the forced
/// stop, and [`Exit::output`] says which. A stop request interrupts every
/// phase.
pub(super) async fn interact(
    child: &mut Child,
    (invocation, opened, prompt): (Invocation<'_>, Option<Arc<AtomicBool>>, Option<PromptWrite>),
    on_record: &mut (impl FnMut(&[u8]) -> std::result::Result<Reply, Failure> + ?Sized),
    stop: &Stop,
    deadline: Instant,
) -> Result<Exit> {
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let secret = CHILD_SECRET.try_with(Clone::clone).unwrap_or_default(); // output of a holder comes in only here
    let mut on_record = |record: &[u8]| on_record(&secret.mask(record));
    let (sender, receiver) = mpsc::unbounded_channel();
    let _ = sender.send(match opened {
        Some(written) => Input::Announced(invocation.input, written),
        None => Input::Data(invocation.input),
    });
    if !invocation.interactive {
        let _ = sender.send(Input::Close);
    }
    let replies = invocation.interactive.then(|| sender.clone());
    drop(sender);
    let mut sample = Vec::new();
    let progress = ReadProgress::new();
    let (code, output) = {
        let pipes = async {
            let ((), stdout_cut, stderr_cut) = tokio::try_join!(
                write_input(stdin, receiver, prompt),
                read_stdout(
                    stdout,
                    &mut on_record,
                    replies,
                    invocation.label,
                    invocation.records,
                    deadline,
                    &progress,
                ),
                async {
                    Ok(read_stderr(
                        stderr.map(|inner| ObservedRead {
                            inner,
                            progress: &progress,
                            index: 1,
                        }),
                        &mut sample,
                        Some(deadline),
                        Some(&progress),
                        matches!(invocation.records, RecordMode::BoundedJson(_)),
                    )
                    .await?)
                },
            )?;
            Ok(stdout_cut || stderr_cut)
        };
        tokio::pin!(pipes);
        let exited = tokio::select! {
            biased;
            result = &mut pipes => {
                if result? {
                    return Err(Failure::timeout().into());
                }
                None
            }
            code = child.tree.wait() => Some(code),
            () = stop.wait() => return Err(Failure::cancelled().into()),
            () = sleep_until(deadline) => return Err(Failure::timeout().into()),
        };
        check_deadline(deadline)?;
        match exited {
            Some(code) => {
                #[cfg(debug_assertions)]
                hooks::exit_gate(invocation.label);
                (
                    code,
                    drain_after_exit(
                        &mut child.tree,
                        pipes,
                        stop,
                        deadline,
                        hooks::drain_grace(invocation.label),
                        &progress,
                    )
                    .await?,
                )
            }
            None => {
                // Streams that ended before the exit leave the CLI running,
                // still under the deadline.
                let code = before_stop(child.tree.wait(), stop, deadline).await?;
                check_deadline(deadline)?;
                (code, Output::Complete)
            }
        }
    };
    Ok(Exit {
        code,
        stderr: String::from_utf8_lossy(&secret.mask_sample(sample)).into_owned(),
        output,
    })
}

/// Drain the output streams a descendant can hold open after the CLI
/// exited, and say how the drain ended.
///
/// The readers stop accepting output at the deadline, which also ends the
/// drain. Each stop round allows one grace period without reader progress;
/// consuming stdout records or stderr bytes restarts that idle window. The
/// window starts only once every unfinished reader has observed Pending
/// after exit; an unpolled reader is bounded by the deadline and stop instead.
/// On Windows, Pending can be an undelivered IOCP completion. It never starts
/// an idle window: EOF, cancellation or the operation deadline ends the drain.
async fn drain_after_exit(
    tree: &mut sys::Tree,
    mut pipes: Pin<&mut impl Future<Output = Result<bool>>>,
    stop: &Stop,
    deadline: Instant,
    test_grace: Option<Duration>,
    progress: &ReadProgress,
) -> Result<Output> {
    let grace = test_grace.unwrap_or(GRACE);
    progress
        .draining
        .store(true, std::sync::atomic::Ordering::Relaxed);
    for force in [false, true] {
        tree.stop(force).await;
        progress.mark();
        let drain = drain_until_idle(pipes.as_mut(), progress, grace, stop, deadline);
        let output = if !progress.pending_is_empty {
            drain_with_stop_retries(drain, async {
                loop {
                    tokio::time::sleep(GRACE).await;
                    // A failed termination must not leave a contained writer alive
                    // for the whole deadline. Confirmation also runs the blind-job sweep.
                    let _ = tree.kill_and_confirm().await;
                }
            })
            .await?
        } else {
            drain.await?
        };
        if let Some(output) = output {
            #[cfg(debug_assertions)]
            if output == Output::CutOff && test_grace.is_some() {
                eprintln!("{}", hooks::DRAIN_DEADLINE_MARKER);
            }
            return Ok(output);
        }
    }
    // A grace period that ran out with the deadline ends at the deadline.
    Ok(if check_deadline(deadline).is_err() {
        Output::CutOff
    } else {
        Output::LeftOpen
    })
}

/// Retry tree cleanup without mistaking a pending completion for an empty pipe.
pub(super) async fn drain_with_stop_retries<T>(
    drain: impl Future<Output = Result<T>>,
    retries: impl Future<Output = std::convert::Infallible>,
) -> Result<T> {
    tokio::select! {
        biased;
        result = drain => result,
        never = retries => match never {},
    }
}

/// Give quiet inherited pipes a bounded idle window without dropping buffered output.
pub(super) async fn drain_until_idle(
    mut pipes: Pin<&mut impl Future<Output = Result<bool>>>,
    progress: &ReadProgress,
    grace: Duration,
    stop: &Stop,
    deadline: Instant,
) -> Result<Option<Output>> {
    loop {
        let idle_at = progress.idle_at(grace);
        tokio::select! {
            biased;
            drained = &mut pipes => {
                return Ok(Some(if drained? { Output::CutOff } else { Output::Complete }));
            }
            () = stop.wait() => return Err(Failure::cancelled().into()),
            () = sleep_until(deadline) => return Ok(Some(Output::CutOff)),
            () = progress.changed.notified() => {}
            () = at(idle_at) => {
                // Polling a reader above may have consumed data or run a slow
                // record callback while this timer was already ready.
                if progress.idle_at(grace).is_some_and(|at| Instant::now() >= at) {
                    return Ok(None);
                }
            }
        }
    }
}

/// Read the CLI's records from stdout until it ends, fails or times out.
async fn read_stdout(
    stdout: Option<ChildOutput>,
    on_record: &mut (impl FnMut(&[u8]) -> std::result::Result<Reply, Failure> + ?Sized),
    replies: Option<mpsc::UnboundedSender<Input>>,
    #[cfg_attr(not(test), allow(unused_variables))] label: &'static str,
    records: RecordMode,
    deadline: Instant,
    progress: &ReadProgress,
) -> Result<bool> {
    #[cfg(test)]
    let first_read_delay = TEST_FIRST_READ_DELAY
        .try_with(|delay| {
            let selected = TEST_DELAYED_READ_LABEL
                .try_with(|expected| *expected == label)
                .unwrap_or(true);
            selected.then(|| delay.borrow_mut().take()).flatten()
        })
        .ok()
        .flatten();
    #[cfg(test)]
    if TEST_RECORD_PAUSE.try_with(|_| ()).is_ok() || first_read_delay.is_some() {
        while !progress.draining.load(std::sync::atomic::Ordering::Relaxed) {
            tokio::task::yield_now().await;
        }
    }
    #[cfg(test)]
    let completion_read = TEST_COMPLETION_READ.try_with(|_| ()).is_ok();
    #[cfg(test)]
    if !completion_read && let Some(delay) = first_read_delay {
        tokio::time::sleep(delay).await;
    }
    #[cfg(test)]
    let stdout = stdout.map(|inner| CompletionRead {
        inner,
        delay: first_read_delay
            .filter(|_| completion_read)
            .map(|delay| Box::pin(tokio::time::sleep(delay))),
    });
    read_records(
        stdout.map(|inner| ObservedRead {
            inner,
            progress,
            index: 0,
        }),
        on_record,
        replies,
        records,
        deadline,
        Some(progress),
    )
    .await
}
