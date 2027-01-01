//! Claude's terminal result record.

use super::diagnostics::{claude_api_diagnostic, claude_api_status, output_invalid};
use super::{Decoded, Decoder, EventKind, TextMember, claude_turn_failed, invalid_record, nonempty_text, token, usage};
use crate::account::auth::api_key;
use crate::base::failure::Failure;
use crate::providers::Permission;
use crate::providers::launch::CLAUDE_WEB_SEARCH;
use crate::run::run_usage::RunUsage;
use serde_json::{Map, Value};

/// What the provider said about the API key of a run, by the category of the
/// session's latest assistant record. A bare 402 has none and stays a general
/// error.
#[derive(Clone, Copy)]
pub(super) enum KeyRefusal {
    None,
    Credentials,
    Credit,
}

impl KeyRefusal {
    pub(super) fn of(message: &Map<String, Value>) -> Self {
        match message.str_at("error") {
            Some("authentication_failed") => Self::Credentials,
            Some("billing_error") => Self::Credit,
            _ => Self::None,
        }
    }

    fn failure(self) -> Option<Failure> {
        match self {
            Self::None => None,
            Self::Credentials => Some(api_key::credentials_refused()),
            Self::Credit => Some(api_key::credit_exhausted()),
        }
    }
}

const CLAUDE_SCHEMA_RETRIES: &str = "error_max_structured_output_retries";

impl Decoder {
    pub(super) fn claude_result(&mut self, event: &Map<String, Value>) -> Result<Decoded, Failure> {
        // Asked before the record is read: a plain run takes its session ID over.
        let own = self.is_own_record(event);
        let decoded = self.check_claude_result(event)?;
        let status = event.get("api_error_status").and_then(Value::as_u64);
        self.error = self.error.take().map(|failure| failure.with_api_status(status));
        // Where the session's own failed result ends the run, the category says
        // more than its sentence about the key.
        if self.error.is_some()
            && own
            && event.get("is_error") == Some(&Value::Bool(true))
            && let Some(failure) = self.api_key.and_then(KeyRefusal::failure)
        {
            self.error = Some(failure);
        }
        if !self.refused {
            return Ok(decoded);
        }
        // Its result repeats the CLI's sentence, also when it says failed.
        self.error = Some(Failure::command_refused());
        self.text = None;
        self.schema_payload = None;
        self.turn_cutoff = false;
        Ok(None)
    }

    fn check_claude_result(&mut self, event: &Map<String, Value>) -> Result<Decoded, Failure> {
        let schema_failure = if self.output_schema {
            self.claude_schema_failure(event)?
        } else {
            None
        };
        self.complete()?;
        // The print invocation submits one text input and does not request
        // replay. Correlate with the init before updating the legacy identity.
        let result_id = token(event.get("session_id"));
        let attributable = self.claude_invocation_record(event, result_id.as_deref());
        if self.collect_usage
            && attributable
            && event.str_at("subtype").is_some()
            && event.get("is_error").and_then(Value::as_bool).is_some()
        {
            let mut summary = RunUsage::claude(event);
            if self.permissions == Permission::PromptOnly && !self.native_web_search && !self.output_schema && !self.app_tools {
                summary.tool_calls = Some(0);
            }
            self.usage_summary = Some(summary);
        }
        if !(self.output_schema || self.reports.is_some()) {
            self.native_session_id = result_id.or(self.native_session_id.take());
        }
        self.usage = (!self.compaction).then(|| usage(event.get("usage"))).flatten();
        if let Some(failure) = schema_failure {
            self.error = Some(failure);
            return Ok(None);
        }
        let text = event.str_at("result");
        let subtype = event.str_at("subtype");
        let is_error = event.get("is_error");
        if let Some(max_turns) = self.max_turns
            && is_turn_cutoff(event, attributable, max_turns, self.refused)?
        {
            self.turn_cutoff = true;
            return Ok(None);
        }
        let failed_subtype = subtype.is_some_and(|subtype| subtype != "success");
        if is_error == Some(&Value::Bool(true)) || failed_subtype {
            let mut hint = text.and_then(|text| self.recognize(text));
            if hint.is_none()
                && let Some(errors) = event.get("errors").and_then(Value::as_array)
            {
                hint = errors
                    .iter()
                    .filter_map(Value::as_str)
                    .find_map(|error| self.recognize(error));
            }
            self.error = Some(hint.unwrap_or_else(claude_turn_failed));
            return Ok(None);
        }
        let Some(text) = text.filter(|_| {
            subtype == Some("success")
                && is_error == Some(&Value::Bool(false))
        }) else {
            return Err(Failure::protocol(
                "Claude emitted a malformed terminal result.",
            ));
        };
        if !self.claude_initialized {
            let message = "Claude did not report its tool capabilities.";
            return Err(if self.native_web_search {
                self.restricted_failure(message, Some(CLAUDE_WEB_SEARCH), "capability_missing")
            } else {
                Failure::protocol(message)
            });
        }
        if self.output_schema {
            self.schema_payload = event.str_at("structured_output")
                .map(str::to_owned);
        }
        self.text = Some(text.to_owned());
        Ok(Some((EventKind::AnswerSnapshot, text.to_owned())))
    }

