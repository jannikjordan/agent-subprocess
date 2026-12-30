//! What a held Claude process has to show before it gets the prompt: the
//! switches in force, the launch's settings as the only source, no connection
//! from outside and no organization policy. A later report that says otherwise
//! ends the run. Nothing read here reaches events, errors or logs.

use crate::base::failure::Failure;
use crate::providers::local_only_switches;
use crate::rules::local_only::refused;
use serde_json::{Map, Value, json};
use std::ffi::OsString;

const FUNCTION: &str = "This Claude run";
/// The tool that `--json-schema` adds.
const SCHEMA_TOOL: &str = "StructuredOutput";

/// The expectation of one held process. It is passed to the exchange that
/// holds the prompt.
pub(crate) struct Proof {
    /// The flag settings Claude has to report, with every switch.
    settings: Map<String, Value>,
    /// The tools `system/init` may name.
    tools: Vec<String>,
}

fn operand<'a>(argv: &'a [OsString], flag: &str) -> Option<&'a str> {
    let at = argv.iter().position(|arg| arg == flag)?;
    argv.get(at + 1)?.to_str()
}

impl Proof {
    /// The proof of "local calls only" for this command line. The switches are
    /// expected even if the command line lacks one.
    pub(crate) fn local_only(argv: &[OsString]) -> Self {
        let mut settings: Map<String, Value> = operand(argv, "--settings")
            .and_then(|settings| serde_json::from_str(settings).ok())
            .unwrap_or_default();
        settings.extend(local_only_switches());
        let mut tools: Vec<String> = operand(argv, "--tools")
            .into_iter()
            .flat_map(|tools| tools.split(','))
            .filter(|tool| !tool.is_empty())
            .map(str::to_owned)
            .collect();
        if operand(argv, "--json-schema").is_some() {
            tools.push(SCHEMA_TOOL.to_owned());
        }
        Self { settings, tools }
    }

    /// The failure of an answer that is missing, repeated or unreadable.
    pub(crate) fn unproven() -> Failure {
        refused(FUNCTION, "Claude did not prove that everything is closed")
    }

    /// Check the reply to `initialize`.
    pub(crate) fn initialized(&self, reply: &Value) -> Result<(), Failure> {
        let account = &reply["account"];
        require(
            reply["remote_control_available"] == false,
            "Claude did not report remote control as unavailable",
        )?;
        require(
            account["apiProvider"] == "firstParty"
                && (account["apiKeySource"].is_null() || account["apiKeySource"] == "none"),
            "Claude did not report a subscription sign-in",
        )
    }

    /// Check the reply to `get_settings`.
    pub(crate) fn settings(&self, reply: &Value) -> Result<(), Failure> {
        let expected = Value::Object(self.settings.clone());
        require(reply["effective"] == expected, "a required setting is not in force")?;
        require(
            reply["sources"]
                == json!([{"source": "flagSettings", "settings": expected}]),
            "another settings source is in force",
        )?;
        require(
            reply["remote_control_policy_lock_reason"].as_str().is_some_and(|why| !why.is_empty()),
            "remote control is not locked",
        )?;
        require(
            reply["served_settings_state"] == "ineligible",
            "organization settings may apply to this account",
        )
    }

    /// Check the reply to `mcp_status` of a run without app servers.
    pub(crate) fn no_servers(&self, reply: &Value) -> Result<(), Failure> {
        require(
            reply["mcpServers"].as_array().is_some_and(Vec::is_empty),
            "an MCP server is loaded",
        )
    }

    /// Check a `system/init` record, the first report after the prompt.
    pub(crate) fn report(&self, record: &Value) -> Result<(), Failure> {
        let empty = |name: &str| {
            record.get(name).is_none_or(|list| list.as_array().is_some_and(Vec::is_empty))
        };
        let tools = record["tools"].as_array().is_some_and(|tools| {
            tools.iter().all(|tool| {
                tool.as_str().is_some_and(|tool| self.tools.iter().any(|allowed| allowed == tool))
            })
        });
        require(
            tools
                && record["mcp_servers"].as_array().is_some_and(Vec::is_empty)
                && empty("slash_commands")
                && empty("skills")
                && record["permissionMode"] == "dontAsk"
                && record["apiKeySource"] == "none",
            "Claude reported tools, servers or a mode that the run did not ask for",
        )
    }
}

fn require(met: bool, rule: &str) -> Result<(), Failure> {
    if met { Ok(()) } else { Err(refused(FUNCTION, rule)) }
}

#[cfg(test)]
pub(crate) mod tests;
