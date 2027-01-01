//! What a run sends out: its events and its result.

use super::frames::RunIdentity;
use crate::base::failure::Failure;
use crate::providers::{EventKind, Provider};
use crate::rules::tool_inventory::ToolInventory;
use crate::run::reports::TaskReport;
use crate::run::run_usage::RunUsage;
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

pub(crate) enum RunEvent {
    Plain(EventKind, Option<String>),
    Report(TaskReport),
    Usage(RunUsage),
    ToolInventory(ToolInventory),
    AppTool(crate::providers::claude_session::app_tools::ToolEvent),
}

pub(super) struct RunEventFrame<'a> {
    activity: Option<String>,
    pub(super) kind: &'static str,
    provider: &'static str,
    report: Option<TaskReport>,
    usage_summary: Option<RunUsage>,
    tool_inventory: Option<ToolInventory>,
    app_tool: Option<crate::providers::claude_session::app_tools::ToolEvent>,
    run_id: &'a str,
    sequence: u64,
    text: Option<String>,
}

impl Serialize for RunEventFrame<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut frame = serializer.serialize_map(None)?;
        let plain = self.usage_summary.is_none() && self.tool_inventory.is_none() && self.app_tool.is_none();
        if plain {
            frame.serialize_entry("activity", &self.activity)?;
        }
        frame.serialize_entry("kind", self.kind)?;
        frame.serialize_entry("provider", self.provider)?;
        if let Some(report) = &self.report {
            frame.serialize_entry("report", report)?;
        }
        frame.serialize_entry("run_id", self.run_id)?;
        frame.serialize_entry("sequence", &self.sequence)?;
        if let Some(summary) = self.usage_summary {
            frame.serialize_entry("usage_summary", &summary)?;
        } else if let Some(inventory) = &self.tool_inventory {
            frame.serialize_entry("tool_inventory", inventory)?;
        } else if let Some(tool) = &self.app_tool {
            frame.serialize_entry("app_tool", tool)?;
        } else {
            frame.serialize_entry("text", &self.text)?;
        }
        frame.serialize_entry("type", "event")?;
        frame.end()
    }
}

impl RunEvent {
    pub(super) fn frame(self, run: &RunIdentity, sequence: u64) -> RunEventFrame<'_> {
        let mut frame = RunEventFrame {
            activity: None,
            kind: "started",
            provider: run.provider.name(),
            report: None,
            usage_summary: None,
            tool_inventory: None,
            app_tool: None,
            run_id: &run.run_id,
            sequence,
            text: None,
        };
        match self {
            Self::Plain(kind, value) => {
                frame.kind = kind.name();
                match kind {
                    EventKind::Activity => frame.activity = value,
                    EventKind::AnswerDelta | EventKind::AnswerSnapshot => frame.text = value,
                    EventKind::Started => {}
                }
            }
            Self::Report(report) => {
                frame.kind = "report";
                frame.report = Some(report);
            }
            Self::Usage(summary) => {
                frame.kind = "usage";
                frame.usage_summary = Some(summary);
            }
            Self::ToolInventory(inventory) => {
                frame.kind = "tool_inventory";
                frame.tool_inventory = Some(inventory);
            }
            Self::AppTool(tool) => {
                frame.kind = "app_tool";
                frame.app_tool = Some(tool);
            }
        }
        frame
    }
}

