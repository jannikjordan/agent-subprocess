//! What the CLI's messages do to the turn.

use super::*;
use crate::providers::{session_events, turn_failed};

impl<'a> Connection<'a> {
    pub(super) async fn handle(&mut self, message: Message, turn: Option<&mut Turn>) -> Result<()> {
        self.handle_message(message, turn).await?;
        self.report_context().await
    }

    async fn handle_message(&mut self, message: Message, mut turn: Option<&mut Turn>) -> Result<()> {
        if !self.drifted()
            && let Err(error) = self.observe_settings(&message)
        {
            self.events.send(ProviderEvent::Failed(error)).await?;
            #[cfg(debug_assertions)]
            if let Some(dir) = crate::base::hooks::exit_gate_directory("codex-turn-write") {
                let _ = crate::base::hooks::touch(&dir.join("revoked"));
            }
            if let Some(turn) = turn {
                for early in std::mem::take(&mut turn.early) {
                    if matches!(early, Message::Request { .. }) {
                        self.handle_confirmed(early, None).await?;
                    } else {
                        turn.early.push(early);
                    }
                }
            }
            return Ok(());
        }
        if self.drifted() && matches!(message, Message::Request { .. }) {
            return self.handle_confirmed(message, None).await;
        }
        if let Some(turn) = turn.as_deref_mut().filter(|turn| turn.start.is_some()) {
            let early = match &message {
                Message::Request {
                    method,
                    params: Some(params),
                    id,
                } if params["threadId"] == self.thread => {
                    Some(params.to_string().len() + method.len() + id.to_json().to_string().len())
                }
                Message::Notification {
                    method,
                    params: Some(params),
                } if params["threadId"] == self.thread
                    && !matches!(
                        method.as_str(),
                        "thread/name/updated" | SETTINGS_UPDATED | reviews::WARNING
                    )
                    && reviews::Phase::from_method(method).is_none_or(|phase| {
                        self.settings.mode == PermissionMode::AutoReview
                            && phase.keep_early(params, &turn.early)
                    }) =>
                {
                    Some(params.to_string().len() + method.len())
                }
                _ => None,
            };
            if let Some(bytes) = early {
                turn.early_bytes += bytes;
                if turn.early_bytes > 2 * 1024 * 1024 || turn.early.len() == 32 {
                    return Err(
                        Failure::protocol("Too many Codex events before turn start.").into(),
                    );
                }
                turn.early.push(message);
                return Ok(());
            }
        }
        self.handle_confirmed(message, turn.as_deref_mut()).await?;
        if let Some(turn) = turn.filter(|turn| turn.start.is_none()) {
            if let Some(native) = turn.native.as_deref() {
                self.root_starts(native, turn.id);
            }
            for message in std::mem::take(&mut turn.early) {
                self.handle_confirmed(message, Some(turn)).await?;
            }
        }
        Ok(())
    }

    /// Keep how full the thread is. A replay after a resume counts too.
    fn observe_context(&mut self, method: &str, params: &Value) {
        if method == "thread/tokenUsage/updated"
            && !self.stale_window
            && params["threadId"] == self.thread
            && let Some(readings) = &mut self.context
        {
            readings.observe(context::Reading::codex(params));
        }
    }

    pub(super) async fn report_context(&mut self) -> Result<()> {
        if let Some(data) = self.context.as_mut().and_then(context::Readings::take) {
            self.events.send(ProviderEvent::SessionEvent(context::KIND, data)).await?;
        }
        Ok(())
    }

    pub(super) fn observe_idle_usage(&mut self, method: &str, params: &Value) {
        self.observe_context(method, params);
        // A replay at startup can start and end turns too.
        if let Some(id) = compact::named_turn(params) {
            if self.thread.is_empty() {
                self.known.hold(params["threadId"].as_str().unwrap_or_default(), method, id);
            } else if params["threadId"] == self.thread {
                self.known.observe(method, id);
            }
        }
        if let Some(resume) = self.resume_usage.as_mut() {
            resume.observe(method, params);
        } else if !self.configured
            && params["threadId"] == self.thread
            && method == "thread/tokenUsage/updated"
            && let Some(native) = usage_turn_id(params)
        {
            // Startup RPCs can read the replay before the session is ready.
            self.interactive_usage.late(native, Totals::app_server(params));
        }
    }

    async fn interactive_sample(&mut self, turn: Option<&Turn>, params: &Value) -> Result<()> {
        let Some(native) = usage_turn_id(params) else {
            return Ok(());
        };
        let total = Totals::app_server(params);
        let active = turn.filter(|turn| !turn.ended());
        if active.is_some_and(|turn| turn.requested.is_some()) {
            self.interactive_usage.absorb(total);
            return Ok(());
        }
        if let Some(turn) = active.filter(|turn| turn.matches(params)) {
            let summary = self.interactive_usage.sample(total);
            self.events.send(ProviderEvent::TurnUsage(turn.id, summary)).await?;
        } else if let Some((id, summary)) = self.interactive_usage.late(native, total) {
            let mut data = events::usage(&params["tokenUsage"]["total"]);
            if let Some(summary) = summary {
                data["usage_summary"] = json!(summary);
            }
            self.events.send(ProviderEvent::Late(id, "usage", data)).await?;
        } else if let Some(turn) = active {
            let summary = self.interactive_usage.summary(false);
            self.events.send(ProviderEvent::TurnUsage(turn.id, summary)).await?;
        }
        Ok(())
    }

