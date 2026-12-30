//! Contained authentication commands, which own the terminal or a GUI session.

use super::sys;
use crate::base::failure::{Error, Failure, Result};
use tokio::time::Instant;
#[cfg(target_os = "macos")]
use super::GRACE;
use super::{
    Spec, StartGate, StdioMode, Stop, before_stop, check_deadline, cleanup_with_notice, settle_orphans,
    spawn_contained_with_status,
};
#[cfg(debug_assertions)]
use super::{cleanup, start};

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

/// Run a contained authentication command without installing stream readers.
pub(crate) async fn run_auth_command(
    (spec, gate): (Spec, StartGate),
    stop: &Stop,
    deadline: Instant,
    progress: AuthProgress<'_>,
) -> Result<()> {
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
    let fixed = |error: Error| match error {
        Error::Fail(failure)
            if matches!(
                failure.code,
                "cancelled" | "timeout" | "unsupported_setting" | "auth_cleanup_unsafe"
            ) =>
        {
            failure
        }
        _ => Failure::new(
            "auth_flow_failed",
            "Claude Code could not run the authentication command.",
        ),
    };
    let unsafe_cleanup = || {
        #[cfg(target_os = "macos")]
        let observed_installer = mode == StdioMode::ObservedNull;
        #[cfg(not(target_os = "macos"))]
        let observed_installer = false;
        let code = if mode == StdioMode::GuiAuth || observed_installer {
            "auth_cleanup_unsafe"
        } else {
            "auth_flow_failed"
        };
        Failure::new(code, AUTH_VERIFICATION_UNSAFE)
    };
    let unsafe_reported = std::sync::atomic::AtomicBool::new(false);
    let notify = || {
        if let Some(report) = cleanup_unsafe
            && !unsafe_reported.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            report(unsafe_cleanup());
        }
    };
    let notice = cleanup_unsafe.map(|_| &notify as &(dyn Fn() + Sync));
    let settle = || async {
        if notice.is_some() {
            while settle_orphans(Instant::now()).await.is_err() {
                notify();
            }
            if unsafe_reported.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(unsafe_cleanup());
            }
            Ok(())
        } else {
            settle_orphans(deadline).await.map_err(|_| unsafe_cleanup())
        }
    };
    let mut child = match spawn_contained_with_status(spec, stop, deadline, mode, notice, gate).await {
        Ok(child) => child,
        Err(failure) => {
            settle().await?;
            return Err(fixed(failure.error).into());
        }
    };
    let result = async {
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
    .await;
    if let Some(possible) = execution_possible {
        possible.set(child.tree.execution_possible());
    }
    cleanup_with_notice(&mut child, notice).await;
    #[cfg(target_os = "macos")]
    let restoration = child.tree.restore_terminal();
    let orphans = settle().await;
    #[cfg(not(target_os = "macos"))]
    let restoration = child.tree.restore_terminal();
    orphans.map_err(|_| unsafe_cleanup())?;
    #[cfg(target_os = "macos")]
    let verification_safe = if mode == StdioMode::ObservedNull {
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
    };
    #[cfg(target_os = "macos")]
    if !verification_safe {
        return Err(unsafe_cleanup().into());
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
pub(crate) async fn hold_contained_fake(spec: Spec, stop: &Stop, deadline: Instant) {
    if let Ok(mut child) = start(spec, stop, deadline, StdioMode::Pipes, None, StartGate::outside_local_only()).await {
        stop.wait().await;
        cleanup(&mut child).await;
    }
}
