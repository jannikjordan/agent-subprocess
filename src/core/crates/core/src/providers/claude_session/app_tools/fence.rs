//! The one revocation point between Claude's stdout reader and the app server's stdin.

use crate::system::process::Stop;
use crate::session::ProviderEvents;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until};

#[derive(Default)]
struct State {
    ended: bool,
    /// The session turn that may hand over calls.
    turn: u64,
    /// Authorized calls whose first byte is still unwritten.
    waiting: HashSet<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Revoked {
    /// This call lost its permission. Others can still be written.
    Call,
    /// The run stopped, expired, failed or settled. Nothing may be written.
    Session,
}

/// Every write to the app server happens under this lock. A revocation
/// therefore takes effect before the next byte, without any acknowledgement.
pub(super) struct Fence {
    state: Mutex<State>,
    ended: Notify,
    stop: Stop,
    deadline: Option<Instant>,
    /// A session revokes a turn or its input here before its driver hears of it.
    session: Option<Arc<ProviderEvents>>,
}

impl Fence {
    pub(super) fn new(stop: Stop, deadline: Instant) -> Self {
        Self {
            state: Mutex::default(),
            ended: Notify::new(),
            stop,
            deadline: Some(deadline),
            session: None,
        }
    }

    /// Follow a session's interrupts, timeouts and close instead of a deadline.
    pub(super) fn for_session(stop: Stop, session: Arc<ProviderEvents>) -> Self {
        Self {
            state: Mutex::default(),
            ended: Notify::new(),
            stop,
            deadline: None,
            session: Some(session),
        }
    }

    pub(super) fn begin_turn(&self, turn: u64) {
        self.state.lock().unwrap().turn = turn;
    }

    pub(super) fn permit(&self, call: u64) {
        self.state.lock().unwrap().waiting.insert(call);
    }

    /// Withdraw one call. Return whether the app never saw any of it.
    pub(super) fn revoke(&self, call: u64) -> bool {
        self.state.lock().unwrap().waiting.remove(&call)
    }

    pub(super) fn end(&self) {
        let mut state = self.state.lock().unwrap();
        state.ended = true;
        state.waiting.clear();
        self.ended.notify_waiters();
    }

    /// Resolve once nothing may be written any more.
    pub(super) async fn over(&self) {
        let ended = self.ended.notified();
        if self.state.lock().unwrap().ended {
            return;
        }
        tokio::select! {
            () = self.stop.wait() => {}
            () = sleep_until(self.deadline.unwrap_or_else(Instant::now)), if self.deadline.is_some() => {}
            () = ended => {}
        }
    }

    pub(super) fn is_over(&self) -> bool {
        self.write(|| ()).is_err()
    }

    /// Run one write attempt while no revocation can take effect.
    pub(super) fn write<T>(&self, attempt: impl FnOnce() -> T) -> Result<T, Revoked> {
        self.enter(false, |_| Ok(attempt()))
    }

    /// Attempt the first write of a call. `attempt` also says whether the pipe
    /// took a byte. From then on the call counts as handed over.
    pub(super) fn start<T>(
        &self,
        call: u64,
        attempt: impl FnOnce() -> (T, bool),
    ) -> Result<T, Revoked> {
        self.enter(true, |state| {
            if !state.waiting.contains(&call) {
                return Err(Revoked::Call);
            }
            let (result, started) = attempt();
            if started {
                state.waiting.remove(&call);
            }
            Ok(result)
        })
    }

    fn enter<T>(
        &self,
        starts_call: bool,
        run: impl FnOnce(&mut State) -> Result<T, Revoked>,
    ) -> Result<T, Revoked> {
        let mut state = self.state.lock().unwrap();
        let turn = starts_call.then_some(state.turn);
        let run = || {
            self.stop.with_reason(|reason| {
                let expired = self.deadline.is_some_and(|by| Instant::now() >= by);
                if state.ended || reason.is_some() || expired {
                    return Err(Revoked::Session);
                }
                run(&mut state)
            })
        };
        let Some(session) = &self.session else {
            return run();
        };
        session.while_active(turn, run).unwrap_or_else(|| {
            // Only an ended turn leaves the session's other writes allowed.
            Err(match session.while_active(None, || ()) {
                Some(()) => Revoked::Call,
                None => Revoked::Session,
            })
        })
    }
}
