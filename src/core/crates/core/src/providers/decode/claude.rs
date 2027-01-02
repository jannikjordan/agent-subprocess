//! Interprets Claude's records and holds them to the requested profile.

use super::claude_result::KeyRefusal;
use super::shape::{CLAUDE_EVENT, parse_object};
use super::{Decoded, Decoder, EventKind, TextMember, invalid_record, token, tool_label};
use crate::base::failure::Failure;
use crate::rules::local_only::refused;
use crate::providers::launch::{CLAUDE_READ_TOOLS, CLAUDE_WEB_SEARCH};
use crate::providers::{Permission, Provider, is_model_token, is_session_id};
use crate::run::run_usage;
use serde_json::{Map, Value};

/// Whether a record reports work beside the turn.
pub(crate) fn starts_background_work(record: &Map<String, Value>) -> bool {
    let text = |name: &str| record.get(name).and_then(Value::as_str);
    let tasks = || record.get("tasks").and_then(Value::as_array).is_some_and(|tasks| !tasks.is_empty());
    text("type") == Some("system")
        && text("subtype").is_some_and(|subtype| {
            subtype.starts_with("task_") || subtype == "background_tasks_changed" && tasks()
        })
}

/// The failure of a turn whose text Claude took as a command it does not run
/// here. It counts only while the prompt's own turn is open (after its init,
/// before its result), for a live top-level synthetic message of its session
/// that carries the structural mark, never for the sentence.
pub(in crate::providers) fn refused_command(
    record: &Map<String, Value>,
    session: Option<&str>,
    initialized: bool,
    ended: bool,
) -> Option<Failure> {
    let refused = initialized
        && !ended
        && record.str_at("type") == Some("assistant")
        && record.get("local_command_outcome").and_then(|outcome| outcome.str_at("kind"))
            == Some("unavailable_headless")
        && record.get("message").and_then(|message| message.str_at("model")) == Some("<synthetic>")
        && session.is_some()
        && record.str_at("session_id") == session
        && run_usage::claude_invocation(record);
    refused.then(Failure::command_refused)
}

/// A record as the run decoder reads the marks of a refusal: a repeated mark
/// is no mark.
pub(in crate::providers) fn refusal_marks(record: &[u8]) -> Option<Map<String, Value>> {
    parse_object(std::str::from_utf8(record).ok()?, &CLAUDE_EVENT)
}

impl Decoder {
    /// Take a refused command as the run's failure.
    pub(super) fn note_refused_command(&mut self, event: &Map<String, Value>) {
        let session = self.native_session_id.as_deref()
            .filter(|id| self.resume.as_deref().is_none_or(|resume| resume == *id));
        if let Some(failure) = refused_command(event, session, self.claude_initialized, self.terminal) {
            self.refused = true;
            self.error = Some(failure);
        }
    }

    /// Refuse another or an unreadable session ID. The start and its result
    /// have to name one. A resume names the chat of the held claim.
    pub(super) fn check_session(&self, kind: &str, event: &Map<String, Value>) -> Result<(), Failure> {
        let required = kind == "system" && event.str_at("subtype") == Some("init")
            || kind == "result" && self.claude_initialized;
        let expected = self.native_session_id.as_deref()
            .filter(|_| self.claude_initialized)
            .or(self.resume.as_deref());
        let held = match event.get("session_id") {
            None => !required,
            Some(id) => id.as_str().is_some_and(|id| {
                is_session_id(id) && expected.is_none_or(|expected| expected == id)
            }),
        };
        if held {
            return Ok(());
        }
        let reported = event.get("session_id").and_then(Value::as_str).filter(|id| is_session_id(id));
        let other = crate::system::claims::other_session().differing_chat(reported, expected);
        Err(if self.closed { other.contradicting() } else { other })
    }

    /// A tool or work the CLI showed that the run did not allow.
    pub(super) fn restricted_tool_failure(
        &self,
        message: &'static str,
        name: Option<&str>,
        reason: &'static str,
    ) -> Failure {
        self.restricted_failure(message, name, reason).defect()
    }

