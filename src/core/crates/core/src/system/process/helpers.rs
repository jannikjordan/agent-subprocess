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
    Child, ChildInput, ChildOutput, GRACE, Pipes, Spec, StartGate, StdioMode, Stop, before_stop, cleanup, discard, end_discard,
    settle_orphans, start,
};

/// Run a configuration helper and confirm settlement independently of its RPC result.
pub(crate) async fn with_observed_child<T, F, Fut>(
    (spec, gate): (Spec, StartGate),
    stop: &Stop,
    deadline: Instant,
    exchange: F,
) -> (Result<T>, bool)
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut child = match start_observed((spec, gate), stop, deadline).await {
        Ok(child) => child,
        Err((error, settled)) => return (Err(error), settled),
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
    let settled = settle_observed(child, deadline).await;
    end_discard(drain);
    (
        outcome.map_err(Error::from).and_then(|result| result),
        settled,
    )
}

/// Run a login that talks over pipes and ends with the CLI's exit. `talk`
/// reads until both outputs end. The flag says, on every end, whether the
/// CLI's processes are confirmed gone.
pub(crate) async fn with_login_child<F, Fut>(
    (spec, gate): (Spec, StartGate),
    stop: &Stop,
    deadline: Instant,
    talk: F,
) -> (Result<i32>, bool)
where
    F: FnOnce(ChildInput, ChildOutput, Option<ChildOutput>) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let mut child = match start_observed((spec, gate), stop, deadline).await {
        Ok(child) => child,
        Err((error, settled)) => return (Err(error), settled),
    };
    let Pipes { input, output, stderr } = Pipes::take(&mut child);
    let exchange = async {
        let mut talk = std::pin::pin!(talk(input, output, stderr));
        tokio::select! {
            biased;
            done = &mut talk => {
                done?;
                Ok::<_, Error>(child.tree.wait().await)
            }
            code = child.tree.wait() => {
                // What the CLI printed last is still in the pipes.
                if let Ok(done) = tokio::time::timeout(GRACE, &mut talk).await {
                    done?;
                }
                Ok(code)
            }
        }
    };
    let outcome = before_stop(exchange, stop, deadline).await;
    // Like the terminal sign-in, a follow-up may use what is left of the deadline,
    // but a cancelled one has to report before the caller gives up on the core.
    let mut until = deadline + GRACE;
    if stop.is_set() {
        until = until.min(Instant::now() + GRACE);
    }
    let settled = settle_observed(child, until).await;
    (outcome.map_err(Error::from).and_then(|result| result), settled)
}

/// Start a child whose descendants are followed. The flag of a failure says
/// that nothing may be left running.
async fn start_observed(
    (spec, gate): (Spec, StartGate),
    stop: &Stop,
    deadline: Instant,
) -> std::result::Result<Child, (Error, bool)> {
    #[cfg(all(target_os = "linux", not(test)))]
    if !sys::orphan_adoption_available() {
        return Err((
            Failure::protocol("The core cannot observe reparented helper processes.").into(),
            true,
        ));
    }
    #[cfg(target_os = "macos")]
    let mode = StdioMode::ObservedPipes;
    #[cfg(not(target_os = "macos"))]
    let mode = StdioMode::Pipes;
    start(spec, stop, deadline, mode, None, gate)
        .await
        .map_err(|failure| (failure.error, !failure.child_may_have_started))
}

/// Stop an observed child and confirm that nothing of it is left.
async fn settle_observed(mut child: Child, deadline: Instant) -> bool {
    let grace = deadline
        .saturating_duration_since(Instant::now())
        .min(GRACE);
    child.tree.wait_settled(grace).await;
    cleanup(&mut child).await;
    #[cfg(target_os = "macos")]
    let descendants_settled = child.tree.wait_for_observed_descendants(deadline).await;
    #[cfg(not(target_os = "macos"))]
    let descendants_settled = true;
    descendants_settled
        && matches!(
            timeout_at(deadline, settle_orphans(deadline)).await,
            Ok(Ok(()))
        )
}

/// Keep the auth exchange in control of cancellation until its RPC cleanup ends.
pub(crate) async fn with_auth_child<T, F, Fut>(
    (spec, gate): (Spec, StartGate),
    stop: &Stop,
    deadline: Instant,
    exchange: F,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut child = start(spec, stop, deadline, StdioMode::Pipes, None, gate).await?;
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
    (spec, gate): (Spec, StartGate),
    stop: &Stop,
    startup: Instant,
    exchange: F,
) -> Result<()>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<std::convert::Infallible>>,
{
    let mut child = start(spec, stop, startup, StdioMode::Pipes, None, gate).await?;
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
