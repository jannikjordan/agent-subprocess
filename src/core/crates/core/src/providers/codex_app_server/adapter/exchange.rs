//! Requests and replies of one connection, and what every message is checked for.

use super::*;
use crate::rules::run_rules::table;

impl<'a> Connection<'a> {
    pub(super) async fn call(
        &mut self,
        method: &'static str,
        params: Value,
        startup: Instant,
        resume: Option<&str>,
    ) -> Result<Value> {
        process::check_deadline(startup)?;
        let deadline = startup.min(Instant::now() + CONTROL_TIMEOUT);
        let window = !params["config"]["model_context_window"].is_null();
        let pending = self.request(method, params)?;
        timeout_at(deadline, self.wait_for_response(method, &pending))
            .await
            .map_err(|_| {
                if deadline == startup {
                    exchange_failure(method, ExchangeError::Timeout)
                } else {
                    control_timeout()
                }
            })??
            .map_err(|error| {
                if method == "thread/read" {
                    AttestationRefusal::Locality.failure().into()
                } else if window && error.message.contains("model_context_window") {
                    Failure::unsupported(table::CHAT_CONTEXT_WINDOW_REFUSED).into()
                } else {
                    remote_failure(&error, resume).into()
                }
            })
    }

    pub(super) async fn wait_for_response(
        &mut self,
        method: &'static str,
        pending: &RequestId,
    ) -> Result<std::result::Result<Value, RemoteError>> {
        loop {
            let message = self.receive(method).await?;
            self.observe_settings(&message)?;
            match message {
                Message::Response { id, result } if &id == pending => return Ok(Ok(result)),
                Message::Error { id, error } if &id == pending => return Ok(Err(error)),
                Message::Request { id, method, params } => {
                    self.server_request(id, &method, params.unwrap_or(Value::Null), None)
                        .await?;
                }
                Message::Notification { method, params: Some(params) } => {
                    self.observe_idle_usage(&method, &params);
                }
                Message::Notification { .. } => {}
                _ => return Err(exchange_failure(method, ExchangeError::UnexpectedResponse).into()),
            }
        }
    }

    pub(super) fn request(&mut self, method: &'static str, params: Value) -> Result<RequestId> {
        self.writer
            .request(method, params)
            .map_err(|error| exchange_failure(method, ExchangeError::Write(error)).into())
    }

    pub(super) async fn receive(&mut self, stage: &'static str) -> Result<Message> {
        loop {
            let mut message = rpc::receive_raw(&mut self.reader, &mut self.writer)
                .await
                .and_then(|frame| frame.ok_or(ExchangeError::Eof))
                .map_err(|error| exchange_failure(stage, error))?;
            if matches!(&message, Message::Response { id, .. } | Message::Error { id, .. }
                if self.expired_probe.as_ref() == Some(id))
            {
                self.expired_probe = None;
                continue;
            }
            self.observe_account(&message);
            approvals::cap_permission_request(&mut message);
            return Ok(message);
        }
    }

    /// Collect account evidence for a chat result. A chat accepts any account,
    /// so nothing here refuses or delays it. Configured runs check their own.
    fn observe_account(&mut self, message: &Message) {
        if self.configured {
            return;
        }
        match self.chat_account.consistent(message, &self.thread) {
            Some(true) => self.confirm_account(),
            Some(false) => self.events.account(crate::account::auth::Evidence::revoke),
            None => {}
        }
    }

    pub(super) fn confirm_account(&self) {
        if self.chat_account.openai_route && let Some(plan) = &self.chat_account.plan {
            self.events.account(|account| account.confirm(Some(plan)));
        }
    }

    pub(super) fn observe_settings(&mut self, message: &Message) -> std::result::Result<(), Failure> {
        if let Some(plan) = &self.account_plan {
            account_drift(plan, message)?;
        }
        let expected = self.settings.resume_id.as_deref().unwrap_or(&self.thread);
        if let Message::Notification {
            method,
            params: Some(params),
        } = message
            && method == SETTINGS_UPDATED
            && let Some(thread) = params["threadId"].as_str().filter(|id| is_session_id(id))
            && (expected.is_empty() || expected == thread)
            && let Err(error) = self.settings.attest_update(&params["threadSettings"])
        {
            if !self.thread.is_empty() {
                return Err(error.failure());
            }
            if self.early_settings.len() == 32 && !self.early_settings.contains_key(thread) {
                return Err(Failure::protocol(
                    "Too many Codex settings reports before open.",
                ));
            }
            self.early_settings
                .entry(thread.to_owned())
                .or_insert(error);
        }
        Ok(())
    }

    pub(super) fn drifted(&self) -> bool {
        self.events.grants_stopped(u64::MAX)
    }
}
