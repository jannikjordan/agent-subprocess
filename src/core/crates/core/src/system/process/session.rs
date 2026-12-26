//! Lend a child's pipes to a session and judge how it closed.

use crate::base::failure::{Error, Failure, Result};
use crate::base::hooks;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::{Instant, timeout, timeout_at};
use super::records::read_stderr;
#[cfg(test)]
use super::test_cleanup;
#[cfg(target_os = "linux")]
use super::{POLL, poll_until, sys};
use super::{ChildInput, ChildOutput, GRACE, ONE_TURN_CLOSE, Spec, Stop, before_stop, cleanup, start_child};

/// Timing-only observation of the child the core already owns.
pub(crate) struct CloseDiagnostic {
    started: Instant,
    wrapped: bool,
    timings: Mutex<Vec<(&'static str, u128, Option<i32>)>>,
}

impl CloseDiagnostic {
    pub(crate) fn new(wrapped: bool) -> Self {
        Self {
            started: Instant::now(),
            wrapped,
            timings: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn record(&self, stage: &'static str, status: Option<i32>) {
        self.timings.lock().unwrap().push((stage, self.started.elapsed().as_millis(), status));
    }

    fn child_exited(&self, code: i32) {
        self.record(if self.wrapped { "wrapper_exit" } else { "native_exit" }, Some(code));
    }
}

impl Drop for CloseDiagnostic {
    fn drop(&mut self) {
        // Writing to the observer's pipe must not block child containment.
        use std::io::Write;
        if let Ok(timings) = self.timings.get_mut() {
            let mut stderr = std::io::stderr().lock();
            for &(stage, elapsed_ms, status) in timings.iter() {
                let frame = serde_json::json!({
                    "stage": stage, "elapsed_ms": elapsed_ms, "status": status, "wrapped": self.wrapped,
                });
                let _ = writeln!(stderr, "codex-close {frame}");
            }
        }
    }
}

/// Lend the managed child pipes to an adapter until it closes or is stopped.
pub(crate) async fn with_session_child<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    startup: Instant,
    exchange: F,
    close_deadline: impl FnOnce(&T) -> Option<Instant>,
    diagnostic: Option<&CloseDiagnostic>,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    with_session_child_diagnostics(spec, stop, startup, exchange, close_deadline, diagnostic, |error, _| error)
    .await
}

/// Run a session and classify a bounded stderr sample without forwarding it.
pub(crate) async fn with_session_child_diagnostics<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    startup: Instant,
    exchange: F,
    close_deadline: impl FnOnce(&T) -> Option<Instant>,
    diagnostic: Option<&CloseDiagnostic>,
    classify: impl FnOnce(Error, &str) -> Error,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    #[cfg(test)]
    let cleanup_gate = test_cleanup::get(&spec.cwd);
    let mut child = start_child(spec, stop, startup).await?;
    let input = child.stdin.take().expect("the spawner supplies stdin");
    let output = child.stdout.take().expect("the spawner supplies stdout");
    let stderr = child.stderr.take();
    let mut drain = tokio::spawn(async move {
        let mut sample = Vec::new();
        let _ = read_stderr(stderr, &mut sample, None, None, false).await;
        sample
    });
    let mut child_exit = None;
    let outcome = {
        // Every wrapper of this future embeds it, and unoptimized code copies
        // it in each of their frames: too much for a 1 MiB main thread stack.
        let mut exchange = Box::pin(exchange(input, output));
        loop {
            tokio::select! {
                biased;
                () = stop.wait() => break Err(Failure::cancelled().into()),
                code = child.tree.wait(), if diagnostic.is_some() && child_exit.is_none() => {
                    child_exit = Some(code);
                    diagnostic.expect("diagnostic child").child_exited(code);
                }
                result = &mut exchange => break result,
            }
        }
    };
    let tree = &mut child.tree;
    let observe_exit = ONE_TURN_EXIT.try_with(|_| ()).is_ok();
    let close_deadline = outcome.as_ref().ok().and_then(close_deadline);
    let settled = wait_for_session_exit(
        stop,
        close_deadline,
        |limit| async move {
            if observe_exit {
                let until = Instant::now() + limit;
                let code = match child_exit {
                    Some(code) => Some(code),
                    None => timeout_at(until, tree.wait()).await.ok().inspect(|&code| {
                        if let Some(trace) = diagnostic {
                            trace.child_exited(code);
                        }
                    }),
                };
                if let Some(code) = code {
                    let _ = ONE_TURN_EXIT.try_with(|exit| exit.set(Some(code)));
                }
                return tree
                    .wait_settled(until.saturating_duration_since(Instant::now()))
                    .await;
            }
            tree.wait_settled(limit).await
        },
    )
    .await;
    #[cfg(not(target_os = "linux"))]
    if settled && let Some(trace) = diagnostic {
        trace.record("tree_settled", None);
    }

