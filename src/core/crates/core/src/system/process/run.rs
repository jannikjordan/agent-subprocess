//! Run one invocation to its end and publish how it ended.

use crate::base::failure::{Error, Failure, Result};
#[cfg(debug_assertions)]
use crate::base::hooks;
use std::ffi::OsString;
#[cfg(test)]
use tokio::sync::Notify;
use tokio::time::Instant;
#[cfg(test)]
use super::observe_settlement;
use super::{
    CHECK_RUN_ARGUMENTS, InputGate, Invocation, RecordHandler, Reply, Spec, StdioMode, Stop, cleanup_with_notice, interact,
    map_argument_size_error, restricted_environment, start,
};

/// How the output of a provider process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    /// Every stream ended within the budget.
    Complete,
    /// The deadline ended decoding; later output was not read.
    CutOff,
    /// A descendant still held a stream open after the forced stop.
    LeftOpen,
}

/// How a provider process ended.
#[derive(Clone, Debug)]
pub struct Exit {
    /// The CLI's exit code, observed within the budget.
    pub code: i32,
    /// The start of stderr, at most 64 KiB.
    pub stderr: String,
    pub output: Output,
}

impl Exit {
    /// The failure that output missing at the end means, if any. A caller
    /// whose result was already earned may keep it instead.
    pub fn incomplete(&self) -> Option<Failure> {
        match self.output {
            Output::Complete => None,
            Output::CutOff => Some(Failure::timeout()),
            Output::LeftOpen => Some(Failure::protocol(
                "The CLI left an output stream open after exit.",
            )),
        }
    }

    /// This exit, or the failure its incomplete output means. For
    /// invocations whose result depends on all of their output.
    pub fn complete(self) -> Result<Self> {
        match self.incomplete() {
            Some(failure) => Err(failure.into()),
            None => Ok(self),
        }
    }
}

/// Run a managed process and return how it ended.
///
/// Interactive handlers return bytes to send, or [`Reply::Close`] for EOF.
/// The process tree is stopped and confirmed gone before this returns.
pub async fn run_child(
    invocation: Invocation<'_>,
    on_record: &mut RecordHandler<'_>,
    stop: &Stop,
    deadline: Instant,
    on_started: Option<&mut dyn FnMut()>,
) -> Result<Exit> {
    run_child_gated(invocation, on_record, stop, deadline, on_started, None).await
}

/// [`run_child`] whose process only starts if `gate` still agrees.
pub(crate) async fn run_child_gated(
    invocation: Invocation<'_>,
    on_record: &mut RecordHandler<'_>,
    stop: &Stop,
    deadline: Instant,
    on_started: Option<&mut dyn FnMut()>,
    gate: Option<InputGate>,
) -> Result<Exit> {
    Box::pin(run_child_observed(
        invocation, on_record, stop, deadline, on_started,
        restricted_environment(), std::convert::identity, None, gate,
    )).await
}

pub(super) type CleanupNotice<'a> = dyn Fn(Option<&Failure>, Option<&Exit>) + Sync + 'a;

/// Report delayed cleanup while still holding the process tree. The process only
/// starts if `gate` still agrees.
pub(crate) async fn run_child_with_settlement(
    invocation: Invocation<'_>,
    on_record: &mut RecordHandler<'_>,
    stop: &Stop,
    deadline: Instant,
    (on_started, gate): (Option<&mut dyn FnMut()>, Option<InputGate>),
    notice: &CleanupNotice<'_>,
) -> Result<Exit> {
    run_child_observed(
        invocation, on_record, stop, deadline, on_started,
        restricted_environment(), std::convert::identity, Some(notice), gate,
    ).await
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_UNCONFIRMED_CLEANUP: (&'static str, std::sync::Arc<Notify>);
    pub(crate) static TEST_SPAWN_REPLY_DELAY: (&'static str, std::sync::Arc<Notify>, std::sync::Arc<Notify>);
}

/// Run a probe in the same environment as a managed provider session.
/// Publish its outcome before waiting for confirmed process cleanup.
pub(crate) async fn run_child_in<T>(
    invocation: Invocation<'_>,
    on_record: &mut (impl FnMut(&[u8]) -> std::result::Result<Reply, Failure> + ?Sized),
    stop: &Stop,
    deadline: Instant,
    on_started: Option<&mut (impl FnMut() + ?Sized)>,
    env: Vec<(OsString, OsString)>,
    on_exit: impl FnOnce(Result<Exit>) -> T,
) -> T {
    Box::pin(run_child_observed(invocation, on_record, stop, deadline, on_started, env, on_exit, None, None)).await
}

async fn run_child_observed<T>(
    invocation: Invocation<'_>,
    on_record: &mut (impl FnMut(&[u8]) -> std::result::Result<Reply, Failure> + ?Sized),
    stop: &Stop,
    deadline: Instant,
    on_started: Option<&mut (impl FnMut() + ?Sized)>,
    env: Vec<(OsString, OsString)>,
    on_exit: impl FnOnce(Result<Exit>) -> T,
    notice: Option<&CleanupNotice<'_>>,
    gate: Option<InputGate>,
) -> T {
    let spec = Spec {
        argv: invocation.argv.to_vec(),
        cwd: invocation.cwd.to_path_buf(),
        env,
        label: invocation.label,
    };
    let mut child = match start(spec, stop, deadline, StdioMode::Pipes, notice, gate).await.map_err(|failure| failure.error) {
        Ok(child) => child,
        Err(error) => {
            // Unix can report execve failures after a contained child was
            // created. Map both spawn and exec errors before probes see them.
            let error = if CHECK_RUN_ARGUMENTS.try_with(|_| ()).is_ok() {
                map_argument_size_error(error)
            } else {
                error
            };
            return on_exit(Err(error));
        }
    };
    if let Some(started) = on_started {
        started();
    }
    #[cfg(debug_assertions)]
    let label = invocation.label;
    #[cfg(test)]
    let delayed_cleanup = TEST_UNCONFIRMED_CLEANUP.try_with(|(label, permit)| {
        (*label == invocation.label).then(|| permit.clone())
    }).ok().flatten();
    let result = interact(&mut child, invocation, on_record, stop, deadline).await;
    let primary = result.as_ref().err().map(|error| match error {
        Error::Fail(failure) => failure.clone(),
        Error::Os(error) => crate::base::failure::os_failure(error),
    });
    let exit = notice.and_then(|_| result.as_ref().ok().cloned());
    let outcome = on_exit(result);
    #[cfg(debug_assertions)]
    if hooks::enabled(hooks::EXIT_GATE) {
        hooks::pause_at(&format!("{label}-cleanup")).await;
    }
    let report = || {
        if let Some(notice) = notice {
            notice(primary.as_ref(), exit.as_ref());
        }
    };
    #[cfg(test)]
    if let Some(permit) = delayed_cleanup {
        observe_settlement(permit.notified(), Some(&report)).await;
    }
    cleanup_with_notice(&mut child, notice.map(|_| &report as &(dyn Fn() + Sync))).await;
    outcome
}
