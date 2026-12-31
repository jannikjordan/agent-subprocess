//! The replies to the guard's own control requests.

use super::*;

impl<'a> Guard<'a> {
    pub(super) fn control_reply(&mut self, frame: &Value, lost: bool) -> Result<Step> {
        if self.control.overdue() {
            self.proven_or_refused()?;
        }
        self.check_overdue(lost)?;
        if let Some(proof) = &self.proof
            && !self.control.delivered()
        {
            return Err(proof.refuse("Claude answered before it had the request").into());
        }
        let reply = self.control.reply(frame);
        if reply.is_err() {
            self.proven_or_refused()?;
        }
        let (subtype, body) = reply?;
        self.reported(check_mode(body))?;
        if subtype == "initialize" {
            self.initial_model = match body.get("model") {
                Some(model) => Some(
                    tool_inventory::label(model)
                        .ok_or_else(codec::invalid)?
                        .to_owned(),
                ),
                None => None,
            };
            if let Some(proof) = &self.proof {
                proof.initialized(body)?;
            }
            self.next_status = Some(Instant::now());
            return Ok(Step::Settled);
        }
        if subtype == "get_settings" {
            self.proof.as_ref().ok_or_else(codec::invalid)?.settings(body)?;
            self.proven = true;
            self.next_status = Some(Instant::now());
            return Ok(Step::Settled);
        }
        let inventory = ToolInventory::from_status(body)
            .ok_or_else(|| Failure::protocol("Claude sent malformed MCP inventory."))?;
        let starting = self.phase == Phase::Starting;
        let connected = self.reported(status_matches(&inventory, self.config, !starting))?;
        // Claude can still omit or null the launch metadata of a pending server.
        if connected {
            let records = body["mcpServers"].as_array().into_iter().flatten();
            for (record, server) in records.zip(&inventory.mcp_servers) {
                self.reported(check_provenance(record, &server.name))?;
                self.whole_origin(complete_provenance(record))?;
            }
        }
        // Claude's own report does not replace the observed handshake.
        if starting && !(connected && self.status_follows_handshake) {
            self.next_status = Some(Instant::now() + self.retry);
            self.retry = (self.retry * 2).min(POLL);
        } else if starting {
            self.phase = Phase::Attested;
            return Ok(Step::Ready(inventory));
        } else if matches!(self.phase, Phase::Prompted(_) | Phase::Open) {
            self.next_status = Some(Instant::now() + POLL);
        }
        Ok(Step::Settled)
    }
}
