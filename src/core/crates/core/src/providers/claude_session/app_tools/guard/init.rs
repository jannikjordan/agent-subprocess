//! The `system/init` that opens a turn, and what it has to attest.

use super::*;

impl<'a> Guard<'a> {
    pub(super) fn open_turn(&mut self, frame: &Value) -> Result<Step> {
        if !matches!(self.phase, Phase::Prompted(by) if self.revoked || Instant::now() < by) {
            return Err(
                Failure::protocol("Claude sent a repeated or late app_tools system/init.").into(),
            );
        }
        if self.is_late(frame) {
            return Ok(Step::Late);
        }
        self.check_prompt(frame)?;
        if let Some(proof) = &self.proof {
            proof.own_setup(frame)?;
        }
        let attested = self.attest_init(frame);
        let inventory = self.reported(attested)?;
        let sourced = inventory.mcp_servers.iter().all(|server| server.source.is_some());
        self.whole_origin(sourced)?;
        self.calls.finish_record(frame)?;
        self.phase = Phase::Open;
        if self.revoked {
            self.calls.begin_turn();
        } else {
            self.relay.open_turn(&mut self.calls);
        }
        Ok(Step::Opened(inventory))
    }

    pub(super) fn whole_origin(&self, complete: bool) -> Result<()> {
        match &self.proof {
            Some(proof) if !complete => Err(proof
                .refuse("Claude did not report the whole origin of an app server")
                .into()),
            _ => Ok(()),
        }
    }

    fn attest_init(&mut self, frame: &Value) -> Result<ToolInventory> {
        let inventory = ToolInventory::from_init(frame).ok_or_else(|| {
            Failure::protocol("Claude sent malformed app_tools system/init inventory.")
        })?;
        if !status_matches(&inventory, self.config, true)?
            || !same_names(
                inventory.native_tools.as_deref().unwrap(),
                &self.config.native_tools,
            )
            || ["skills", "slash_commands"].into_iter().any(|extra| {
                frame
                    .get(extra)
                    .is_some_and(|names| !names.as_array().is_some_and(Vec::is_empty))
            })
            || frame["permissionMode"] != "dontAsk"
            || frame["cwd"]
                .as_str()
                .is_none_or(|cwd| platform::simplify(cwd.into()) != self.cwd)
        {
            return Err(mismatch(
                "Claude app_tools system/init contradicts the selected tools, mode or workspace.",
            )
            .into());
        }
        if frame["apiKeySource"] != "none" {
            return Err(Failure::new(
                "subscription_required",
                "Claude app_tools requires subscription authentication.",
            )
            .into());
        }
        let model = frame["model"]
            .as_str()
            .filter(|model| {
                crate::providers::is_model_token(crate::providers::Provider::Claude, model)
            })
            .ok_or_else(codec::invalid)?;
        let previous = self.session.as_ref();
        for expected in [
            self.initial_model.as_deref(),
            self.selection.model.as_deref(),
            previous.map(|(_, model)| model.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if !configured::model_matches(expected, model) {
                return Err(mismatch("Claude reported a different model for app_tools.").into());
            }
        }
        if let (Some(expected), Some(effort)) = (&self.selection.effort, frame.get("effort"))
            && effort != expected
        {
            return Err(mismatch("Claude reported a different effort for app_tools.").into());
        }
        let id = frame["session_id"]
            .as_str()
            .filter(|id| crate::providers::is_session_id(id))
            .ok_or_else(|| codec::invalid_field("system/init.session_id"))?;
        if previous.is_some_and(|(previous, _)| previous != id) {
            return Err(mismatch("Claude reported a different app_tools session ID.").into());
        }
        self.session = Some((id.to_owned(), model.to_owned()));
        Ok(inventory)
    }
}
