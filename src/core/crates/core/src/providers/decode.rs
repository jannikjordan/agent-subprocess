//! Reads the native events of both CLIs: what one run has observed so far.
//! Each provider's records are interpreted in its own module.

use claude_result::KeyRefusal;
use super::{Permission, Provider, is_token};
use crate::base::failure::Failure;
use crate::run::reports::{Output as ReportOutput, Parser as ReportParser, ReportSpec};
use crate::run::run_usage::{ExecScope, RunUsage};
use codex_items::CodexAuthority;
use diagnostics::{claude_api_diagnostic, missing_session_failure, recognized_error};
use reports::{ClaudeReports, ReportAdapter, ReportRecord};
use serde_json::{Map, Value};
use shape::*;

mod claude;
pub(crate) use claude::starts_background_work;
mod claude_result;
mod codex;
pub(super) mod codex_items;
pub(super) use claude::{refusal_marks, refused_command};
pub(crate) use codex::{foreign_tool, turn_failed};
pub(super) mod diagnostics;
pub(super) mod reports;
pub(super) mod shape;

/// The kind of a decoded live event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    Started,
    Activity,
    AnswerDelta,
    AnswerSnapshot,
}

impl EventKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Activity => "activity",
            Self::AnswerDelta => "answer_delta",
            Self::AnswerSnapshot => "answer_snapshot",
        }
    }
}

pub type Decoded = Option<(EventKind, String)>;

/// Interprets native events without exporting raw diagnostics or reasoning.
pub struct Decoder {
    collect_usage: bool,
    exec_scope: ExecScope,
    pub(crate) usage_summary: Option<RunUsage>,
    pub(crate) tool_inventory: Option<crate::rules::tool_inventory::ToolInventory>,
    provider: Provider,
    permissions: Permission,
    pub text: Option<String>,
    pub native_session_id: Option<String>,
    pub actual_model: Option<String>,
    /// The CLI's sentence for a failed `compact()`.
    pub(crate) compact_message: Option<String>,
    pub usage: Option<Map<String, Value>>,
    pub error: Option<Failure>,
    pub hint: Option<Failure>,
    pub terminal: bool,
    claude_initialized: bool,
    max_turns: Option<i32>,
    capped_answer: Option<Box<ClaudeReports>>,
    pub(crate) turn_cutoff: bool,
    app_tools: bool,
    native_web_search: bool,
    /// "Local calls only": the checks of a native tool run hold for the whole run.
    closed: bool,
    output_schema: bool,
    /// Claude refused the prompt as a command, so the run has no answer.
    refused: bool,
    /// Set for a run with an API key, with what the provider said about it.
    api_key: Option<KeyRefusal>,
    codex_authority: Option<CodexAuthority>,
    reports: Option<ReportAdapter>,
    report_record: ReportRecord,
    pub(crate) schema_payload: Option<String>,
    /// The provider reported that the session started.
    started: bool,
    persistent: bool,
    resume: Option<String>,
    /// Every record has to name the session of the start.
    one_session: bool,
    /// A compaction has no answer and no usage: what the CLI says in one is
    /// not published, and its result's usage is not read.
    compaction: bool,
    /// The provider's API refused the account at some point of the run.
    pub(crate) api_refused: bool,
}

/// A member that counts only as text. Missing, null and any other type all
/// read as `None`; a caller that has to tell them apart reads the member itself.
trait TextMember {
    fn str_at(&self, name: &str) -> Option<&str>;
}

impl TextMember for Value {
    fn str_at(&self, name: &str) -> Option<&str> {
        self.as_object()?.str_at(name)
    }
}

impl TextMember for Map<String, Value> {
    fn str_at(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(Value::as_str)
    }
}

fn token(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| is_token(text))
        .map(str::to_owned)
}

pub(super) fn usage(value: Option<&Value>) -> Option<Map<String, Value>> {
    let counts: Map<String, Value> = value?
        .as_object()?
        .iter()
        .filter(|(key, count)| USAGE_SHAPE.member(key).is_some() && count.is_u64())
        .map(|(key, count)| (key.clone(), count.clone()))
        .collect();
    (!counts.is_empty()).then_some(counts)
}

fn nonempty_text(value: &Value) -> Result<&str, Failure> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(invalid_record)
}