    fn claude_schema_failure(
        &self,
        event: &Map<String, Value>,
    ) -> Result<Option<Failure>, Failure> {
        let subtype = nonempty_text(event.get("subtype").ok_or_else(invalid_record)?)?;
        let is_error = event
            .get("is_error")
            .and_then(Value::as_bool)
            .ok_or_else(invalid_record)?;
        let status = match event.get("api_error_status") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_u64().ok_or_else(invalid_record)?),
        };
        let text = event.get("result");
        if subtype == "success" {
            let text = text.and_then(Value::as_str).ok_or_else(invalid_record)?;
            if is_error {
                return Ok(Some(
                    self.recognize_missing_session(text)
                        .or_else(|| status.and_then(claude_api_status))
                        .or_else(|| claude_api_diagnostic(text))
                        .unwrap_or_else(claude_turn_failed),
                ));
            }
            return if self.claude_initialized {
                Ok(None)
            } else {
                Err(invalid_record())
            };
        }
        if !is_error || text.is_some_and(|value| !value.is_string()) {
            return Err(invalid_record());
        }
        let retry = subtype == CLAUDE_SCHEMA_RETRIES;
        let errors = match event.get("errors") {
            Some(Value::Array(errors)) if errors.iter().all(Value::is_string) => errors.as_slice(),
            None if !retry => &[],
            _ => return Err(invalid_record()),
        };
        let error_lines = || errors.iter().filter_map(Value::as_str);
        let failure = text.and_then(Value::as_str).into_iter().chain(error_lines())
            .find_map(|text| self.recognize_missing_session(text))
            .or_else(|| status.and_then(claude_api_status))
            .or_else(|| text.filter(|_| !retry).and_then(Value::as_str).into_iter()
                .chain(error_lines()).find_map(claude_api_diagnostic));
        Ok(Some(failure.unwrap_or_else(|| {
            if retry {
                output_invalid()
            } else {
                claude_turn_failed()
            }
        })))
    }
}

/// Whether the result is the native cutoff at the requested turn limit; a
/// result that contradicts the limit fails.
fn is_turn_cutoff(
    event: &Map<String, Value>,
    attributable: bool,
    max_turns: i32,
    refused: bool,
) -> Result<bool, Failure> {
    let turns = event.get("num_turns").and_then(Value::as_u64);
    let bound = max_turns as u64;
    let subtype = event.str_at("subtype");
    // Claude can count one extra turn in the terminal cutoff record.
    let cutoff_count = subtype == Some("error_max_turns")
        && event.str_at("terminal_reason") == Some("max_turns")
        && turns == Some(bound + 1);
    if turns.is_some_and(|turns| turns > bound) && !cutoff_count {
        return Err(Failure::protocol("Claude reported more turns than the requested limit."));
    }
    match subtype {
        Some("error_max_turns") => {
            if !attributable || event.get("is_error") != Some(&Value::Bool(true))
                || (turns != Some(bound) && !cutoff_count)
            {
                return Err(Failure::protocol("Claude emitted an invalid native turn cutoff."));
            }
            return Ok(true);
        }
        Some("success") if event.get("is_error") == Some(&Value::Bool(false))
            // A refused command runs no model, so it counts no turn.
            && (!attributable || !turns.is_some_and(|turns| turns > 0 || refused)) =>
        {
            return Err(Failure::protocol("Claude did not confirm the requested turn limit."));
        }
        _ => {}
    }
    Ok(false)
}
