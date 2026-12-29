//! A turn that only compacts. The CLI's reply names no turn, so the turn is the
//! first one the thread starts after the request whose first item is the
//! compaction. Anything else leaves its owner unknown and ends the connection.

use super::*;

/// How many native turn IDs are remembered: far more than a chat runs, and
/// small in memory.
const KNOWN_TURNS: usize = 4096;
/// The longest native turn ID taken.
const TURN_ID_BYTES: usize = 128;
/// Why a chat that forgot turns cannot tell a late one from the compaction's.
const FORGOTTEN: &str = "This chat has run too many turns to compact. Close it and resume the session.";

/// What a compaction turn has seen so far.
#[derive(Default)]
pub(super) struct Requested {
    /// The turn the thread started after the request.
    candidate: Option<String>,
    /// The CLI reported the compaction as done.
    pub(super) compacted: bool,
    /// Why the CLI refused the request.
    pub(super) refusal: Option<Failure>,
}

/// The native turns this connection has seen start or end.
#[derive(Default)]
pub(super) struct KnownTurns {
    ids: VecDeque<String>,
    /// An ID was dropped, so an unknown one may be an old one.
    forgot: bool,
    /// Turns seen before the thread was known, each with its thread.
    early: Vec<(String, String)>,
}

impl KnownTurns {
    /// Remember the turn a notification starts or ends; other records can
    /// arrive ahead of their turn.
    pub(super) fn observe(&mut self, method: &str, id: &str) {
        if matches!(method, "turn/started" | "turn/completed") {
            self.remember(id);
        }
    }

    /// Keep a turn until the chat's thread is known.
    pub(super) fn hold(&mut self, thread: &str, method: &str, id: &str) {
        if matches!(method, "turn/started" | "turn/completed") && thread.len() <= TURN_ID_BYTES {
            if self.early.len() == KNOWN_TURNS {
                self.forgot = true;
            } else {
                self.early.push((thread.to_owned(), id.to_owned()));
            }
        }
    }

    /// The chat's thread is known: the turns of other threads are not its own.
    pub(super) fn settle(&mut self, own: &str) {
        for (thread, id) in std::mem::take(&mut self.early) {
            if thread == own {
                self.remember(&id);
            }
        }
    }

    pub(super) fn remember(&mut self, id: &str) {
        if id.len() <= TURN_ID_BYTES && !self.contains(id) {
            if self.ids.len() == KNOWN_TURNS {
                self.ids.pop_front();
                self.forgot = true;
            }
            self.ids.push_back(id.to_owned());
        }
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.ids.iter().any(|known| known == id)
    }

    /// Why no compaction can be attributed any more.
    pub(super) fn refusal(&self) -> Option<Failure> {
        self.forgot.then(|| Failure::new("unsupported_operation", FORGOTTEN))
    }
}

impl Requested {
    /// Whether the completed turn did compact, without reporting an error.
    pub(super) fn done(&self, params: &Value) -> bool {
        self.compacted && params["turn"]["error"].is_null()
    }

    /// A turn started after the request.
    pub(super) fn seen(&self) -> bool {
        self.candidate.is_some()
    }
}

/// The turn a notification of the thread names.
pub(super) fn named_turn(params: &Value) -> Option<&str> {
    params["turnId"].as_str().or_else(|| params["turn"]["id"].as_str())
}

/// The reply of a CLI that does not know the method.
pub(super) fn unknown_method(error: &RemoteError) -> Option<Failure> {
    let unknown = error.code == -32601
        || error.code == -32600 && error.message.contains("unknown variant");
    unknown.then(|| {
        Failure::new(
            "unsupported_operation",
            "This Codex CLI does not offer compaction. Update the Codex CLI.",
        )
    })
}

pub(super) fn unowned() -> Error {
    Failure::protocol("Codex did not report which turn runs the compaction.").into()
}

impl<'a> Connection<'a> {
    /// After the adoption no other turn may start until this one has ended.
    pub(super) fn refuse_competing(&self, turn: &Turn, method: &str, params: &Value) -> Result<()> {
        if turn.requested.is_none() || turn.ended() {
            return Ok(());
        }
        let other = named_turn(params)
            .is_some_and(|id| turn.native.as_deref() != Some(id) && !self.known.contains(id));
        if other && matches!(method, "turn/started" | "item/started" | "item/completed") {
            return Err(unowned());
        }
        Ok(())
    }

    /// A notification of the thread while the compaction has no turn yet. A
    /// late one of a known turn says nothing.
    pub(super) async fn adopt(&mut self, turn: &mut Turn, method: &str, params: &Value) -> Result<()> {
        let (Some(id), Some(requested)) = (named_turn(params), &mut turn.requested) else {
            return Ok(());
        };
        // Its start makes the candidate known too.
        if requested.candidate.as_deref() != Some(id) && self.known.contains(id) {
            return Ok(());
        }
        if id.len() > TURN_ID_BYTES {
            return Err(unowned());
        }
        match method {
            "turn/started" => {
                if requested.candidate.get_or_insert_with(|| id.to_owned()) != id {
                    return Err(unowned());
                }
            }
            "item/started" | "item/completed" => {
                if method != "item/started"
                    || requested.candidate.as_deref() != Some(id)
                    || params["item"]["type"] != "contextCompaction"
                {
                    return Err(unowned());
                }
                turn.native = Some(id.to_owned());
                turn.start_by = None;
                self.observe_compaction(turn, method, params).await?;
            }
            // The turn ended without the compaction it was started for.
            "turn/completed" if requested.candidate.as_deref() == Some(id) => return Err(unowned()),
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_turns_of_the_chats_own_thread_stay_known() {
        let mut known = KnownTurns::default();
        known.hold("own", "turn/started", "a");
        known.hold("foreign", "turn/started", "b");
        known.settle("own");
        assert!(known.contains("a") && !known.contains("b"));
    }

    #[test]
    fn a_history_that_forgot_a_turn_attributes_nothing_more() {
        let mut known = KnownTurns::default();
        known.remember(&"x".repeat(TURN_ID_BYTES + 1));
        assert!(known.ids.is_empty(), "a long ID is not kept");
        for number in 0..KNOWN_TURNS {
            known.remember(&number.to_string());
        }
        known.remember("0");
        assert!(known.refusal().is_none());
        known.remember("one more");
        assert_eq!(known.refusal().expect("forgot a turn").code, "unsupported_operation");
    }
}
