//! The state of one turn and its outcome.

use super::*;
use compact::KnownTurns;

#[derive(Default)]
pub(super) struct Turn {
    pub(super) id: u64,
    pub(super) start: Option<RequestId>,
    pub(super) start_by: Option<Instant>,
    pub(super) revoked: Option<oneshot::Receiver<()>>,
    pub(super) native: Option<String>,
    pub(super) outcome: Option<&'static str>,
    pub(super) interrupt: bool,
    pub(super) interrupt_request: Option<RequestId>,
    pub(super) interrupt_ack: bool,
    pub(super) patches: approvals::Patches,
    pub(super) events: events::TurnEvents,
    pub(super) reviews: reviews::Reviews,
    pub(super) answer: Option<answer::Answer>,
    /// A configured turn's classified failure: from a final `error` notification,
    /// then from the failed outcome itself.
    pub(super) failure: Option<Failure>,
    pub(super) early: Vec<Message>,
    pub(super) early_bytes: usize,
    pub(super) usage: Option<ThreadUsage>,
    pub(super) compaction: compaction::Compaction,
    /// Set on a turn that only compacts.
    pub(super) requested: Option<Requested>,
}

impl Turn {
    pub(super) async fn observe_usage(&mut self, params: &Value, events: &ProviderEvents) -> Result<()> {
        if self.matches(params)
            && let Some(summary) = self.usage.as_mut().and_then(|usage| usage.observe(Totals::app_server(params)))
        {
            events.send(ProviderEvent::RunUsage(summary)).await?;
        }
        Ok(())
    }

    pub(super) fn observe_error(&mut self, params: &Value) -> Result<()> {
        if !self.matches(params) {
            return Ok(());
        }
        let retry = params["willRetry"]
            .as_bool()
            .filter(|_| params["error"].is_object())
            .ok_or_else(|| Failure::protocol("Codex returned an invalid turn error."))?;
        if !retry {
            self.failure.get_or_insert_with(|| {
                turn_failure(&params["error"]).unwrap_or_else(|| {
                    Failure::new(
                        "provider_error",
                        "Codex reported a nonretryable turn error.",
                    )
                })
            });
            if self.outcome == Some("completed") {
                return self.check_success(&Value::Null);
            }
        }
        Ok(())
    }

    pub(super) fn check_success(&self, error: &Value) -> Result<()> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone().into());
        }
        if !error.is_null() {
            return Err(Failure::protocol("Codex reported an error on a completed turn.").into());
        }
        Ok(())
    }
    pub(super) async fn revocation(turn: &mut Option<Self>) -> bool {
        match turn.as_mut().and_then(|turn| turn.revoked.as_mut()) {
            Some(revoked) => revoked.await.is_ok(),
            None => std::future::pending().await,
        }
    }

    pub(super) fn matches(&self, params: &Value) -> bool {
        self.native
            .as_ref()
            .is_some_and(|id| params["turnId"] == *id)
    }

    pub(super) fn ended(&self) -> bool {
        self.outcome.is_some()
    }

    pub(super) fn receive(&mut self, message: Message, known: &KnownTurns) -> Result<()> {
        match message {
            // A compaction is acknowledged without its turn, which keeps the limit.
            Message::Response { id, result } if self.requested.is_some() && self.start.as_ref() == Some(&id) => {
                // It acknowledges with nothing; anything else could name another turn.
                if result != json!({}) {
                    return Err(unexpected_response().into());
                }
                self.start = None;
            }
            Message::Error { id, error }
                if self.start.as_ref() == Some(&id)
                    && self.requested.is_some()
                    && compact::unknown_method(&error).is_some() =>
            {
                // A refusal beside a started turn leaves that turn unexplained. Its
                // start may still wait for this reply; a late record of a known
                // turn says nothing.
                let waiting = self.early.iter().any(|early| {
                    matches!(early, Message::Notification { method, params: Some(params) }
                        if (method == "turn/started" || method == "item/started")
                            && compact::named_turn(params).is_none_or(|id| !known.contains(id)))
                });
                if waiting || self.requested.as_ref().is_some_and(compact::Requested::seen) {
                    return Err(compact::unowned());
                }
                self.start = None;
                self.start_by = None;
                self.outcome = Some("failed");
                if let Some(requested) = &mut self.requested {
                    requested.refusal = compact::unknown_method(&error);
                }
            }
            Message::Response { id, result } if self.start.as_ref() == Some(&id) => {
                self.start = None;
                self.start_by = None;
                let native = turn_id(&result)?;
                self.native = Some(native.to_owned());
            }
            Message::Response { id, .. } if self.interrupt_request.as_ref() == Some(&id) => {
                self.interrupt_ack = true;
            }
            Message::Error { id, error }
                if self.interrupt_request.as_ref() == Some(&id)
                    && error.code == -32600
                    && error.message == "no active turn to interrupt" =>
            {
                self.interrupt_ack = true;
            }
            Message::Error { id, error }
                if self.start.as_ref() == Some(&id)
                    || self.interrupt_request.as_ref() == Some(&id) =>
            {
                return Err(remote_failure(&error, None).into());
            }
            _ => return Err(unexpected_response().into()),
        }
        Ok(())
    }

    /// After a configured turn ends, only identical reports are harmless: another
    /// outcome, a changed completed item or a new assistant item fails the run.
    pub(super) async fn ended_notification(
        &mut self,
        method: &str,
        params: &Value,
        events: &ProviderEvents,
    ) -> Result<()> {
        if method == "turn/completed" {
            if self.native.as_deref() == Some(turn_id(params)?) {
                let outcome = turn_outcome(params)?;
                if self.outcome != Some(outcome) {
                    return Err(
                        Failure::protocol("Codex reported conflicting turn completions.").into(),
                    );
                }
                if outcome == "completed" {
                    self.check_success(&params["turn"]["error"])?;
                }
            }
        } else if method == "thread/tokenUsage/updated" {
            self.observe_usage(params, events).await?;
        } else if method == "error" {
            self.observe_error(params)?;
        } else if self.matches(params)
            && let Some(answer) = self.answer.as_mut()
        {
            answer
                .notification(self.id, method, params, events, true)
                .await?;
        }
        Ok(())
    }

    pub(super) fn finished(&self) -> Option<ProviderEvent> {
        if self.interrupt && !self.interrupt_ack {
            return None;
        }
        Some(ProviderEvent::Finished(self.id, self.outcome?))
    }
}

pub(super) fn usage_turn_id(params: &Value) -> Option<&str> {
    params["turnId"].as_str().filter(|id| crate::wire::protocol::is_wire_id(id))
}

pub(in crate::providers::codex_app_server) fn turn_id(value: &Value) -> Result<&str> {
    value["turn"]["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .ok_or_else(|| Failure::protocol("Codex returned an invalid turn ID.").into())
}