    async fn handle_confirmed(&mut self, message: Message, turn: Option<&mut Turn>) -> Result<()> {
        match message {
            Message::Request { id, method, params } => {
                self.server_request(id, &method, params.unwrap_or(Value::Null), turn.as_deref())
                    .await
            }
            Message::Response { id, result }
                if self.rename.as_ref().is_some_and(|rename| rename.id == id) =>
            {
                self.rename_confirmed(&result).await
            }
            Message::Error { id, error }
                if self.rename.as_ref().is_some_and(|rename| rename.id == id) =>
            {
                self.rename_refused(&error).await
            }
            Message::Notification {
                method,
                params: Some(params),
            } if params["threadId"] == self.thread => {
                let named = compact::named_turn(&params).map(str::to_owned);
                self.observe_spawn(&method, &params, None).await?;
                match method.as_str() {
                    SETTINGS_UPDATED => {}
                    reviews::WARNING
                        if self.settings.mode == PermissionMode::AutoReview && !self.drifted() =>
                    {
                        if let Some(data) = reviews::warning(&params) {
                            self.events
                                .send(ProviderEvent::SessionEvent("notice", data))
                                .await?;
                        }
                    }
                    "serverRequest/resolved" => self.resolved(&params).await?,
                    "thread/name/updated"
                        if params["threadName"].is_null() || params["threadName"].is_string() =>
                    {
                        let title = params["threadName"].clone();
                        // The notification following a successful setter confirms the same name.
                        if title != self.title {
                            let data = self.update_title(title, false);
                            self.events
                                .send(ProviderEvent::SessionEvent("title", data))
                                .await?;
                        }
                    }
                    _ => {
                        let interactive_sample = !self.configured && method == "thread/tokenUsage/updated";
                        if interactive_sample && !self.drifted() {
                            // A replay names the window of before; a live count ends that.
                            self.stale_window &= !turn.as_deref().is_some_and(|turn| turn.matches(&params));
                            self.observe_context(&method, &params);
                            self.interactive_sample(turn.as_deref(), &params).await?;
                        }
                        if let Some(turn) = turn {
                            self.turn_notification(turn, &method, params).await?;
                        } else if !interactive_sample {
                            self.observe_idle_usage(&method, &params);
                        }
                    }
                }
                if let Some(id) = named {
                    self.known.observe(&method, &id);
                }
                Ok(())
            }
            Message::Notification {
                method,
                params: Some(params),
            } if self.tracks_agents() && params["threadId"].is_string() => {
                self.child_notification(method, params).await
            }
            Message::Notification { .. } => Ok(()),
            Message::Response { id, .. } | Message::Error { id, .. }
                if self.agents.interrupts.remove(&id) =>
            {
                Ok(())
            }
            Message::Response { id, result } if self.agents.reads.contains_key(&id) => {
                let thread = self.agents.reads.remove(&id).expect("an open read");
                self.child_read(&thread, Some(&result)).await
            }
            Message::Error { id, .. } if self.agents.reads.contains_key(&id) => {
                let thread = self.agents.reads.remove(&id).expect("an open read");
                self.child_read(&thread, None).await
            }
            message => {
                let turn = turn.ok_or_else(unexpected_response)?;
                turn.receive(message, &self.known)
            }
        }
    }

