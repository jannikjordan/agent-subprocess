//! Interprets the records of `codex exec` and the App Server image turn.

use super::codex_items::observe_codex_exec;
use super::{Decoded, Decoder, EventKind, invalid_record, token, usage};
use crate::base::failure::Failure;
use crate::providers::codex_app_server::held::TurnUpdate;
use crate::providers::{Permission, is_session_id};
use crate::run::reports::Output as ReportOutput;
use serde_json::{Map, Value};

impl Decoder {
    /// Take over what the App Server turn of an image run reported.
    pub(crate) fn codex_turn(&mut self, update: TurnUpdate) -> Result<Decoded, Failure> {
        match update {
            TurnUpdate::Thread { id, model } => {
                self.start();
                self.native_session_id = Some(id);
                self.actual_model = Some(model);
            }
            TurnUpdate::Rerouted(model) => self.actual_model = model,
            TurnUpdate::Started => return Ok(Some((EventKind::Activity, "turn_started".to_owned()))),
            TurnUpdate::Usage(usage) if self.collect_usage => self.usage_summary = Some(usage),
            TurnUpdate::Usage(_) => {}
            TurnUpdate::Answered(text) => {
                self.complete()?;
                self.text = text.clone();
                return Ok(text.map(|text| (EventKind::AnswerSnapshot, text)));
            }
            TurnUpdate::Failed(failure) => {
                self.complete()?;
                self.error = Some(failure);
            }
        }
        Ok(None)
    }

    pub(in crate::providers) fn codex(&mut self, kind: &str, event: &Map<String, Value>) -> Result<Decoded, Failure> {
        let item = event.get("item").and_then(Value::as_object);
        let item_type = item
            .and_then(|item| item.get("type"))
            .and_then(Value::as_str);
        let check_item = matches!(kind, "item.started" | "item.completed")
            || (kind == "item.updated" && self.codex_authority.is_some());
        let activity = if check_item {
            let activity = self.codex_tool_activity(item_type)?;
            if kind == "item.updated" {
                None
            } else {
                activity
            }
        } else {
            None
        };
        // A scope or replay defect must not defer an enforceable tool refusal.
        let persistent_schema = self.output_schema && (self.persistent || self.resume.is_some());
        if persistent_schema
            && let Some(authority) = &self.codex_authority
        {
            let ordered = match kind {
                "thread.started" => self.native_session_id.is_none()
                    && !authority.turn_started && !self.terminal
                    && token(event.get("thread_id")).is_some_and(|id| {
                        is_session_id(&id) && self.resume.as_ref().is_none_or(|resume| id == *resume)
                    }),
                "turn.started" | "turn.completed" => self.native_session_id.is_some()
                    && (kind == "turn.started" || authority.turn_started),
                "item.started" | "item.updated" | "item.completed"
                    if item_type == Some("agent_message") =>
                    authority.turn_started && !self.terminal,
                _ => true,
            };
            if !ordered {
                return Err(Failure::protocol(
                    "Codex did not establish the current structured-output turn.",
                ));
            }
        }
        if let Some(authority) = &mut self.codex_authority
            && observe_codex_exec(authority, kind, event, self.terminal, persistent_schema)?
        {
            return Ok(None);
        }
        if self.collect_usage && !self.terminal
            && matches!(kind, "item.started" | "item.updated" | "item.completed")
        {
            self.exec_scope.item(kind, event);
        }
        match kind {
            "thread.started" => {
                self.start();
                self.native_session_id = token(event.get("thread_id"));
                if self.collect_usage {
                    self.exec_scope.thread(self.native_session_id.as_deref(), self.resume.as_deref());
                }
            }
            "turn.started" => {
                if self.collect_usage {
                    self.exec_scope.start(event);
                }
                self.start();
                return Ok(Some((EventKind::Activity, "turn_started".to_owned())));
            }
            "turn.completed" => {
                self.complete()?;
                self.usage = usage(event.get("usage"));
                if self.collect_usage {
                    self.usage_summary = self.exec_scope.completed(event);
                }
                if let Some(authority) = &self.codex_authority {
                    if self.output_schema {
                        self.text = authority.final_text().map(str::to_owned);
                        self.schema_payload = self.text.clone();
                    }
                    if !self.output_schema {
                        let final_text = authority.final_completion().map(|completion| {
                            completion
                                .display
                                .as_ref()
                                .unwrap_or(&completion.text)
                                .clone()
                        });
                        if self.text != final_text
                            && let Some(text) = &final_text
                        {
                            self.report_record
                                .events
                                .push(ReportOutput::Snapshot(text.clone()));
                        }
                        self.text = final_text;
                    }
                }
            }
            "turn.failed" => {
                let message = event
                    .get("error")
                    .and_then(Value::as_object)
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str);
                if self.output_schema && message.is_none() {
                    return Err(invalid_record());
                }
                self.complete()?;
                if let Some(message) = message {
                    self.error = self.recognize(message);
                }
                if self.error.is_none() {
                    self.error = Some(self.hint.clone().unwrap_or_else(|| {
                        Failure::new("provider_error", "Codex reported a failed turn.")
                    }));
                }
            }
            "error" => {
                if let Some(message) = event.get("message").and_then(Value::as_str)
                    && let Some(hint) = self.recognize(message)
                {
                    self.hint = Some(hint);
                }
            }
            "item.started" | "item.completed" => {
                if item_type == Some("agent_message") && kind == "item.completed" {
                    if self.terminal {
                        return Err(Failure::protocol(
                            "Codex sent assistant text after the turn ended.",
                        ));
                    }
                    let Some(text) = item
                        .and_then(|item| item.get("text"))
                        .and_then(Value::as_str)
                    else {
                        return Err(Failure::protocol(
                            "Codex emitted a malformed assistant message.",
                        ));
                    };
                    self.text = Some(text.to_owned());
                    return Ok(Some((EventKind::AnswerSnapshot, text.to_owned())));
                }
                let Some(activity) = activity else {
                    return Ok(None);
                };
                let suffix = if kind == "item.started" {
                    "started"
                } else {
                    "completed"
                };
                return Ok(Some((EventKind::Activity, format!("{activity}_{suffix}"))));
            }
            _ => {}
        }
        Ok(None)
    }

    pub(in crate::providers) fn codex_tool_activity(
        &self,
        item_type: Option<&str>,
    ) -> Result<Option<&'static str>, Failure> {
        match item_type {
            Some("command_execution") if self.permissions == Permission::WorkspaceRead => {
                Ok(Some("command"))
            }
            Some("todo_list") => Ok(Some("plan")),
            Some("agent_message" | "reasoning" | "error") => Ok(None),
            Some("command_execution" | "file_change" | "mcp_tool_call" | "web_search") => {
                Err(Failure::new(
                    "permission_denied",
                    "Codex used a tool outside the requested profile.",
                ))
            }
            _ => Ok(None),
        }
    }
}
