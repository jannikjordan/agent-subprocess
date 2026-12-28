//! The approval cards of the driver: showing, answering and resolving them.

use super::*;

/// Name the sub-agent, and execution, that an approval event belongs to.
fn name_agent(data: &mut Value, key: &approval::Key) {
    if let Some(owner) = &key.owner {
        data["agent_id"] = json!(owner.agent_id);
        if let Some(execution) = owner.execution {
            data["execution"] = json!(execution);
        }
    }
}

impl<'a> Session<'a> {
    pub(super) fn approval(&mut self, request: approval::Request) -> Result<()> {
        if let Some(index) = self
            .approvals
            .iter()
            .position(|old| old.request.key.same_native(&request.key))
        {
            self.resolve_approval(index, approval::Outcome::Replaced);
        }
        let turn = request.key.turn;
        let detached = request.key.detached();
        let mut pending = approval::Pending {
            visible: None,
            deadline: self
                .request
                .approval_timeout
                .map(|seconds| deadline_after(seconds, Instant::now())),
            terminal: None,
            answer: None,
            in_flight: false,
            request,
        };
        if self.closing
            || self.startup.is_some()
            || self.interrupt.is_some()
            || !detached && !self.is_active_turn(turn)
            || detached && self.pending_mode.is_some()
            || self
                .turn
                .as_ref()
                .is_some_and(|turn| turn.next_mode.is_some())
        {
            pending.request.discard_action();
            pending.terminal = Some(if self.closing {
                "draining"
            } else {
                "turn_ended"
            });
            self.approvals.push(pending);
            return Ok(());
        }
        let policy = self.request.approval_policy.as_deref();
        let configured_run = self.mode.one_turn().is_some();
        if let Some(policy) = policy {
            pending.request.restrict_policy(policy);
        }
        if configured_run {
            one_turn::restrict_request(&mut pending.request);
        }
        // Without a public refusal choice, settle through the adapter's native denial.
        if (policy.is_some() || configured_run)
            && approval::offered_refusal(&pending.request.preview).is_none()
        {
            pending.terminal = Some("turn_ended");
            self.approvals.push(pending);
            return Ok(());
        }
        if let Err(error) = pending.request.normalize() {
            pending.terminal = Some("draining");
            self.approvals.push(pending);
            return Err(error);
        }
        self.approval_count += 1;
        let id = format!("a{:016x}-{}", self.approval_scope, self.approval_count);
        let mut frame = pending.request.preview.clone();
        frame.as_object_mut().unwrap().remove("_automatic_scope");
        frame["request_id"] = json!(id);
        name_agent(&mut frame, &pending.request.key);
        if self.request.policy_decision {
            let decision = policy.and_then(|_| approval::published_decision(&frame));
            frame[approval::POLICY_DECISION] = json!(decision);
        }
        let shown_turn = self.trees.reassigned_turn(&frame).unwrap_or(turn);
        let frame = self.event_frame("approval_request", Some(shown_turn), frame);
        if let Some(slot) = self.writer.approval_slot() {
            if self.writer.session_event(frame, SessionCapacity::Event) {
                pending.visible = Some((id, slot));
            }
        } else {
            self.writer.count_session_discard(&frame);
        }
        if pending.visible.is_none() {
            pending.terminal = Some("turn_ended");
            self.approvals.push(pending);
            return self.fail_turn_for_backlog();
        }
        self.approvals.push(pending);
        Ok(())
    }

    pub(super) fn approval_reply(&mut self, command: Command, frame: &Map<String, Value>) -> Result<()> {
        let result = (|| {
            let id = approval::reply_id(frame)?;
            let index = self
                .approvals
                .iter()
                .position(|pending| {
                    pending.terminal.is_none()
                        && pending
                            .visible
                            .as_ref()
                            .is_some_and(|(issued, _)| issued == id)
                })
                .ok_or_else(|| approval::rejected("request_not_pending"))?;
            let reply = self.approvals[index].validate_reply(frame)?;
            if self
                .request
                .approval_policy
                .as_deref()
                .is_some_and(|policy| {
                    approval::policy_decision(policy, &self.approvals[index].request)
                        != Some(reply.decision.as_str())
                })
            {
                return Err(approval::rejected("decision_not_offered"));
            }
            if self.request.ephemeral && reply.plan_exit_mode().is_some() {
                return Err(unsupported());
            }
            Ok((index, reply))
        })();
        match result {
            Ok((index, reply)) => {
                self.approvals[index].terminal = Some("answered");
                self.approvals[index].answer = Some((command, Some(reply)));
            }
            Err(error) => self.result(command, Some(&error)),
        }
        Ok(())
    }