fn tool_label(name: Option<&str>) -> &str {
    name.filter(|name| {
        name.len() <= 64
            && name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
    .unwrap_or("unknown_tool")
}

fn invalid_record() -> Failure {
    Failure::protocol("The CLI sent an invalid event record.").defect()
}

fn claude_turn_failed() -> Failure {
    Failure::new("provider_error", "Claude reported a failed turn.")
}

impl Decoder {
    pub fn new(provider: Provider, permissions: Permission) -> Self {
        Self {
            provider,
            permissions,
            collect_usage: false,
            exec_scope: ExecScope::default(),
            usage_summary: None,
            tool_inventory: None,
            text: None,
            native_session_id: None,
            actual_model: None,
            compact_message: None,
            usage: None,
            error: None,
            hint: None,
            terminal: false,
            claude_initialized: false,
            max_turns: None,
            capped_answer: None,
            turn_cutoff: false,
            app_tools: false,
            native_web_search: false,
            closed: false,
            output_schema: false,
            refused: false,
            api_key: None,
            codex_authority: None,
            reports: None,
            report_record: ReportRecord::default(),
            schema_payload: None,
            started: false,
            persistent: false,
            resume: None,
            one_session: false,
            compaction: false,
            api_refused: false,
        }
    }

    /// A decoder for a persistent run, which keeps every session ID it
    /// observes, and that resumes `resume` when given.
    pub fn persistent(self, persistent: bool, resume: Option<&str>) -> Self {
        Self {
            persistent,
            resume: resume.map(str::to_owned),
            ..self
        }
    }

    /// In "local calls only" the ID of the proven start is the only one.
    pub(crate) fn one_session(mut self, enabled: bool) -> Self {
        self.one_session = enabled;
        self
    }

    pub(crate) fn compaction(mut self, enabled: bool) -> Self {
        self.compaction = enabled;
        self
    }

    pub(crate) fn collect_usage(mut self, enabled: bool) -> Self {
        self.collect_usage = enabled;
        self
    }

    /// A run signed in with an API key tells why the provider refused it.
    pub(crate) fn with_api_key(mut self, api_key: bool) -> Self {
        self.api_key = api_key.then_some(KeyRefusal::None);
        self
    }

    pub(crate) fn expect_max_turns(mut self, limit: Option<i32>) -> Self {
        self.max_turns = limit;
        // Capped print runs need the same native message/block reconciliation
        // as reports. A parser without a spec keeps all answer text as prose.
        self.capped_answer = limit.map(|_| Box::new(ClaudeReports::new(
            ReportParser::new(None, crate::run::operation::MAX_ANSWER_BYTES),
        )));
        self
    }

    /// Accept Claude's synthetic result tool only on a schema launch.
    pub(crate) fn enable_output_schema(&mut self) {
        self.output_schema = true;
        self.enable_codex_authority();
    }

    fn enable_codex_authority(&mut self) {
        if self.provider == Provider::Codex {
            self.codex_authority = Some(CodexAuthority::resuming(self.resume.clone()));
        }
    }

    /// Interpret task reports only on the opt-in route.
    pub(crate) fn enable_reports(&mut self, spec: ReportSpec) {
        let parser = ReportParser::new(Some(spec), crate::run::operation::MAX_ANSWER_BYTES);
        self.enable_codex_authority();
        self.reports = Some(match self.provider {
            Provider::Claude => ReportAdapter::Claude(Box::new(ClaudeReports::new(parser))),
            Provider::Codex => ReportAdapter::Codex(Box::new(parser)),
        });
    }

    pub(crate) fn take_report_record(&mut self) -> ReportRecord {
        std::mem::take(&mut self.report_record)
    }

    /// Claude refused the prompt as a command.
    pub(crate) fn refused(&self) -> bool {
        self.refused
    }

    /// Preserve pending prose when the runner stops processing native records.
    pub(crate) fn interrupt_reports(&mut self) -> Vec<ReportOutput> {
        match &mut self.reports {
            Some(ReportAdapter::Claude(claude)) if !self.refused => claude.interrupt(),
            _ => Vec::new(),
        }
    }

    /// Classify a provider diagnostic for this run, if recognized. Only the
    /// provider's own report, before the session started, that it found no
    /// session with the requested ID ends `session_not_found`.
    pub fn recognize(&self, diagnostic: &str) -> Option<Failure> {
        self.recognize_missing_session(diagnostic)
            .or_else(|| recognized_error(diagnostic))
    }

    fn recognize_missing_session(&self, diagnostic: &str) -> Option<Failure> {
        self.resume
            .as_deref()
            .filter(|_| !self.started)
            .and_then(|id| missing_session_failure(self.provider, diagnostic, id))
    }

    pub(crate) fn recognize_run_stderr(&self, diagnostic: &str) -> Option<Failure> {
        if self.provider == Provider::Claude && self.output_schema {
            return self.recognize_missing_session(diagnostic)
                .or_else(|| claude_api_diagnostic(diagnostic));
        }
        self.recognize(diagnostic)
    }

    /// Record that the session started. A not-found hint from before the
    /// start no longer describes this run.
    fn start(&mut self) {
        self.started = true;
        if self.hint.as_ref().map(|hint| hint.code) == Some("session_not_found") {
            self.hint = None;
        }
    }

    pub(crate) fn require_web_search(&mut self) {
        self.native_web_search = true;
    }

    pub(crate) fn require_closed(&mut self) {
        self.closed = true;
    }

    /// Whether every record is held to the requested profile.
    fn strict_profile(&self) -> bool {
        self.native_web_search || self.closed
    }

    pub fn decode(&mut self, record: &[u8]) -> Result<Decoded, Failure> {
        self.decode_record(record, crate::run::operation::MAX_ANSWER_BYTES)
    }

    /// Check the native text against the run budget before editing report state.
    pub(crate) fn decode_with_report_budget(
        &mut self,
        record: &[u8],
        remaining: usize,
    ) -> Result<Decoded, Failure> {
        self.decode_record(record, remaining)
    }

    fn decode_record(&mut self, record: &[u8], remaining: usize) -> Result<Decoded, Failure> {
        self.judge_record(record, remaining).map_err(|failure| {
            // A kill, a cut or a full disk leaves a record without its line
            // end, so such a record shows no defect.
            if record.ends_with(b"\n") { failure } else { failure.without_defect() }
        })
    }

    fn judge_record(&mut self, record: &[u8], remaining: usize) -> Result<Decoded, Failure> {
        let text = std::str::from_utf8(record).map_err(|_| invalid_record())?;
        let native_tools = self.provider == Provider::Claude && self.native_web_search;
        let shape = match self.provider {
            _ if native_tools => &NATIVE_CLAUDE_EVENT,
            Provider::Claude if self.closed => &CLOSED_CLAUDE_EVENT,
            _ if self.capped_answer.is_some() => &CAPPED_CLAUDE_EVENT,
            Provider::Codex if self.reports.is_some() || self.output_schema => &IDENTIFIED_CODEX_EVENT,
            Provider::Codex => &CODEX_EVENT,
            Provider::Claude if self.reports.is_some() => &REPORT_CLAUDE_EVENT,
            Provider::Claude if self.output_schema => &SCHEMA_CLAUDE_EVENT,
            Provider::Claude => &CLAUDE_EVENT,
        };
        let accounting: &[(_, _)] = match (self.collect_usage || self.max_turns.is_some(), self.provider) {
            // Always read, so that a replayed or nested record is never the run's own.
            // A route that declares these members keeps its stricter reading of them.
            (false, Provider::Claude) if shape.member("isReplay").is_none() => &[
                ("agent_id", Shape::Tolerant(&Shape::Leaf)), ("isReplay", Shape::Tolerant(&Shape::Leaf)),
            ],
            (false, _) => &[],
            (true, Provider::Codex) if self.codex_authority.is_none() =>
                &[("turn_id", Shape::AccountingId), ("item", ACCOUNTED_CODEX_ITEM)],
            (true, Provider::Codex) => &[],
            (true, Provider::Claude) => &[
                ("agent_id", Shape::Leaf), ("isReplay", Shape::Leaf), ("num_turns", Shape::Count),
            ],
        };
        let strict = native_tools || self.closed || self.max_turns.is_some();
        let Some(Value::Object(event)) = parse_projection(text, Projection { shape, accounting, strict })
        else {
            return Err(invalid_record());
        };
        let Some(kind) = event.str_at("type").map(str::to_owned) else {
            return Err(invalid_record());
        };
        if (native_tools || self.closed)
            && !matches!(
                kind.as_str(),
                "system"
                    | "result"
                    | "assistant"
                    | "user"
                    | "stream_event"
                    | "tool_progress"
                    | "rate_limit_event"
            )
        {
            return Err(self.restricted_tool_failure(
                "The CLI reported an unknown event kind.",
                Some(&kind),
                "unexpected_tool",
            ));
        }
        if kind == "result" {
            self.note_api_status(event.get("api_error_status").and_then(Value::as_u64));
        }
        if self.provider == Provider::Claude && self.one_session {
            self.check_session(&kind, &event)?;
        }
        if self.provider == Provider::Claude && kind == "assistant" {
            self.note_refused_command(&event);
        }
        let attributed = self.provider != Provider::Claude
            || !(self.output_schema || self.reports.is_some() || self.refused)
            || self.is_own_record(&event);
        let decoded = match self.provider {
            Provider::Codex => self.codex(&kind, &event),
            Provider::Claude => self.claude(&kind, &event, attributed),
        }?;
        let decoded = if self.reports.is_some() && attributed {
            self.report_event(&kind, &event, decoded, remaining)?
        } else {
            if self.capped_answer.is_some() {
                self.capped_claude_answer(&kind, &event, remaining)?;
            }
            decoded
        };
        // A refused turn keeps every check but publishes no answer.
        if self.refused {
            self.report_record = ReportRecord::default();
            return Ok(None);
        }
        Ok(decoded.filter(|(kind, _)| {
            !(self.compaction && matches!(kind, EventKind::AnswerSnapshot | EventKind::AnswerDelta))
        }))
    }

    /// Keep what the API's status says about the account: another prompt would
    /// meet the same refusal, whatever error the run ends with.
    fn note_api_status(&mut self, status: Option<u64>) {
        self.api_refused |= matches!(status, Some(401 | 402 | 403 | 429));
    }

    fn complete(&mut self) -> Result<(), Failure> {
        if self.terminal {
            return Err(Failure::protocol(
                "The CLI sent more than one terminal result.",
            ));
        }
        self.terminal = true;
        Ok(())
    }
}
