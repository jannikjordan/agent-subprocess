//! The submissions that wait for a sign-in's prompt.

use crate::wire::protocol::SignInCode;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::Notify;

/// The most codes kept while the CLI is not ready for them.
const WAITING: usize = 4;

#[derive(Default)]
struct Waiting {
    held: VecDeque<Option<SignInCode>>,
    /// Submissions past the limit: only their number stays, each gets a refusal.
    refused: usize,
}

/// The codes the app submits, answered in the order they arrive. None stands
/// for a submission whose code was not kept.
#[derive(Clone, Default)]
pub(crate) struct Codes(Arc<(Mutex<Waiting>, Notify)>);

impl Codes {
    pub(crate) fn push(&self, code: Option<SignInCode>) {
        let mut waiting = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Once one was turned away, later ones queue behind it.
        if waiting.refused == 0 && waiting.held.len() < WAITING {
            waiting.held.push_back(code);
        } else {
            waiting.refused += 1;
        }
        self.0.1.notify_one();
    }

    /// The next submission. Cancel safe.
    pub(super) async fn recv(&self) -> Option<SignInCode> {
        loop {
            {
                let mut waiting = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(code) = waiting.held.pop_front() {
                    return code;
                }
                if waiting.refused > 0 {
                    waiting.refused -= 1;
                    return None;
                }
            }
            self.0.1.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_few_codes_wait_and_the_others_are_refused_in_turn() {
        let codes = Codes::default();
        for _ in 0..WAITING + 2 {
            codes.push(SignInCode::read(" synthetic-code "));
        }
        for turn in 0..WAITING + 2 {
            let code = codes.recv().await;
            let expected = (turn < WAITING).then_some("synthetic-code");
            assert_eq!(code.as_ref().map(SignInCode::expose), expected);
        }
    }

    #[test]
    fn a_code_over_the_limit_is_not_kept() {
        assert!(SignInCode::read(&"a".repeat(3000)).is_none());
    }
}
