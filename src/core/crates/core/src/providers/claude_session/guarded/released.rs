//! The records after the CLI has the prompt, up to its result.

use super::*;

impl GuardedTurn {
    pub(super) fn released_record(
        &mut self,
        record: &[u8],
        provider_record: impl FnOnce(&[u8]) -> Result<Reply, Failure>,
    ) -> Result<Reply, Failure> {
        // With a key, whatever breaks the proof after the prompt says that the
        // sign-in can no longer be vouched for.
        let key = self.proof.as_ref().filter(|proof| proof.is_of_a_key());
        let broken = |failure: Failure| key.map_or(failure, |proof| proof.refuse(""));
        let invalid = || broken(Failure::protocol("Claude returned an invalid record."));
        // A proven run takes no repeated member.
        let message: Value = match self.proof {
            Some(_) => strict_record(record, MAX_RECORD).map_err(|_| invalid())?,
            None => serde_json::from_slice(record).map_err(|_| invalid())?,
        };
        if let Some(proof) = &self.proof
            && changes_the_session(&message)
        {
            // A changed permission mode or background work: the CLI did it.
            return Err(proof.refuse("Claude changed its session after the prompt").defect());
        }
        // The decoder's closed list has no such record: it is judged here.
        if let Some(proof) = &self.proof
            && proof.lifecycle(&message, &self.prompt_id)?
        {
            return Ok(Reply::Nothing);
        }
        if let Some(compaction) = &mut self.compaction {
            compaction.record(&message, &self.prompt_id);
        }
        if !super::codec::is_activity(&message) {
            return if self.stage == Stage::Finished { Ok(Reply::Nothing) } else { provider_record(record) };
        }
        if self.stage == Stage::Finished || message["type"] == "control_response" {
            let failure = Failure::protocol("Claude continued after the guarded turn.");
            return Err(broken(if self.proof.is_some() { failure.contradicting() } else { failure }));
        }
        // The prompt is already sent. This stops a run that uses an API key,
        // it does not prevent it.
        if message["type"] == "system" && message["subtype"] == "init" {
            // One prompt gets one report. A second one vouches for no key.
            if key.is_some() && self.stage == Stage::Attested {
                return Err(invalid());
            }
            match &self.proof {
                Some(proof) => proof.report(&message)?,
                None if message["apiKeySource"] != "none" => return Err(unverified()),
                None => {}
            }
            self.stage = Stage::Attested;
        }
        // Nothing of a turn is passed on before its report was checked.
        let turn = matches!(
            message["type"].as_str(),
            Some("assistant" | "user" | "stream_event" | "tool_progress")
        );
        if let Some(proof) = &self.proof
            && turn
            && self.stage != Stage::Attested
        {
            return Err(proof.refuse("Claude sent turn data before its report"));
        }
        let answers = message["type"] == "assistant"
            || message["type"] == "result" && message["is_error"] == false;
        if answers && self.stage != Stage::Attested {
            let failure = unverified();
            return Err(broken(if self.proof.is_some() { failure.contradicting() } else { failure }));
        }
        let reply = provider_record(record)?;
        if message["type"] != "result" {
            return Ok(reply);
        }
        self.stage = Stage::Finished;
        Ok(Reply::Close)
    }
}
