//! Contained authentication commands, which own the terminal or a GUI session.

use super::sys;
use crate::base::failure::{Error, Failure, Result};
use tokio::time::Instant;
#[cfg(target_os = "macos")]
use super::GRACE;
use super::{
    Child, Spec, StartGate, StdioMode, Stop, before_stop, check_deadline, cleanup_with_notice, settle_orphans,
    spawn_contained_with_status,
};
#[cfg(debug_assertions)]
use super::{cleanup, start};
#[cfg(debug_assertions)]
use crate::system::policy::LocalOnly;

/// Check whether the core can safely supervise a launch in the caller's terminal.
pub(crate) fn native_auth_terminal() -> bool {
    sys::auth_terminal_available()
}

#[cfg(windows)]
pub(crate) use sys::auth_in_session_zero;

#[cfg(target_os = "linux")]
pub(crate) fn auth_gui_containment_available() -> bool {
    sys::orphan_adoption_available()
}

pub(crate) const AUTH_VERIFICATION_UNSAFE: &str =
    crate::rules::run_rules::table::AUTH_MESSAGE_AUTH_CLEANUP_UNSAFE;

pub(crate) enum AuthProgress<'a> {
    Quiet,
    #[cfg(target_os = "macos")]
    QuietObserved,
    Terminal(&'a dyn Fn() -> Result<()>),
    Gui {
        confirmed: &'a dyn Fn() -> Result<()>,
        execution_possible: &'a std::cell::Cell<bool>,
        cleanup_unsafe: &'a (dyn Fn(Failure) + Sync),
    },
}

/// How the command runs and what its caller wants to hear while it does.
struct Launch<'a> {
    mode: StdioMode,
    started: Option<&'a dyn Fn() -> Result<()>>,
    execution_possible: Option<&'a std::cell::Cell<bool>>,
    cleanup_unsafe: Option<&'a (dyn Fn(Failure) + Sync)>,
}

impl<'a> Launch<'a> {
    fn of(progress: AuthProgress<'a>) -> Self {
        let (mode, started, execution_possible, cleanup_unsafe) = match progress {
            AuthProgress::Quiet => (StdioMode::Null, None, None, None),
            #[cfg(target_os = "macos")]
            AuthProgress::QuietObserved => (StdioMode::ObservedNull, None, None, None),
            AuthProgress::Terminal(started) => (StdioMode::Terminal, Some(started), None, None),
            AuthProgress::Gui {
                confirmed,
                execution_possible,
                cleanup_unsafe,
            } => (
                StdioMode::GuiAuth,
                Some(confirmed),
                Some(execution_possible),
                Some(cleanup_unsafe),
            ),
        };
        Self {
            mode,
            started,
            execution_possible,
            cleanup_unsafe,
        }
    }
}

/// The failure an app gets for a command that could not run.
fn fixed(error: Error) -> Failure {
    match error {
        Error::Fail(failure)
            if matches!(
                failure.code,
                "cancelled" | "timeout" | "unsupported_setting" | "auth_cleanup_unsafe"
            ) || crate::rules::local_only::is_refusal(failure.code) =>
        {
            failure
        }
        _ => Failure::new(
            "auth_flow_failed",
            "Claude Code could not run the authentication command.",
        ),
    }
}

/// What a cleanup that cannot be proven means, and who has to hear it early.
struct UnsafeCleanup<'a> {
    mode: StdioMode,
    report: Option<&'a (dyn Fn(Failure) + Sync)>,
    reported: std::sync::atomic::AtomicBool,
}

impl UnsafeCleanup<'_> {
    fn failure(&self) -> Failure {
        #[cfg(target_os = "macos")]
        let observed_installer = self.mode == StdioMode::ObservedNull;
        #[cfg(not(target_os = "macos"))]
        let observed_installer = false;
        let code = if self.mode == StdioMode::GuiAuth || observed_installer {
            "auth_cleanup_unsafe"
        } else {
            "auth_flow_failed"
        };
        Failure::new(code, AUTH_VERIFICATION_UNSAFE)
    }

    /// Report it once.
    fn notify(&self) {
        if let Some(report) = self.report
            && !self.reported.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            report(self.failure());
        }
    }

    /// Settle the orphans. A listener is told at once, then this waits for them.
    async fn settle(&self, deadline: Instant) -> std::result::Result<(), Failure> {
        if self.report.is_some() {
            while settle_orphans(Instant::now()).await.is_err() {
                self.notify();
            }
            if self.reported.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(self.failure());
            }
            Ok(())
        } else {
            settle_orphans(deadline).await.map_err(|_| self.failure())
        }
    }
}