    // Native EOF tests must observe publication before destructive cleanup can kill its writer.
    #[cfg(test)]
    if let Some(gate) = cleanup_gate {
        gate.wait().await;
    }
    cleanup(&mut child).await;
    #[cfg(target_os = "linux")]
    let settled = if let Some(trace) = diagnostic {
        // The group leader must be reaped before checking the adopted
        // children. Keep the same close deadline for their natural exit.
        let settled = settled && wait_for_session_exit(stop, close_deadline, |limit| {
            poll_until(limit, sys::orphans_settled)
        }).await;
        if settled {
            trace.record("tree_settled", None);
        }
        // Keep ownership even when cancellation or expiry ends observation.
        while !sys::orphans_gone() {
            tokio::time::sleep(POLL).await;
        }
        settled
    } else {
        settled
    };
    let _ = ONE_TURN_SETTLED.try_with(|exit| exit.set(settled));
    if let Some(trace) = diagnostic {
        trace.record("tree_reaped", None);
    }
    let sample = match timeout(GRACE, &mut drain).await {
        Ok(result) => result.unwrap_or_default(),
        Err(_) => {
            drain.abort();
            let _ = drain.await;
            Vec::new()
        }
    };
    outcome.map_err(|error| classify(error, &String::from_utf8_lossy(&sample)))
}

tokio::task_local! {
    pub(super) static ONE_TURN_EXIT: std::cell::Cell<Option<i32>>;
    pub(super) static ONE_TURN_SETTLED: std::cell::Cell<bool>;
}

/// One-turn completion also requires a timely zero exit and settled descendants.
pub(crate) async fn with_one_turn_child<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    exchange: F,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    with_one_turn_child_diagnostics(spec, stop, deadline, exchange, |error, _| error).await
}

pub(crate) async fn with_one_turn_child_diagnostics<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    exchange: F,
    classify: impl FnOnce(Error, &str) -> Error,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let session = with_session_child_diagnostics(
        spec,
        stop,
        deadline,
        |input, output| async move { before_stop(Box::pin(exchange(input, output)), stop, deadline).await? },
        |_| Some(deadline.min(Instant::now() + ONE_TURN_CLOSE)),
        None,
        classify,
    );
    let (value, verdict) = one_turn_exit(stop, session).await?;
    verdict.map(|()| value)
}

/// Run a session helper and judge its child: a zero exit status and settled
/// descendants within the helper's close budget. The session's own result comes
/// first; the verdict is separate so a caller can report it after a clean close.
pub(crate) async fn one_turn_exit<T>(
    stop: &Stop,
    session: impl Future<Output = Result<T>>,
) -> Result<(T, Result<()>)> {
    ONE_TURN_EXIT
        .scope(
            std::cell::Cell::new(None),
            ONE_TURN_SETTLED.scope(std::cell::Cell::new(false), async {
                let value = session.await?;
                let verdict = if stop.is_set() {
                    Err(Failure::cancelled())
                } else if !ONE_TURN_SETTLED.with(|settled| settled.get()) {
                    Err(Failure::protocol(
                        "The CLI did not exit and settle within the close budget.",
                    ))
                } else {
                    match ONE_TURN_EXIT.with(|exit| exit.get()) {
                        Some(0) => Ok(()),
                        Some(_) => Err(Failure::new(
                            "provider_error",
                            "The CLI exited unsuccessfully after its answer.",
                        )),
                        None => Err(Failure::protocol(
                            "The CLI ended without an observed exit status.",
                        )),
                    }
                };
                Ok((value, verdict.map_err(Into::into)))
            }),
        )
        .await
}

pub(super) async fn wait_for_session_exit<Fut: Future<Output = bool>>(
    stop: &Stop,
    close_deadline: Option<Instant>,
    wait_settled: impl FnOnce(Duration) -> Fut,
) -> bool {
    let now = Instant::now();
    // Fake CLIs may be descheduled while recording their final observations.
    let grace = hooks::session_control_timeout("session-exit").unwrap_or(GRACE);
    let deadline = close_deadline.unwrap_or(now + grace);
    // Keep the driver's deadline even if the first settlement poll runs late.
    let wait = wait_settled(deadline.saturating_duration_since(now));
    tokio::select! {
        biased;
        () = stop.wait(), if close_deadline.is_some() => false,
        result = timeout_at(deadline, wait) => result.unwrap_or(false),
    }
}