    /// The refusal where only the evidence for the restriction is missing or unreadable.
    pub(super) fn restricted_failure(
        &self,
        message: &'static str,
        name: Option<&str>,
        reason: &'static str,
    ) -> Failure {
        if self.closed && !self.native_web_search {
            return refused("This Claude run", message.trim_end_matches('.')).contradicting();
        }
        if !self.native_web_search {
            return Failure::new("permission_denied", message);
        }
        let tool = tool_label(name);
        let failure = Failure::new("permission_denied", format!("{message} Tool: {tool}."));
        failure.with_native_tool(
            tool,
            reason,
            "Review the CLI's effective tools and permissions before retrying.",
        )
    }

    pub(crate) fn attest_app_init(&mut self, id: &str, model: &str) {
        self.start();
        self.claude_initialized = true;
        self.native_session_id = Some(id.to_owned());
        self.actual_model = Some(model.to_owned());
        self.app_tools = true;
    }

    fn allows_claude_tool(&self, name: &str) -> bool {
        if self.app_tools {
            // The app_tools driver checks every tool record before decoding it.
            return true;
        }
        if self.output_schema && name == "StructuredOutput" {
            return true;
        }
        let tools: &[&str] = match self.permissions {
            Permission::WorkspaceRead => &CLAUDE_READ_TOOLS,
            Permission::PromptOnly => &[],
        };
        tools.contains(&name) || (self.native_web_search && name == CLAUDE_WEB_SEARCH)
    }

    pub(super) fn claude(&mut self, kind: &str, event: &Map<String, Value>, attributed: bool) -> Result<Decoded, Failure> {
        if kind == "system" && event.str_at("subtype") == Some("init") {
            return self.claude_init(event);
        }
        if self.closed && kind == "system" && starts_background_work(event) {
            return Err(self.restricted_tool_failure(
                "Claude started background work.",
                event.str_at("subtype"),
                "unexpected_tool",
            ));
        }
        if self.strict_profile() {
            self.check_native_claude_event(kind, event)?;
        }
        if kind == "result" {
            // Before init the CLI can still report a primary startup failure.
            if !attributed {
                let reported_session = event.str_at("session_id");
                let foreign = self.resume.as_deref().zip(reported_session)
                    .is_some_and(|(requested, reported)| requested != reported);
                if self.claude_initialized || foreign || !run_usage::claude_invocation(event) {
                    return Ok(None);
                }
                if event.get("is_error") == Some(&Value::Bool(false)) {
                    return Err(invalid_record());
                }
            }
            return self.claude_result(event);
        }
        // A plain legacy run only checks tool records after the registry arrives.
        if !(self.strict_profile()
            || self.claude_initialized
            || self.output_schema
            || self.reports.is_some())
        {
            return Ok(None);
        }
        // Scope controls what we publish. Tool checks below apply even to
        // nested, foreign-session and replayed records.
        let primary = attributed
            && self.claude_initialized && event.get("parent_tool_use_id").is_none_or(Value::is_null);
        if kind == "stream_event" {
            return self.claude_stream(event, primary);
        }
        if kind == "assistant" {
            if primary && self.api_key.is_some() && self.is_own_record(event) {
                self.api_key = Some(KeyRefusal::of(event));
            }
            if self.check_claude_message(event.get("message"), false)? && primary {
                return Ok(Some((EventKind::Activity, "tool_started".to_owned())));
            }
        } else if kind == "user" {
            if self.native_web_search {
                self.check_claude_message(event.get("message"), true)?;
            }
            if primary
                && event
                    .get("message")
                    .and_then(|message| message.get("content"))
                    .and_then(Value::as_array)
                    .is_some_and(|content| {
                        content.iter().any(|item| {
                            item.str_at("type") == Some("tool_result")
                        })
                    })
            {
                return Ok(Some((EventKind::Activity, "tool_completed".to_owned())));
            }
        }
        Ok(None)
    }

