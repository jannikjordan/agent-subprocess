//! A turn that only compacts. The CLI's reply names no turn, so the turn is the
//! first one the thread starts after the request whose first item is the
//! compaction. Anything else leaves its owner unknown and ends the connection.

use super::*;

/// How many native turn IDs are remembered.
const KNOWN_TURNS: usize = 256;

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

/// The native turns this connection has seen, the latest ones only.
#[derive(Default)]
pub(super) struct KnownTurns(VecDeque<String>);

impl KnownTurns {
    pub(super) fn remember(&mut self, id: &str) {
        if !self.contains(id) {
            if self.0.len() == KNOWN_TURNS {
                self.0.pop_front();
            }
            self.0.push_back(id.to_owned());
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|known| known == id)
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

fn unowned() -> Error {
    Failure::protocol("Codex did not report which turn runs the compaction.").into()
}

impl<'a> Connection<'a> {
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
