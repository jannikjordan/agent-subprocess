//! The server requests that become approvals, or are refused without asking.

use super::*;

impl<'a> Connection<'a> {
    pub(super) async fn server_request(
        &mut self,
        id: RequestId,
        method: &str,
        params: Value,
        turn: Option<&Turn>,
    ) -> Result<()> {
        if self.tracks_agents()
            && params["threadId"].as_str().is_some_and(|thread| thread != self.thread)
        {
            return self.child_request(id, method, params, turn).await;
        }
        let kind = Kind::from_method(method);
        let key = request_key(&id);
        let Some(turn) = turn.filter(|turn| {
            params["threadId"] == self.thread && turn.matches(&params) && !turn.ended()
        }) else {
            // A response containing only a recycled ID can settle the live
            // request. Leave that ID under the confirmed turn's control.
            if self.pending.contains_key(&key) {
                return Ok(());
            }
            self.events.ledger(|ledger| ledger.dropped(&key));
            return self.refuse_request(&id, method, kind, None).await;
        };
        if self.refuse_drift(&id, method, kind, &params, Some(turn)).await? {
            return Ok(());
        }
        let old = self.events.replace_request(self.generation, &key).await?;
        self.pending.remove(&key);
        let Some(kind) = kind.filter(|kind| {
            // Configured runs forward only command and file approvals.
            !self.configured || matches!(kind, Kind::Command | Kind::File)
        }) else {
            self.events.ledger(|ledger| ledger.dropped(&key));
            return self.refuse_request(&id, method, kind, Some(turn)).await;
        };
        self.ask(id, kind, params, None, old, Some(turn)).await
    }

    /// Full access asks only questions. Any other request, of the main agent
    /// or of a sub-agent, shows that the CLI left the mode: refuse and fail.
    pub(super) async fn refuse_drift(
        &mut self,
        id: &RequestId,
        method: &str,
        kind: Option<Kind>,
        params: &Value,
        turn: Option<&Turn>,
    ) -> Result<bool> {
        let drift = self.settings.mode == PermissionMode::FullAccess
            && (kind.is_some_and(|kind| kind != Kind::Question)
                || approvals::mcp_tool_approval(method, params));
        if !drift {
            return Ok(false);
        }
        // Revoke before waiting for a recycled RPC ID's pending write.
        self.events.stop_grants(u64::MAX);
        let key = request_key(id);
        self.events.replace_request(self.generation, &key).await?;
        self.pending.remove(&key);
        self.refuse_request(id, method, kind, turn).await?;
        self.events
            .send(ProviderEvent::Failed(
                AttestationRefusal::ActionApproval.failure(),
            ))
            .await?;
        Ok(true)
    }

    pub(super) async fn refuse_request(
        &mut self,
        id: &RequestId,
        method: &str,
        kind: Option<Kind>,
        turn: Option<&Turn>,
    ) -> Result<()> {
        if let Some(kind) = kind {
            return self
                .writer
                .respond(id, kind.refusal())
                .map_err(write_failure);
        }
        match method {
            approvals::ELICITATION => self.writer.respond(id, json!({"action":"decline"})),
            approvals::DYNAMIC => self
                .writer
                .respond(id, json!({"contentItems":[],"success":false})),
            _ => self.writer.method_not_found(id),
        }
        .map_err(write_failure)?;
        self.unsupported(method, turn).await
    }

    pub(super) async fn withdraw(&mut self, key: &str) -> Result<bool> {
        if self.pending.remove(key).is_none() {
            return Ok(false);
        }
        Ok(!self
            .events
            .withdraw_requests(self.generation, |request| request == key)
            .await?
            .is_empty())
    }

    pub(super) async fn unsupported(&mut self, method: &str, turn: Option<&Turn>) -> Result<()> {
        let data = json!({"reason":"unsupported_request","method":method});
        let event = match turn {
            Some(turn) => ProviderEvent::Event(turn.id, "notice".into(), data),
            None => ProviderEvent::SessionEvent("notice", data),
        };
        self.events.send(event).await?;
        Ok(())
    }

    pub(super) async fn patch_notification(
        &mut self,
        patches: &mut approvals::Patches,
        thread: Option<&str>,
        method: &str,
        params: &Value,
    ) -> Result<()> {
        let Some((id, patch)) = approvals::patch_frame(method, params) else {
            return Ok(());
        };
        let Some(id) = id.as_str().filter(|id| crate::wire::protocol::is_wire_id(id)) else {
            return Ok(());
        };
        if method == "item/started" {
            patches.start(id, patch, file_scope::is_closed(params));
        } else {
            patches.update(id, method, patch);
        }
        // A later patch cannot be authorized by an approval for the old preview.
        let changed = self
            .events
            .withdraw_requests(self.generation, |key| {
                self.pending
                    .get(key)
                    .is_some_and(|pending| {
                        pending.item == id
                            && pending.kind == Kind::File
                            && pending.thread.as_deref() == thread
                    })
            })
            .await?;
        for key in changed {
            self.events.ledger(|ledger| ledger.dropped(&key));
            let pending = self.pending.remove(&key).expect("live native patch");
            self.writer
                .respond(&pending.id, Kind::File.refusal())
                .map_err(write_failure)?;
        }
        Ok(())
    }
}

pub(super) fn request_key(id: &RequestId) -> String {
    id.to_json().to_string()
}