    async fn turn_notification(
        &mut self,
        turn: &mut Turn,
        method: &str,
        params: Value,
    ) -> Result<()> {
        if turn.requested.is_some() && turn.native.is_none() && !turn.ended() {
            return self.adopt(turn, method, &params).await;
        }
        self.refuse_competing(turn, method, &params)?;
        if self.configured
            && turn.answer.is_none()
            && let Some(native) = turn.native.as_deref()
        {
            turn.answer = Some(answer::Answer::new(
                &self.thread,
                native,
                self.answer_deltas,
            )?);
        }
        if self.configured && turn.ended() {
            return turn.ended_notification(method, &params, self.events).await;
        }
        if method == "thread/tokenUsage/updated" {
            turn.observe_usage(&params, self.events).await?;
        }
        if method == "turn/completed" {
            if turn.native.as_deref() != Some(turn_id(&params)?) {
                return Ok(());
            }
            let mut outcome = turn_outcome(&params)?;
            // Success of a compaction is what the CLI reported for it, never a guess.
            if outcome == "completed" && turn.requested.as_ref().is_some_and(|requested| !requested.done(&params)) {
                outcome = "failed";
            }
            // Interactive turns keep their first outcome while an interrupt is pending.
            if turn.ended() {
                return Ok(());
            }
            if self.configured && outcome == "completed" {
                turn.check_success(&params["turn"]["error"])?;
                if let Some(summary) = turn.usage.as_mut().and_then(ThreadUsage::complete) {
                    self.events.send(ProviderEvent::RunUsage(summary)).await?;
                }
            }
            turn.outcome = Some(outcome);
            self.end_compaction(turn, &params["turn"]["error"]).await?;
            self.events.stop_grants(turn.id);
            if !self.configured && turn.requested.is_none() {
                self.finish_usage(turn, outcome == "completed" && params["turn"]["error"].is_null()).await?;
            }
            if let Some(answer) = turn.answer.as_ref().filter(|_| outcome == "completed") {
                answer.complete(turn.id, self.events).await?;
            }
            // One-turn results carry only failures the adapter reports, so a configured
            // failed outcome is classified here and reported after the bare outcome.
            if self.configured && outcome == "failed" {
                turn.failure = Some(
                    turn_failure(&params["turn"]["error"])
                        .or_else(|| turn.failure.take())
                        .unwrap_or_else(turn_failed),
                );
            }
        } else if self.configured && method == "error" {
            // A retried error does not end the turn; a final one explains the failure.
            turn.observe_error(&params)?;
        } else if !self.drifted() && turn.matches(&params) && !turn.ended() {
            // A compaction has no answer, tools or usage of its own to show.
            if turn.requested.is_some() {
                return self.observe_compaction(turn, method, &params).await;
            }
            if self.settings.mode == PermissionMode::AutoReview
                && let Some(phase) = reviews::Phase::from_method(method)
            {
                if let Some(event) = turn
                    .reviews
                    .project(self.generation, turn.id, phase, &params)
                {
                    self.events.send(event).await?;
                }
                return Ok(());
            }
            if let Some(answer) = turn.answer.as_mut()
                && answer
                    .notification(turn.id, method, &params, self.events, false)
                    .await?
            {
                return Ok(());
            }
            self.hide_usage_of_compaction(turn, method, &params).await?;
            self.observe_compaction(turn, method, &params).await?;
            self.patch_notification(&mut turn.patches, None, method, &params)
                .await?;
            turn.events
                .notification(turn.id, method, &params, self.events)
                .await?;
        }
        Ok(())
    }

    /// Report what a message's turn used, and remember it for the next one.
    async fn finish_usage(&mut self, turn: &Turn, completed: bool) -> Result<()> {
        let summary = self.interactive_usage.summary(completed);
        self.interactive_usage.finish(turn.id, turn.native.clone().expect("matching turn"), completed);
        self.events.send(ProviderEvent::TurnUsage(turn.id, summary)).await?;
        Ok(())
    }

    /// A compaction inside a turn leaves its token counts without a clear owner.
    async fn hide_usage_of_compaction(&mut self, turn: &Turn, method: &str, params: &Value) -> Result<()> {
        if !self.configured
            && matches!(method, "item/started" | "item/completed")
            && params["item"]["type"] == "contextCompaction"
        {
            self.interactive_usage.ambiguous();
            self.events.send(ProviderEvent::TurnUsage(turn.id, None)).await?;
        }
        Ok(())
    }

    /// Codex shows a compaction as an item of the turn that caused it.
    pub(super) async fn observe_compaction(&mut self, turn: &mut Turn, method: &str, params: &Value) -> Result<()> {
        if params["item"]["type"] != "contextCompaction" {
            return Ok(());
        }
        let trigger = match turn.requested {
            Some(_) => compaction::Trigger::Requested,
            None if self.context.is_none() => return Ok(()),
            None => compaction::Trigger::Automatic,
        };
        let item = params["item"]["id"].as_str();
        let events: Vec<Value> = match method {
            "item/started" => turn.compaction.start_item(item, Some(trigger)),
            // The end of the requested one is decided with its turn.
            "item/completed" => match &mut turn.requested {
                Some(requested) => {
                    requested.compacted |= turn.compaction.runs(item);
                    Vec::new()
                }
                None => turn.compaction.end_item(item).into_iter().collect(),
            },
            _ => Vec::new(),
        };
        for data in events.into_iter().filter(|_| self.context.is_some()) {
            session_events::emit(self.events, turn.id, compaction::KIND, data).await?;
        }
        Ok(())
    }

    /// End what is still open with the turn: the requested compaction, or one
    /// whose item never ended.
    async fn end_compaction(&mut self, turn: &mut Turn, error: &Value) -> Result<()> {
        let end = match (&turn.requested, turn.outcome) {
            (Some(_), Some(outcome)) => compaction::End::of_outcome(outcome),
            (_, outcome) => compaction::End::of_turn(outcome == Some("interrupted")),
        };
        if let Some(data) = turn.compaction.end(end, error["message"].as_str())
            && self.context.is_some()
        {
            session_events::emit(self.events, turn.id, compaction::KIND, data).await?;
        }
        Ok(())
    }
}
