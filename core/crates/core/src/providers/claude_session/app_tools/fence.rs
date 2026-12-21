//! The one revocation point between Claude's stdout reader and the app server's stdin.

use crate::process::Stop;
use std::sync::Mutex;
use tokio::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    Open(u64),
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Revoked {
    /// The call's turn is over. Later turns can still use the server.
    Turn,
    /// The run stopped, expired, failed or closed. Nothing may be written.
    Session,
}

/// Every write to the app server happens inside [`Fence::write`]. A cancel, a
/// timeout, a closed turn or a failure therefore stops it without waiting for
/// any acknowledgement.
pub(super) struct Fence {
    state: Mutex<State>,
    stop: Stop,
    deadline: Instant,
}

impl Fence {
    pub(super) fn new(stop: Stop, deadline: Instant) -> Self {
        Self {
            state: Mutex::new(State::Closed),
            stop,
            deadline,
        }
    }

    pub(super) fn open(&self, turn: u64) {
        let mut state = self.state.lock().unwrap();
        if *state != State::Ended {
            *state = State::Open(turn);
        }
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock().unwrap();
        if *state != State::Ended {
            *state = State::Closed;
        }
    }

    pub(super) fn end(&self) {
        *self.state.lock().unwrap() = State::Ended;
    }

    pub(super) fn is_open(&self, turn: u64) -> bool {
        self.write(Some(turn), || ()).is_ok()
    }

    /// Run one write attempt while no revocation can take effect. `turn` names
    /// the turn that authorizes a call whose first byte is still unwritten.
    pub(super) fn write<T>(
        &self,
        turn: Option<u64>,
        attempt: impl FnOnce() -> T,
    ) -> Result<T, Revoked> {
        let state = self.state.lock().unwrap();
        self.stop.with_reason(|reason| {
            if *state == State::Ended || reason.is_some() || Instant::now() >= self.deadline {
                Err(Revoked::Session)
            } else if turn.is_some_and(|turn| *state != State::Open(turn)) {
                Err(Revoked::Turn)
            } else {
                Ok(attempt())
            }
        })
    }
}