pub(crate) struct RunResult {
    pub(crate) run_id: String,
    pub(crate) provider: &'static str,
    pub(crate) status: &'static str,
    pub(crate) text: Option<String>,
    pub(crate) error: Option<Value>,
    pub(crate) native_session_id: Option<String>,
    pub(crate) actual_model: Option<String>,
    pub(crate) resolved_model: Option<String>,
    pub(crate) usage: Option<Map<String, Value>>,
    pub(crate) usage_summary: Option<RunUsage>,
    pub(crate) auth_source: Option<crate::account::auth::AuthSource>,
    pub(crate) partial_text: Option<String>,
    pub(crate) usage_readings: Vec<crate::account::auth::Window>,
    pub(crate) image_cleanup_error: Option<&'static str>,
    /// The CLI's own sentence for a compaction that failed.
    pub(crate) compact_message: Option<String>,
    pub(crate) tool_inventory: Option<ToolInventory>,
    // Keep exact decimals out of serde_json::Value through the final write.
    pub(crate) structured_output: Option<Box<RawValue>>,
    pub(crate) artifacts: Vec<crate::run::artifacts::Artifact>,
}

impl Serialize for RunResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut result = serializer.serialize_map(None)?;
        result.serialize_entry("actual_model", &self.actual_model)?;
        if !self.artifacts.is_empty() {
            result.serialize_entry("artifacts", &self.artifacts)?;
        }
        if let Some(message) = &self.compact_message {
            result.serialize_entry("compact_message", message)?;
        }
        let error_code = self.error.as_ref().and_then(|error| error["code"].as_str());
        if let Some(source) = crate::account::auth::result_source(self.auth_source, error_code) {
            result.serialize_entry(crate::account::auth::AUTH_SOURCE, &source)?;
        }
        if let Some(model) = &self.resolved_model {
            result.serialize_entry("resolved_model", model)?;
        }
        result.serialize_entry("error", &self.error)?;
        result.serialize_entry("native_session_id", &self.native_session_id)?;
        result.serialize_entry("provider", self.provider)?;
        result.serialize_entry("run_id", &self.run_id)?;
        result.serialize_entry("status", self.status)?;
        if let Some(output) = &self.structured_output {
            result.serialize_entry("structured_output", output)?;
        }
        result.serialize_entry("text", &self.text)?;
        result.serialize_entry("usage", &self.usage)?;
        if let Some(summary) = self.usage_summary {
            result.serialize_entry("usage_summary", &summary)?;
        }
        if let Some(partial_text) = &self.partial_text {
            result.serialize_entry("limits_hit", &[crate::rules::turn_limit::FEATURE])?;
            result.serialize_entry("partial_text", partial_text)?;
        }
        if !self.usage_readings.is_empty() {
            let readings: Vec<_> = self.usage_readings.iter().map(crate::account::auth::Window::to_json).collect();
            result.serialize_entry("usage_readings", &readings)?;
        }
        if let Some(reason) = self.image_cleanup_error {
            result.serialize_entry("image_cleanup_error", &json!({
                "code": "image_cleanup_failed",
                "reason": reason,
            }))?;
        }
        if let Some(inventory) = &self.tool_inventory {
            result.serialize_entry("tool_inventory", inventory)?;
        }
        result.end()
    }
}

pub(super) enum Finished {
    Run {
        result: Box<RunResult>,
        truncated: bool,
    },
    Other(Value),
}

impl Serialize for Finished {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Run { result, truncated } => {
                let mut frame = serializer.serialize_map(None)?;
                frame.serialize_entry("result", result)?;
                if *truncated {
                    frame.serialize_entry("truncated", truncated)?;
                }
                frame.serialize_entry("type", "finished")?;
                frame.end()
            }
            Self::Other(frame) => frame.serialize(serializer),
        }
    }
}

/// A failed run result for a request the core rejected or stopped.
pub fn failed_result(run_id: &str, provider: Provider, failure: &Failure) -> RunResult {
    RunResult {
        run_id: run_id.to_owned(),
        provider: provider.name(),
        status: "failed",
        text: None,
        error: Some(failure.to_json()),
        native_session_id: None,
        actual_model: None,
        resolved_model: None,
        usage: None,
        usage_summary: None,
        auth_source: None,
        partial_text: None,
        tool_inventory: None,
        structured_output: None,
        artifacts: Vec::new(),
        usage_readings: Vec::new(),
        image_cleanup_error: None,
        compact_message: None,
    }
}
