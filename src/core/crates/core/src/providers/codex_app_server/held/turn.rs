//! What a held turn does with what Codex says once the turn has begun.

use super::*;

impl<R: Route> HeldTurn<R> {
    /// Codex can hand a thread to another model, which also has to take images.
    pub(super) fn reroute(
        &mut self,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let row = params["toModel"].as_str().and_then(|model| self.catalog.input(Some(model)));
        publish(TurnUpdate::Rerouted(row.map(|row| row.model.clone())))?;
        if !row.is_some_and(|row| !R::NEEDS_IMAGES || row.images) {
            return Err(Failure::protocol(if R::NEEDS_IMAGES {
                "Codex switched to a model that is not listed with image input."
            } else {
                "Codex switched to a model that is not listed."
            }));
        }
        Ok(())
    }

    /// Bind the only turn of the thread, named by the reply or by its start.
    pub(super) fn bind(&mut self, value: &Value) -> Result<(), Failure> {
        let id = turn_id(value).map_err(Error::into_failure)?;
        match &self.turn {
            Some(turn) if turn == id => {}
            Some(_) => return Err(other_turn()),
            None => {
                self.answer = Some(CodexTurnAnswer::new(&self.thread, id)?);
                self.turn = Some(id.to_owned());
            }
        }
        Ok(())
    }