    /// The extra records a native tool run has to refuse.
    fn check_native_claude_event(
        &self,
        kind: &str,
        event: &Map<String, Value>,
    ) -> Result<(), Failure> {
        if kind == "system"
            && event.str_at("subtype") == Some("status")
            && event
                .get("permissionMode")
                .is_some_and(|mode| mode != "dontAsk")
        {
            return Err(self.restricted_tool_failure(
                "Claude changed the requested permission mode.",
                Some(CLAUDE_WEB_SEARCH),
                "capability_mismatch",
            ));
        }
        if kind == "tool_progress" {
            let name = event.str_at("tool_name");
            let searched = |name| self.native_web_search && name == "web_search";
            if !name.is_some_and(|name| self.allows_claude_tool(name) || searched(name)) {
                return Err(self.restricted_tool_failure(
                    "Claude reported progress for an unrequested tool.",
                    name,
                    "unexpected_tool",
                ));
            }
        }
        if kind == "system"
            && event.str_at("subtype") == Some("task_started")
        {
            return Err(self.restricted_tool_failure(
                "Claude started an unrequested background task.",
                event.str_at("task_type"),
                "unexpected_tool",
            ));
        }
        Ok(())
    }

    fn claude_stream(
        &self,
        event: &Map<String, Value>,
        primary: bool,
    ) -> Result<Decoded, Failure> {
        let Some(stream) = event.get("event").and_then(Value::as_object) else {
            return if self.native_web_search {
                Err(invalid_record())
            } else {
                Ok(None)
            };
        };
        let stream_type = stream.str_at("type");
        if self.strict_profile() && stream_type == Some("message_start") {
            self.check_claude_message(stream.get("message"), false)?;
        }
        if stream_type == Some("content_block_start") {
            self.claude_tool_use(stream.get("content_block"), false)?;
        }
        if self.strict_profile()
            && !matches!(
                stream_type,
                Some(
                    "message_start"
                        | "message_delta"
                        | "message_stop"
                        | "content_block_start"
                        | "content_block_delta"
                        | "content_block_stop"
                )
            )
        {
            return Err(self.restricted_tool_failure(
                "Claude reported an unknown stream event.",
                stream_type,
                "unexpected_tool",
            ));
        }
        if primary && self.capped_answer.is_none()
            && stream_type == Some("content_block_delta")
            && let Some(delta) = stream.get("delta").and_then(Value::as_object)
            && delta.str_at("type") == Some("text_delta")
            && let Some(text) = delta.str_at("text")
        {
            return Ok(Some((EventKind::AnswerDelta, text.to_owned())));
        }
        Ok(None)
    }

    fn claude_init(&mut self, event: &Map<String, Value>) -> Result<Decoded, Failure> {
        let attributed_run = self.output_schema || self.reports.is_some();
        let persistent_schema = self.output_schema && (self.persistent || self.resume.is_some());
        let id = token(event.get("session_id"));
        let valid_id = id.as_deref().is_some_and(|id| !persistent_schema || is_session_id(id));
        let primary = !attributed_run || run_usage::claude_invocation(event)
            && self.resume.as_ref().is_none_or(|resume| id.as_ref() == Some(resume))
            && self.native_session_id.as_ref().is_none_or(|current| id.as_ref() == Some(current));
        if primary && !attributed_run {
            self.start();
        }
        if primary && self.persistent && !self.claude_initialized && (!persistent_schema || valid_id) {
            // A persistent session exists even when this launch is refused,
            // so the caller gets its ID with the refusal.
            self.native_session_id = id.clone();
        }
        let tools = event.get("tools").and_then(Value::as_array);
        let servers = event.get("mcp_servers").and_then(Value::as_array);
        let invalid_capabilities = || {
            if self.native_web_search {
                self.restricted_failure(
                    "Claude sent invalid tool capability metadata.",
                    Some(CLAUDE_WEB_SEARCH),
                    "capability_mismatch",
                )
            } else {
                Self::invalid_capabilities()
            }
        };
        let (Some(tools), Some(servers)) = (tools, servers) else {
            return Err(invalid_capabilities());
        };
        if !tools.iter().all(Value::is_string) {
            return Err(invalid_capabilities());
        }
        if let Some(tool) = tools
            .iter()
            .filter_map(Value::as_str)
            .find(|tool| !self.allows_claude_tool(tool))
        {
            return Err(self.restricted_tool_failure(
                "Claude exposed tools outside the requested profile.",
                Some(tool),
                "capability_mismatch",
            ));
        }
        if !servers.is_empty() {
            return Err(self.restricted_tool_failure(
                "Claude loaded an unexpected tool server.",
                Some("mcp"),
                "capability_mismatch",
            ));
        }
        let searches = tools.iter().filter(|tool| *tool == CLAUDE_WEB_SEARCH).count();
        if self.strict_profile()
            && (event.str_at("permissionMode") != Some("dontAsk")
                || self.native_web_search && searches != 1)
        {
            return Err(invalid_capabilities());
        }
        if !primary {
            return Ok(None);
        }
        if self.claude_initialized || attributed_run && !valid_id {
            return Err(invalid_capabilities());
        }
        self.start();
        self.native_session_id = id;
        self.actual_model = event.str_at("model")
            .filter(|model| is_model_token(Provider::Claude, model))
            .map(str::to_owned);
        self.tool_inventory = crate::rules::tool_inventory::ToolInventory::from_init(&Value::Object(event.clone()));
        self.claude_initialized = true;
        Ok(Some((EventKind::Activity, "turn_started".to_owned())))
    }