    pub(super) fn settle_approvals(&mut self, close: &watch::Receiver<Option<String>>) {
        use approval::Outcome;
        let control = self.control.clone();
        let close_before_commit = close.borrow();
        self.stop.with_reason(|stop| {
            let mut index = 0;
            while let Some(pending) = self.approvals.get_mut(index) {
                if pending.in_flight {
                    index += 1;
                    continue;
                }
                let reason = match pending.terminal {
                    _ if self.closing || stop.is_some() || close_before_commit.is_some() => {
                        "draining"
                    }
                    _ if pending.deadline.is_some_and(|at| Instant::now() >= at) => "timed_out",
                    Some(reason) => reason,
                    None => {
                        index += 1;
                        continue;
                    }
                };
                if self.input_closed {
                    self.resolve_approval(index, Outcome::Unwritable(reason));
                    continue;
                }
                match control.try_reserve() {
                    Ok(permit) => {
                        let mut reply = if reason == "answered" {
                            pending
                                .answer
                                .as_mut()
                                .and_then(|(_, reply)| reply.take())
                                .expect("answer is queued once")
                        } else {
                            pending.request.denial()
                        };
                        reply.credit = pending.request.credit.take();
                        permit.send(Control::Approval(approval::Dispatch {
                            reply,
                            reason,
                            deadline: pending.deadline,
                        }));
                        pending.in_flight = true;
                        #[cfg(debug_assertions)]
                        if let Some((command, _)) = &pending.answer {
                            self.observations.send_if_modified(|state| {
                                state
                                    .record(&command.id, scripted::CommandMilestone::DispatchQueued)
                            });
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(())) => {
                        self.resolve_approval(index, Outcome::Unwritable(reason));
                        continue;
                    }
                    Err(mpsc::error::TrySendError::Full(())) => {}
                }
                index += 1;
            }
        });
    }

    pub(super) fn resolve_approval(&mut self, index: usize, outcome: approval::Outcome) {
        use approval::Outcome;
        let pending = self.approvals.remove(index);
        if let Outcome::PlanAccepted(mode) = outcome
            && let Some(turn) = self
                .turn
                .as_mut()
                .filter(|turn| turn.id == pending.request.key.turn)
        {
            turn.next_mode = Some(mode);
            let deadline = Instant::now() + CONTROL_TIMEOUT;
            turn.deadline = Some(turn.deadline.map_or(deadline, |at| at.min(deadline)));
            self.deny("turn_ended", |_| true);
        }
        let (reason, decision, error) = match outcome {
            Outcome::PlanAccepted(_) => ("answered", Some("accept".into()), None),
            Outcome::Applied(reason, decision) => (
                reason,
                Some(decision),
                (reason != "answered").then(|| approval::rejected("request_not_pending")),
            ),
            Outcome::Gone | Outcome::Replaced => (
                "provider_withdrawn",
                None,
                Some(approval::rejected("request_not_pending")),
            ),
            Outcome::Unwritable(reason) => (
                if reason == "answered" {
                    "draining"
                } else {
                    reason
                },
                None,
                Some(provider_exit()),
            ),
        };
        if let Some(card) = pending.visible {
            self.resolved_card(&pending.request.key, card, reason, decision.clone());
        }
        if let Some((command, _)) = pending.answer {
            self.result(command, error.as_ref());
        }
        // Cancel ends one Codex sub-agent. Claude's interrupt stops the whole tree.
        if decision.as_deref() == Some("cancel")
            && !cancels_one(Some(self.id.provider), &pending.request.key)
        {
            let _ = self.interrupt(None);
        }
    }

    fn resolved_card(
        &mut self,
        key: &approval::Key,
        (id, slot): (String, OwnedSemaphorePermit),
        reason: &str,
        decision: Option<String>,
    ) {
        let mut data = json!({"request_id": id, "reason": reason, "decision": decision});
        name_agent(&mut data, key);
        let turn = self.trees.reassigned_turn(&data).unwrap_or(key.turn);
        self.emit("approval_resolved", Some(turn), data, SessionCapacity::ApprovalEnd(slot));
    }

    /// Before the end of an execution is reported: a card of it that is being
    /// refused is gone for the app. The refusal is still written. An answer that
    /// was already handed to the CLI counts: its receipt resolves the card.
    pub(super) fn retire_cards(&mut self, data: &Value) {
        for index in 0..self.approvals.len() {
            let pending = &mut self.approvals[index];
            let refused = pending.terminal.is_some_and(|reason| reason != "answered")
                // Dispatch takes the reply out of the answer.
                && !matches!(pending.answer, Some((_, None)));
            let ours = pending.request.key.owner.as_ref().is_some_and(|owner| {
                data["agent_id"] == owner.agent_id && data["execution"].as_u64() == owner.execution.map(u64::from)
            });
            if refused && ours && let Some(card) = pending.visible.take() {
                let key = pending.request.key.clone();
                self.resolved_card(&key, card, "provider_withdrawn", None);
            }
        }
    }

    pub(super) fn deny(&mut self, reason: &'static str, when: impl Fn(&approval::Pending) -> bool) {
        for pending in &mut self.approvals {
            if when(pending) {
                pending.terminal = Some(reason);
            }
        }
    }
}
