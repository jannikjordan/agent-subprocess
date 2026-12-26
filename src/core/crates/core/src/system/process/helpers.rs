//! Lend a child's pipes to a helper exchange: configuration helpers, sign-in
//! and app servers.

use crate::base::failure::{Error, Failure, Result};
use std::future::Future;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};
#[cfg(target_os = "macos")]
use super::POLL;
#[cfg(all(target_os = "linux", not(test)))]
use super::sys;
use super::{
    ChildInput, ChildOutput, GRACE, Pipes, Spec, StdioMode, Stop, before_stop, cleanup, discard, end_discard,
    settle_orphans, start,
};

/// Run a configuration helper and confirm settlement independently of its RPC result.
pub(crate) async fn with_observed_child<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    exchange: F,
) -> (Result<T>, bool)
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    #[cfg(all(target_os = "linux", not(test)))]
    if !sys::orphan_adoption_available() {
        return (
            Err(
                Failure::protocol("The core cannot observe reparented configuration helpers.")
                    .into(),
            ),
            true,
        );
    }
    #[cfg(target_os = "macos")]
    let mode = StdioMode::ObservedPipes;
    #[cfg(not(target_os = "macos"))]
    let mode = StdioMode::Pipes;
    let mut child = match start(spec, stop, deadline, mode, None, None).await {
        Ok(child) => child,
        Err(failure) => return (Err(failure.error), !failure.child_may_have_started),
    };
    let Pipes { input, output, stderr } = Pipes::take(&mut child);
    let drain = discard(stderr);
    let outcome = before_stop(exchange(input, output), stop, deadline);
    #[cfg(target_os = "macos")]
    let outcome = {
        tokio::pin!(outcome);
        let mut scans = tokio::time::interval(POLL);
        scans.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = scans.tick() => {
                    if child.tree.observe_descendants().is_err() {
                        break Err(Failure::protocol("The configuration helper's process group could not be verified."));
                    }
                }
                result = &mut outcome => break result,
            }
        }
    };
    #[cfg(not(target_os = "macos"))]
    let outcome = outcome.await;
    let grace = deadline
        .saturating_duration_since(Instant::now())
        .min(GRACE);
    child.tree.wait_settled(grace).await;
    cleanup(&mut child).await;
    end_discard(drain);
    #[cfg(target_os = "macos")]
    let descendants_settled = child.tree.wait_for_observed_descendants(deadline).await;
    #[cfg(not(target_os = "macos"))]
    let descendants_settled = true;
    let settled = descendants_settled
        && matches!(
            timeout_at(deadline, settle_orphans(deadline)).await,
            Ok(Ok(()))
        );
    (
        outcome.map_err(Error::from).and_then(|result| result),
        settled,
    )
}

/// Keep the auth exchange in control of cancellation until its RPC cleanup ends.
pub(crate) async fn with_auth_child<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    exchange: F,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut child = start(spec, stop, deadline, StdioMode::Pipes, None, None).await?;
    let Pipes { input, output, stderr } = Pipes::take(&mut child);
    let drain = discard(stderr);
    let outcome = exchange(input, output).await;
    cleanup(&mut child).await;
    end_discard(drain);
    outcome
}

/// Run a helper that has to live until `stop`. Its exit is a failure, even if
/// a descendant still holds its pipes open.
pub(crate) async fn with_server_child<F, Fut>(
    spec: Spec,
    stop: &Stop,
    startup: Instant,
    exchange: F,
) -> Result<()>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<std::convert::Infallible>>,
{
    let mut child = start(spec, stop, startup, StdioMode::Pipes, None, None).await?;
    let Pipes { input, output, stderr } = Pipes::take(&mut child);
    let drain = discard(stderr);
    // Dropping the exchange closes the server's stdin and makes it exit, so it
    // has to outlive the check for an earlier exit.
    let mut exchange = Box::pin(exchange(input, output));
    let outcome = tokio::select! {
        biased;
        // The stop can arrive together with an exit it did not cause.
        () = stop.wait() => match tokio::time::timeout(Duration::ZERO, child.tree.wait()).await {
            Ok(_) => Err(server_exited()),
            Err(_) => Ok(()),
        },
        result = &mut exchange => result.map(|never| match never {}),
        _ = child.tree.wait() => Err(server_exited()),
    };
    drop(exchange);
    // Its stdin is closed now. Give it the usual time to exit on its own.
    child.tree.wait_settled(GRACE).await;
    cleanup(&mut child).await;
    end_discard(drain);
    outcome
}

fn server_exited() -> Error {
    Failure::new("provider_error", "The server process exited.").into()
}