    fn invalid_capabilities() -> Failure {
        Failure::protocol("Claude sent invalid tool capability metadata.")
    }

    /// [`Self::claude_invocation_record`] for the session the record names.
    pub(super) fn is_own_record(&self, event: &Map<String, Value>) -> bool {
        self.claude_invocation_record(event, event.str_at("session_id"))
    }

    pub(super) fn claude_invocation_record(&self, event: &Map<String, Value>, session: Option<&str>) -> bool {
        self.claude_initialized
            && session.is_some()
            && session == self.native_session_id.as_deref()
            && self.resume.as_deref().is_none_or(|resume| Some(resume) == session)
            && run_usage::claude_invocation(event)
    }

    fn check_claude_message(
        &self,
        message: Option<&Value>,
        allow_tool_result: bool,
    ) -> Result<bool, Failure> {
        if self.native_web_search && !message.is_some_and(Value::is_object) {
            return Err(invalid_record());
        }
        let Some(content) = message.and_then(|message| message.get("content")) else {
            return Ok(false);
        };
        let Some(blocks) = content.as_array() else {
            return self.claude_tool_use(None, allow_tool_result);
        };
        let mut used_tool = false;
        for block in blocks {
            used_tool |= self.claude_tool_use(Some(block), allow_tool_result)?;
        }
        Ok(used_tool)
    }

    fn claude_tool_use(
        &self,
        block: Option<&Value>,
        allow_tool_result: bool,
    ) -> Result<bool, Failure> {
        let block_type = block
            .and_then(|block| block.str_at("type"));
        if !self.native_web_search && !matches!(block_type, Some("tool_use" | "server_tool_use")) {
            return Ok(false);
        }
        let name = block
            .and_then(|block| block.str_at("name"));
        if matches!(block_type, Some("text" | "thinking" | "redacted_thinking"))
            || (self.native_web_search && block_type == Some("web_search_tool_result"))
            || (allow_tool_result && block_type == Some("tool_result"))
        {
            return Ok(false);
        }
        let allowed = match (block_type, name) {
            (Some("tool_use"), Some(name)) => self.allows_claude_tool(name),
            (Some("server_tool_use"), Some("web_search")) => self.native_web_search,
            _ => false,
        };
        if !allowed
            || !(self.claude_initialized
                || (self.native_web_search
                    && matches!(name, Some(CLAUDE_WEB_SEARCH | "web_search"))))
        {
            return Err(self.restricted_tool_failure(
                "Claude used a tool outside the requested profile.",
                name.or(block_type),
                "unexpected_tool",
            ));
        }
        Ok(true)
    }
}
