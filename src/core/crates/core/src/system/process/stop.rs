//! The stop request of an operation and the time bounds around it.

use crate::base::failure::{Failure, Result};
use std::future::Future;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

/// Why an operation was asked to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// The SDK closed stdin without a command.
    Eof,
    /// A `cancel` frame.
    Cancel,
    /// An invalid SDK frame after the operation frame. It overrides an
    /// earlier cancellation: invalid input decides the result until the
    /// result is committed.
    Invalid,
}

/// The receiving side of an operation's stop request.
#[derive(Clone)]
pub struct Stop(watch::Receiver<Option<StopReason>>, Option<StartCheck>);

/// What every process start of one operation has to pass besides its own gate.
pub(crate) type StartCheck = Arc<dyn Fn() -> std::result::Result<(), Failure> + Send + Sync>;

/// Sets the stop request. A later request only replaces a cancellation
/// with [`StopReason::Invalid`].
#[derive(Clone)]
pub struct StopHandle(watch::Sender<Option<StopReason>>);

pub fn stop_channel() -> (StopHandle, Stop) {
    let (sender, receiver) = watch::channel(None);
    (StopHandle(sender), Stop(receiver, None))
}

impl StopHandle {
    pub fn request(&self, reason: StopReason) {
        self.0.send_if_modified(|current| {
            let replace = match *current {
                None => true,
                Some(StopReason::Cancel | StopReason::Eof) => reason == StopReason::Invalid,
                Some(StopReason::Invalid) => false,
            };
            if replace {
                *current = Some(reason);
            }
            replace
        });
    }
}

impl Stop {
    /// This stop for an operation whose starts all have to pass `check`.
    pub(crate) fn holding(&self, check: StartCheck) -> Stop {
        Stop(self.0.clone(), Some(check))
    }

    /// A stop of its own for one process of this operation, with its start check.
    pub(crate) fn own_channel(&self) -> (StopHandle, Stop) {
        let (handle, mut stop) = stop_channel();
        stop.1 = self.1.clone();
        (handle, stop)
    }

    pub(super) fn start_check(&self) -> Option<StartCheck> {
        self.1.clone()
    }

    pub fn is_set(&self) -> bool {
        self.0.borrow().is_some()
    }

    pub fn reason(&self) -> Option<StopReason> {
        *self.0.borrow()
    }

    pub(crate) fn with_reason<T>(&self, read: impl FnOnce(Option<StopReason>) -> T) -> T {
        let reason = self.0.borrow();
        read(*reason)
    }

    /// Resolve once a stop is requested. Never resolves if none can arrive.
    pub async fn wait(&self) {
        let mut receiver = self.0.clone();
        if receiver.wait_for(Option::is_some).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Await `task` unless the stop request or the deadline comes first.
pub async fn before_stop<T>(
    task: impl Future<Output = T>,
    stop: &Stop,
    deadline: Instant,
) -> std::result::Result<T, Failure> {
    tokio::select! {
        biased;
        value = task => Ok(value),
        () = stop.wait() => Err(Failure::cancelled()),
        () = sleep_until(deadline) => Err(Failure::timeout()),
    }
}

/// A timeout once the deadline has passed. The clock decides, not a timer,
/// so a late check never counts as in time.
pub fn check_deadline(deadline: Instant) -> std::result::Result<(), Failure> {
    if Instant::now() >= deadline {
        return Err(Failure::timeout());
    }
    Ok(())
}

/// Run filesystem work off the session runtime, within the caller's budget.
pub(crate) async fn bounded_fs<T: Send + 'static>(
    #[cfg_attr(not(debug_assertions), allow(unused_variables))] stage: &'static str,
    deadline: Instant,
    failure_message: &'static str,
    check: impl FnOnce() -> std::result::Result<T, Failure> + Send + 'static,
) -> Result<T> {
    let task = tokio::task::spawn_blocking(move || {
        #[cfg(debug_assertions)]
        crate::base::hooks::exit_gate(stage);
        check()
    });
    tokio::time::timeout_at(deadline, task)
        .await
        .map_err(|_| Failure::timeout())?
        .map_err(|_| Failure::new("core_error", failure_message))?
        .map_err(Into::into)
}

#[cfg(test)]
mod start_check_tests {
    use super::*;

    #[test]
    fn a_process_of_its_own_keeps_the_check_of_the_operation() {
        let (_handle, stop) = stop_channel();
        let refusing = stop.holding(Arc::new(|| Err(Failure::cancelled())));
        assert!(stop.own_channel().1.start_check().is_none());
        assert!(refusing.own_channel().1.start_check().is_some_and(|check| check().is_err()));
    }
}