    pub(super) fn turn_notification(
        &mut self,
        method: &str,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<Reply, Failure> {
        if self.route.compacts() {
            return self.compaction_notification(method, params, publish);
        }
        let in_turn = params["threadId"] == self.thread
            && self.turn.as_ref().is_some_and(|turn| params["turnId"] == *turn);
        match method {
            "turn/started" => {
                if params["threadId"] != self.thread {
                    return Err(other_turn());
                }
                self.bind(params)?;
                publish(TurnUpdate::Started)?;
            }
            "item/started" | "item/completed" => self.item(method, params)?,
            "item/agentMessage/delta" if self.route.streams() => {
                if !in_turn {
                    return Err(other_turn());
                }
                self.delta(params, publish)?;
            }
            "thread/tokenUsage/updated" if in_turn => {
                let totals = Totals::app_server(params);
                if let Some(usage) = self.usage.as_mut().and_then(|usage| usage.observe(totals)) {
                    publish(TurnUpdate::Usage(usage.current))?;
                }
            }
            "error" if in_turn => {
                publish(TurnUpdate::ApiStatus(http_status(&params["error"])))?;
                if params["willRetry"] == false {
                    let failure = self.route.turn_error(&params["error"]).unwrap_or_else(turn_failed);
                    self.turn_error.get_or_insert(failure);
                }
            }
            "turn/completed" => return self.complete(params, publish),
            _ => {}
        }
        Ok(Reply::Nothing)
    }

    /// Publish the live text of one delta, if its message is known to be the
    /// answer. A new message replaces what is shown instead of extending it.
    fn delta(
        &mut self,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let finished = self.stage == Stage::Finished;
        let answer = self.answer.as_ref().ok_or_else(unexpected_response)?;
        let Some((item, text)) = answer.delta(params, finished)? else {
            return Ok(());
        };
        if !answer.declared_final(item) {
            return Ok(());
        }
        // Until Codex answers `turn/start`, its turn ID can still be refuted.
        let restart = starts_another(&mut self.shown, item);
        if self.pending.is_some() {
            // Nothing was shown yet, so a new message just replaces the text.
            if restart {
                self.held_text.clear();
            }
            check_answer_bytes(self.held_text.len() + text.len(), MAX_ANSWER_BYTES)?;
            self.held_text.push_str(text);
            return Ok(());
        }
        if restart {
            publish(TurnUpdate::Restart)?;
        }
        publish(TurnUpdate::Delta(text.to_owned()))
    }

    /// Codex still reports a compacted turn as completed, so the item decides.
    /// Every item belongs to this turn before anything else looks at it.
    pub(super) fn item(&mut self, method: &str, params: &Value) -> Result<(), Failure> {
        let kind = params["item"]["type"].as_str();
        let taken = self.route.takes(kind);
        if !taken {
            match kind {
                Some("userMessage" | "reasoning" | "agentMessage" | "hookPrompt") => {}
                Some("contextCompaction") => {
                    return Err(Failure::protocol(
                        "Codex compacted the conversation, which can drop the images.",
                    ));
                }
                _ => {
                    return Err(foreign_tool());
                }
            }
        }
        let finished = self.stage == Stage::Finished;
        let answer = self.answer.as_mut().ok_or_else(unexpected_response)?;
        let id = params["item"]["id"].as_str().unwrap_or_default();
        // Live text went by the phase Codex first named, so it has to stay.
        let named = self.route.streams().then(|| answer.phase(id).map(str::to_owned)).flatten();
        // A side message is bound like any item, but not as answer text.
        let side = self.route.side_message(&params["item"]);
        let replay = if side {
            let mut note = params.clone();
            note["item"]["type"] = json!("sideMessage");
            answer.observe(method, &note, finished)?
        } else {
            answer.observe(method, params, finished)?
        };
        if named.is_some_and(|named| answer.phase(id) != Some(named.as_str())) {
            return Err(Failure::protocol("Codex changed the phase of an assistant item."));
        }
        if taken {
            return self.route.item(method, params, finished);
        }
        if side {
            return self.side_note(method, params, finished);
        }
        if kind == Some("agentMessage") && !replay {
            let bytes = params["item"]["text"].as_str().map_or(0, str::len);
            check_answer_bytes(bytes, MAX_ANSWER_BYTES - self.answer_bytes)?;
            self.answer_bytes += bytes;
        }
        if kind == Some("hookPrompt")
            && let Some(turn) = &self.turn
        {
            // A managed stop hook continues the turn, so its last answer counts.
            self.answer = Some(CodexTurnAnswer::new(&self.thread, turn)?);
        }
        Ok(())
    }

    /// The answer ledger does not tell a repeated side message from a new one,
    /// so after the turn only an identical completion is accepted.
    pub(super) fn side_note(&mut self, method: &str, params: &Value, finished: bool) -> Result<(), Failure> {
        let id = params["item"]["id"].as_str().filter(|id| !id.is_empty())
            .ok_or_else(|| Failure::protocol("Codex sent a message without an ID."))?;
        let seen = self.hasher.hash_one(params["item"].to_string());
        let completed = method == "item/completed";
        if finished && !(completed && self.side_notes.get(id) == Some(&seen)) {
            return Err(Failure::protocol("Codex sent a message after the turn ended."));
        }
        if completed {
            self.side_notes.insert(id.to_owned(), seen);
        }
        Ok(())
    }

    pub(super) fn complete(
        &mut self,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<Reply, Failure> {
        if self.stage == Stage::Finished {
            return Err(unexpected_response());
        }
        // A result of another thread is a shown mismatch, a missing ID is not.
        if params["threadId"] != self.thread {
            let reported = params["threadId"].as_str();
            return Err(unexpected_response().differing_chat(reported, Some(&self.thread)));
        }
        self.bind(params)?;
        let confirmed = self.pending.is_none() && self.delivered.load(Ordering::Acquire);
        if R::CONFIRMS_DELIVERY && !confirmed {
            return Err(unexpected_response());
        }
        let error = &params["turn"]["error"];
        let outcome = turn_outcome(params).map_err(Error::into_failure)?;
        let known = self.turn_error.take();
        self.stage = Stage::Finished;
        if outcome != "completed" || known.is_some() || !error.is_null() {
            publish(TurnUpdate::ApiStatus(http_status(error)))?;
            let failure = self.route.turn_error(error).or(known).unwrap_or_else(turn_failed);
            publish(TurnUpdate::Failed(failure))?;
            return Ok(Reply::Close);
        }
        self.route.completed()?;
        let answer = self.answer.as_ref().ok_or_else(unexpected_response)?;
        let text = answer.final_text()?.map(str::to_owned);
        if let Some(usage) = self.usage.as_mut().and_then(ThreadUsage::complete) {
            publish(TurnUpdate::Usage(usage.current))?;
        }
        // Live text without a final answer must not stay on display.
        if text.is_none() && self.shown.is_some() {
            publish(TurnUpdate::Restart)?;
        }
        publish(TurnUpdate::Answered(text))?;
        Ok(Reply::Close)
    }
}
