//! The records of the open turn, and which turn a record belongs to.

use super::*;

impl<'a> Guard<'a> {
    pub(super) fn record(&mut self, kind: &str, frame: &Value, replies: &mut Vec<Value>) -> Result<Step> {
        let result = kind == "result";
        let before_init = matches!(self.phase, Phase::Prompted(_));
        let failed_before_init = before_init && self.revoked && result && frame["is_error"] == true;
        if result && self.deadline.is_none() {
            codec::id(&frame["uuid"]).map_err(|_| codec::invalid_field("result.uuid"))?;
        }
        if (result || frame.get("session_id").is_some())
            && self
                .session
                .as_ref()
                .is_some_and(|(session, _)| frame["session_id"] != **session)
        {
            return Err(mismatch("Claude reported a contradictory app_tools session ID.").into());
        }
        let late = self.is_late(frame);
        if !late {
            self.check_prompt(frame)?;
            if let Some((_, model)) = &self.session {
                self.check_selection(frame, model)?;
            }
        }
        if late || self.phase == Phase::Ended || before_init && !result {
            self.calls.expire(frame, self.config)?;
            return Ok(Step::Late);
        }
        if self.phase != Phase::Open && !failed_before_init {
            return Err(Failure::protocol(
                "Claude sent turn data before valid app_tools system/init.",
            )
            .into());
        }
        if result {
            if !frame["session_id"]
                .as_str()
                .is_some_and(crate::providers::is_session_id)
            {
                return Err(codec::invalid_field("result.session_id").into());
            }
            replies.extend(self.relay.end_turn(&mut self.calls, self.events));
        }
        self.calls.observe(frame, self.config, self.events)?;
        replies.extend(self.relay.reconcile(&mut self.calls, self.events));
        if result {
            self.calls.finish_record(frame)?;
            self.phase = Phase::Ended;
            self.next_status = None;
        }
        Ok(Step::Record)
    }

    pub(super) fn check_prompt(&self, frame: &Value) -> Result<()> {
        if codec::prompt_match(frame, &self.prompt) == Some(false) {
            return Err(mismatch("Claude reported a contradictory app_tools prompt ID.").into());
        }
        Ok(())
    }

    /// Explicit attribution must agree with the open turn. A streamed message continuation
    /// also needs a message start in this turn. An otherwise valid record with
    /// no reference to an earlier turn cannot be distinguished from fresh output.
    pub(super) fn is_late(&self, frame: &Value) -> bool {
        let earlier = |id: &Value| {
            id.as_str()
                .is_some_and(|id| id != self.prompt && self.calls.seen(id))
        };
        earlier(&frame["user_message_uuid"])
            || frame["user_message_uuids"].as_array().is_some_and(|ids| {
                ids.iter().any(earlier) && !ids.iter().any(|id| *id == *self.prompt)
            })
            || self.calls.is_late(frame, self.deadline.is_none())
    }

    fn check_selection(&self, frame: &Value, model: &str) -> Result<()> {
        let models = [
            frame.get("model"),
            frame["message"].get("model"),
            frame["event"]["message"].get("model"),
        ];
        if models.into_iter().flatten().any(|reported| {
            // The CLI writes its own error messages without asking a model.
            reported != "<synthetic>"
                && !reported
                    .as_str()
                    .is_some_and(|reported| configured::model_matches(model, reported))
        }) || frame
            .get("effort")
            .zip(self.selection.effort.as_deref())
            .is_some_and(|(reported, expected)| reported != expected)
        {
            return Err(
                mismatch("Claude reported a contradictory app_tools model or effort.").into(),
            );
        }
        Ok(())
    }
}
