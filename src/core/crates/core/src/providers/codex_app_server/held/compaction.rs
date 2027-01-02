//! The one turn of `compact()`. The reply to `thread/compact/start` names no
//! turn, so the turn is the first that the thread starts after the reply, and it
//! holds the compaction and nothing else. Anything else proves nothing.

use super::*;
use crate::rules::compact::not_compacted;

/// What the compaction turn has shown so far.
#[derive(Default)]
pub(super) struct Compaction {
    /// Codex took the request.
    acknowledged: bool,
    /// The ID of the compaction item that started.
    item: Option<String>,
    /// That item completed.
    completed: bool,
    /// The turn completed after it.
    pub(super) done: bool,
}

fn failed() -> Failure {
    not_compacted(Provider::Codex, false)
}

impl<R: Route> HeldTurn<R> {
    /// The reply to `thread/compact/start` is empty.
    pub(super) fn acknowledged(&mut self, result: &Value) -> Result<(), Failure> {
        if *result != json!({}) {
            return Err(failed());
        }
        self.compaction.acknowledged = true;
        Ok(())
    }

    /// A notification after the request to compact.
    pub(super) fn compaction_notification(
        &mut self,
        method: &str,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<Reply, Failure> {
        let in_thread = params["threadId"] == self.thread;
        let in_turn = in_thread && self.turn.as_ref().is_some_and(|turn| params["turnId"] == *turn);
        match method {
            "turn/started" => {
                if !in_thread || !self.compaction.acknowledged || self.turn.is_some() {
                    return Err(failed());
                }
                self.bind(params)?;
            }
            "item/started" | "item/completed" if in_turn => self.compaction_item(method, params)?,
            method if method.starts_with("item/") => return Err(failed()),
            "error" if in_turn => {
                publish(TurnUpdate::ApiStatus(http_status(&params["error"])))?;
                if params["willRetry"] == false {
                    let failure = self.route.turn_error(&params["error"]).unwrap_or_else(failed);
                    self.turn_error.get_or_insert(failure);
                }
            }
            "turn/completed" => return self.compaction_completed(params, publish),
            _ => {}
        }
        Ok(Reply::Nothing)
    }

    /// One start and one completion of the same compaction item.
    fn compaction_item(&mut self, method: &str, params: &Value) -> Result<(), Failure> {
        let item = &params["item"];
        let id = item["id"].as_str().filter(|id| !id.is_empty()).ok_or_else(failed)?;
        let seen = &mut self.compaction;
        let expected = match method {
            "item/started" => seen.item.is_none(),
            _ => seen.item.as_deref() == Some(id) && !seen.completed,
        };
        match item["type"].as_str() {
            Some("contextCompaction") if expected => {}
            Some("contextCompaction" | "userMessage" | "reasoning" | "agentMessage" | "hookPrompt") => {
                return Err(failed());
            }
            // Anything else is a tool, which the mode has none of.
            _ => return Err(foreign_tool()),
        }
        seen.item = Some(id.to_owned());
        seen.completed = method == "item/completed";
        Ok(())
    }

    fn compaction_completed(
        &mut self,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<Reply, Failure> {
        if params["threadId"] != self.thread {
            // A result of another thread is a shown mismatch, a missing ID is not.
            let reported = params["threadId"].as_str();
            return Err(failed().differing_chat(reported, Some(&self.thread)));
        }
        let bound = self.turn.as_deref().is_some_and(|turn| turn_id(params).is_ok_and(|id| id == turn));
        if self.stage == Stage::Finished || !bound || !self.delivered.load(Ordering::Acquire) {
            return Err(failed());
        }
        let error = &params["turn"]["error"];
        let outcome = turn_outcome(params).map_err(Error::into_failure)?;
        let known = self.turn_error.take();
        self.stage = Stage::Finished;
        if outcome != "completed" || known.is_some() || !error.is_null() {
            publish(TurnUpdate::ApiStatus(http_status(error)))?;
            let failure = self.route.turn_error(error).or(known).unwrap_or_else(failed);
            publish(TurnUpdate::Failed(failure))?;
        } else if self.compaction.completed {
            self.compaction.done = true;
            publish(TurnUpdate::Answered(None))?;
        } else {
            return Err(failed());
        }
        Ok(Reply::Close)
    }
}