/// Let the started command run to its exit.
async fn attend(
    child: &mut Child,
    mode: StdioMode,
    started: Option<&dyn Fn() -> Result<()>>,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    let check = || {
        if stop.is_set() {
            return Err(Failure::cancelled());
        }
        check_deadline(deadline)
    };
    check()?;
    before_stop(child.tree.start(), stop, deadline).await??;
    if mode != StdioMode::GuiAuth {
        check()?;
    }
    if let Some(started) = started {
        started()?;
    }
    let code = before_stop(child.tree.wait(), stop, deadline).await?;
    check()?;
    if code != 0 {
        return Err(Failure::new(
            "auth_flow_failed",
            "Claude Code authentication command exited unsuccessfully.",
        )
        .into());
    }
    Ok(())
}

/// True once every descendant the core saw is gone.
#[cfg(target_os = "macos")]
async fn descendants_gone(child: &mut Child, mode: StdioMode, stop: &Stop, deadline: Instant) -> bool {
    if mode == StdioMode::ObservedNull {
        // The installer can receive a stop while it waits on an escaped child.
        // Report unsafe cleanup before the SDK watchdog ends the core.
        tokio::select! {
            biased;
            _ = stop.wait() => {
                let until = (Instant::now() + GRACE).min(deadline + GRACE);
                child.tree.wait_for_observed_descendants(until).await
            }
            settled = child.tree.wait_for_observed_descendants(deadline + GRACE) => settled,
        }
    } else {
        child
            .tree
            .wait_for_observed_descendants(deadline + GRACE)
            .await
    }
}

/// Run a contained authentication command without installing stream readers.
pub(crate) async fn run_auth_command(
    (spec, gate): (Spec, StartGate),
    stop: &Stop,
    deadline: Instant,
    progress: AuthProgress<'_>,
) -> Result<()> {
    let Launch {
        mode,
        started,
        execution_possible,
        cleanup_unsafe,
    } = Launch::of(progress);
    let unsafe_cleanup = UnsafeCleanup {
        mode,
        report: cleanup_unsafe,
        reported: std::sync::atomic::AtomicBool::new(false),
    };
    let notify = || unsafe_cleanup.notify();
    let notice = cleanup_unsafe.map(|_| &notify as &(dyn Fn() + Sync));
    let mut child = match spawn_contained_with_status(spec, stop, deadline, mode, notice, gate).await {
        Ok(child) => child,
        Err(failure) => {
            unsafe_cleanup.settle(deadline).await?;
            return Err(fixed(failure.error).into());
        }
    };
    let result = attend(&mut child, mode, started, stop, deadline).await;
    if let Some(possible) = execution_possible {
        possible.set(child.tree.execution_possible());
    }
    cleanup_with_notice(&mut child, notice).await;
    #[cfg(target_os = "macos")]
    let restoration = child.tree.restore_terminal();
    let orphans = unsafe_cleanup.settle(deadline).await;
    #[cfg(not(target_os = "macos"))]
    let restoration = child.tree.restore_terminal();
    orphans.map_err(|_| unsafe_cleanup.failure())?;
    #[cfg(target_os = "macos")]
    if !descendants_gone(&mut child, mode, stop, deadline).await {
        return Err(unsafe_cleanup.failure().into());
    }
    if restoration.is_err() {
        return Err(Failure::new(
            "auth_flow_failed",
            crate::rules::run_rules::table::AUTH_MESSAGE_TERMINAL_RESTORE,
        )
        .into());
    }
    result.map_err(|error| fixed(error).into())
}

#[cfg(debug_assertions)]
pub(crate) async fn hold_contained_fake(
    (spec, local_only): (Spec, LocalOnly),
    stop: &Stop,
    deadline: Instant,
) {
    let gate = StartGate::never_in_local_only(local_only, "A chat");
    if let Ok(mut child) = start(spec, stop, deadline, StdioMode::Pipes, None, gate).await {
        stop.wait().await;
        cleanup(&mut child).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_of_local_calls_only_keeps_its_code() {
        let refusal = crate::rules::local_only::refused("A sign-in", "a source changed");
        assert_eq!(fixed(refusal.into()).code, "local_only_refused");
        let other = fixed(Failure::new("protocol_error", "x").into());
        assert_eq!(other.code, "auth_flow_failed");
    }
}
