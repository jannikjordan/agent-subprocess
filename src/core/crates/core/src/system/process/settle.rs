//! Confirm that a child's tree has left the system, and release it.

use crate::base::failure::Failure;
#[cfg(debug_assertions)]
use crate::base::hooks;
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;
use super::{BACKOFF_AFTER, Child, GRACE, POLL, SLOW_POLL, sys};

/// Stop the tree, confirm it has left the system, and release it.
///
/// The tree first gets a polite stop and the grace period. Every check
/// after that follows a forced stop of the whole tree, and only a positive
/// confirmation ends the loop: a failed stop or an unanswered query is
/// retried. The core retains ownership until confirmation, even after an
/// unverified cleanup result or an SDK watchdog expiry.
pub(super) async fn cleanup(child: &mut Child) {
    cleanup_with_notice(child, None).await;
}

pub(super) async fn cleanup_with_notice(child: &mut Child, unconfirmed: Option<&(dyn Fn() + Sync)>) {
    observe_settlement(settle_child(child), unconfirmed).await;
}

pub(super) async fn observe_settlement(settlement: impl Future<Output = ()>, unconfirmed: Option<&(dyn Fn() + Sync)>) {
    tokio::pin!(settlement);
    if let Some(notice) = unconfirmed {
        if tokio::time::timeout(GRACE + GRACE, &mut settlement).await.is_ok() {
            return;
        }
        notice();
    }
    settlement.await;
}

async fn settle_child(child: &mut Child) {
    if !child.tree.wait_settled(Duration::ZERO).await && child.tree.stop(false).await {
        child.tree.wait_settled(GRACE).await;
    }
    drop((child.stdin.take(), child.stdout.take(), child.stderr.take()));
    let started = Instant::now();
    while !child.tree.kill_and_confirm().await {
        let pause = if started.elapsed() < BACKOFF_AFTER {
            POLL
        } else {
            SLOW_POLL
        };
        tokio::time::sleep(pause).await;
    }
    child.tree.release();
}

/// Drain adopted children by the operation deadline plus a short cleanup grace.
pub async fn settle_orphans(deadline: Instant) -> std::result::Result<(), Failure> {
    let end = deadline + GRACE;
    #[cfg(test)]
    crate::run_test_hooks::pause_settlement().await;
    #[cfg(debug_assertions)]
    if let Some((hold, marker)) = hooks::settle_hold() {
        let _ = std::fs::write(marker, b"");
        tokio::time::sleep_until((Instant::now() + hold).min(end)).await;
    }
    let started = Instant::now();
    loop {
        if sys::orphans_gone() {
            return Ok(());
        }
        let now = Instant::now();
        if now >= end {
            return Err(Failure::timeout());
        }
        let pause = if started.elapsed() < BACKOFF_AFTER {
            POLL
        } else {
            SLOW_POLL
        };
        tokio::time::sleep_until((now + pause).min(end)).await;
    }
}

/// [`settle_orphans`] at the end of a run or chat, which still holds its
/// writer claim. A test can hold the operation here.
pub async fn settle_operation(deadline: Instant) -> std::result::Result<(), Failure> {
    #[cfg(debug_assertions)]
    hooks::pause_at("operation-settlement").await;
    settle_orphans(deadline).await
}

/// Poll `gone` every few milliseconds until it holds or `limit` passes.
pub(super) async fn poll_until(limit: Duration, mut gone: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    loop {
        if gone() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}
