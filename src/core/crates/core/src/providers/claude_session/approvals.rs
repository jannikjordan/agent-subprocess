//! The control requests that become approvals, or are refused without asking.

use super::checked::Checked;
use super::*;

impl<'a> Connection<'a> {
    async fn refuse_unsupported(&mut self, id: &str, method: &str) -> Result<()> {
        self.send(codec::deny(id, None, false))?;
        self.report_unsupported(method).await
    }

    pub(super) async fn report_unsupported(&mut self, method: &str) -> Result<()> {
        let notice = json!({"reason":"unsupported_request", "method":method});
        let event = self.turn.as_ref().map_or_else(
            || ProviderEvent::SessionEvent("notice", notice.clone()),
            |turn| ProviderEvent::Event(turn.id, "notice".into(), notice.clone()),
        );
        self.events.send(event).await?;
        Ok(())
    }

    /// This process ends or interrupts: refuse what is not shown.
    pub(super) async fn refuse_all(&mut self) -> Result<()> {
        self.attest_by = None;
        self.events.ledger(|ledger| ledger.refuse_unshown());
        self.sweep().await
    }

    /// Answer every request that got neither a card nor an answer yet.
    pub(super) fn refuse_asked(&mut self) {
        self.drop_held(None);
        for frame in std::mem::take(&mut self.asked).into_values() {
            if let Some(id) = frame["request_id"].as_str() {
                // A closed pipe leaves nothing to answer.
                let _ = self.send(codec::deny(id, None, false));
            }
        }
    }

    async fn publish(&mut self, id: String, mut approval: Approval) -> Result<()> {
        // A turn of the CLI's own cannot be followed by another mode.
        let own = self.turns.cli_turn() == Some(approval.request.key.turn);
        if approval.request.preview["kind"] == "plan_exit" && (own || self.can_reopen().is_none()) {
            approval.request.preview["decisions"] = json!(["deny"]);
        }
        if self.attested
            && self.verification.is_none()
            && let (Some(workspace), Some(policy), Some(thread), Some(turn)) = (
                self.workspace.as_ref(),
                self.settings.configured.as_ref(),
                self.native_id.as_deref(),
                self.turn.as_ref(),
            )
        {
            approval.qualify(&file_scope::Context {
                workspace,
                screen: &policy.screen,
                thread,
                prompt: &turn.prompt_id,
                mode: &self.settings.mode,
                generation: self.settings.generation,
                turn: turn.id,
            });
        }
        let ticket = approval.request.key.ticket;
        match self.events.publish(approval.request).await {
            Ok(true) => {
                self.pending.insert(id, approval.input);
                Ok(())
            }
            Ok(false) => {
                if let Some(ticket) = ticket {
                    self.events.ledger(|ledger| ledger.answered(ticket, false));
                }
                self.deny_asked(ticket, &id)
            }
            Err(error) => {
                self.deny_asked(ticket, &id)?;
                Err(error.into())
            }
        }
    }

    /// Refuse a request taken out of `asked`. It goes back when its answer
    /// cannot be queued.
    fn deny_asked(&mut self, ticket: Option<u64>, id: &str) -> Result<()> {
        let queued = self.send(codec::deny(id, None, false));
        if let Some(ticket) = ticket.filter(|_| queued.is_err()) {
            self.asked.insert(ticket, json!({"request_id": id}));
        }
        queued
    }

    /// Show the request behind a ticket as a card.
    pub(super) async fn show(
        &mut self,
        id: String,
        ticket: u64,
        turn: u64,
        owner: Option<Owner>,
    ) -> Result<()> {
        let Some(mut frame) = self.asked.remove(&ticket) else {
            return Ok(());
        };
        let data = &mut frame["request"];
        let tool = data["tool_name"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_default();
        let generation = self.settings.generation;
        let approval = Approval::new(generation, turn, &id, owner, Some(ticket), data, &tool)
            .or_else(|error| {
                self.deny_asked(Some(ticket), &id)?;
                Err(error)
            })?;
        self.publish(id, approval).await
    }

    pub(super) async fn withdraw(&mut self, id: &str) -> Result<()> {
        for id in self
            .events
            .withdraw_requests(self.settings.generation, |request| request == id)
            .await?
        {
            self.pending.remove(&id);
        }
        Ok(())
    }

    /// The CLI uses this ID anew: no earlier request of it may be answered.
    pub(super) async fn retire_request(&mut self, id: &str) -> Result<Replacement> {
        let replacement = self
            .events
            .replace_request(self.settings.generation, id)
            .await?;
        self.pending.remove(id);
        self.events.ledger(|ledger| ledger.dropped(id));
        Ok(replacement)
    }

    /// Hand a new request to the ledger; the next sweep shows or refuses it.
    /// `unclear` says that nobody knows yet whose turn it was asked in.
    pub(super) async fn approval(
        &mut self,
        frame: Checked,
        closing: bool,
        unclear: bool,
    ) -> Result<()> {
        let id = codec::id(&frame["request_id"])?.to_owned();
        // A committed reply on the same ID makes the replacement ambiguous.
        let answered = frame.delivered();
        let mut frame = frame.into_frame();
        let data = &mut frame["request"];
        let method = data["subtype"]
            .as_str()
            .filter(|name| crate::wire::protocol::is_wire_id(name))
            .unwrap_or("control_request")
            .to_owned();
        let tool = data["tool_name"].as_str().filter(|tool| {
            !tool.is_empty() && (*tool != "ExitPlanMode" || self.settings.mode == "plan")
        });
        let Some(tool) = tool.filter(|_| method == "can_use_tool").map(str::to_owned) else {
            return self.refuse_unsupported(&id, &method).await;
        };
        let tracked = data["agent_id"]
            .as_str()
            .filter(|_| self.tracks_agents())
            .map(str::to_owned);
        // Only the main agent can leave plan mode.
        if tracked.is_some()
            && self.settings.child_requests != ChildRequests::AsBefore
            && tool == "ExitPlanMode"
        {
            return self.refuse_unsupported(&id, "can_use_tool").await;
        }
        // Only a sub-agent the app can tell apart outlives the running turn.
        let apart = tracked.is_some() && self.settings.child_requests != ChildRequests::AsBefore;
        let running = self
            .turn
            .as_ref()
            .is_some_and(|turn| turn.outcome.is_none() && turn.interrupt.is_none())
            || self.turns.cli_turn().is_some();
        if self.failed || closing || !(apart || running) {
            return self.send(codec::deny(&id, None, false));
        }
        let asker = tracked.as_deref().map(|agent| Asker {
            agent,
            execution: None,
        });
        let ticket = self
            .events
            .ledger(|ledger| ledger.asked(&id, asker, answered, Instant::now()));
        let placed = match ticket {
            Ok(ticket) => {
                self.asked.insert(ticket, frame);
                // Before the sweep, which can end the unclear part.
                if unclear {
                    self.turns.bound.push(ticket);
                }
                Ok(())
            }
            Err(failure) => {
                self.send(codec::deny(&id, None, false))?;
                Err(failure)
            }
        };
        // Also after an error: an earlier request of this ID still gets its end.
        self.sweep().await?;
        Ok(placed?)
    }
}
