//! What a held Claude process has to show before it gets the prompt: the
//! switches in force, the launch's settings as the only source, no connection
//! from outside and no organization policy. A later report that says otherwise
//! ends the run. Nothing read here reaches events, errors or logs.

use crate::account::auth::api_key;
use super::codec;
use crate::account::local_only::judged;
use crate::base::failure::Failure;
use crate::providers::{compaction, local_only_switches};
use crate::rules::compact;
use crate::rules::local_only::refused;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::ffi::OsString;
use std::sync::OnceLock;

const RUN: &str = "This Claude run";
const COMPACTION: &str = "This compaction";
pub(crate) const APP_TOOLS_RUN: &str = "This app tools run";
/// The tool that `--json-schema` adds.
const SCHEMA_TOOL: &str = "StructuredOutput";

/// The expectation of one held process. It is passed to the exchange that
/// holds the prompt.
pub(crate) struct Proof {
    kind: Kind,
    /// The function a refusal names.
    function: &'static str,
    /// The flag settings Claude has to report, with every switch.
    settings: Map<String, Value>,
    /// The tools `system/init` may name.
    tools: Vec<String>,
}

/// What a proof is of.
enum Kind {
    /// "Local calls only".
    Mode,
    /// The API key alone.
    Key,
    /// `compact()`, the one launch that takes a command of the CLI. `mode`
    /// adds everything that "local calls only" asks for.
    Compact {
        mode: bool,
        /// The commands and skills `initialize` listed, all of them the CLI's own.
        own: OnceLock<HashSet<String>>,
    },
}

fn operand<'a>(argv: &'a [OsString], flag: &str) -> Option<&'a str> {
    let at = argv.iter().position(|arg| arg == flag)?;
    argv.get(at + 1)?.to_str()
}

impl Proof {
    /// The proof of "local calls only" for this command line. The switches are
    /// expected even if the command line lacks one.
    pub(crate) fn local_only(argv: &[OsString]) -> Self {
        let mut settings = flag_settings(argv);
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
        Self { kind: Kind::Mode, function: RUN, settings, tools }
    }

    /// The proof that nothing but Claude's own `compact` answers `/compact`.
    pub(crate) fn compact(argv: &[OsString], mode: bool) -> Self {
        let kind = Kind::Compact { mode, own: OnceLock::new() };
        let proof = Self { kind, function: COMPACTION, ..Self::local_only(argv) };
        match mode {
            true => proof,
            // Without the mode none of its switches is asked for.
            false => Self { settings: flag_settings(argv), ..proof },
        }
    }

    /// The proof that a run with an API key signs in with it and nothing else.
    pub(crate) fn api_key(argv: &[OsString]) -> Self {
        Self { kind: Kind::Key, ..Self::local_only(argv) }
    }

    /// Whether the proof is of an API key alone.
    pub(crate) fn is_of_a_key(&self) -> bool {
        matches!(self.kind, Kind::Key)
    }

    /// Whether everything "local calls only" asks for has to be shown.
    fn holds_to_the_mode(&self) -> bool {
        matches!(self.kind, Kind::Mode | Kind::Compact { mode: true, .. })
    }

    /// Whether the settings and MCP servers have to be shown as well.
    pub(crate) fn asks_settings(&self) -> bool {
        !self.is_of_a_key()
    }

    /// The proof of an app tools run, so that a refusal names that function.
    pub(crate) fn for_app_tools(argv: &[OsString]) -> Self {
        Self { function: APP_TOOLS_RUN, ..Self::local_only(argv) }
    }

    /// The failure of an answer that is missing, repeated or unreadable.
    pub(crate) fn unproven(&self) -> Failure {
        match self.kind {
            Kind::Key => api_key::mismatch(),
            Kind::Compact { mode: false, .. } => compact::unproven(),
            _ => refused(self.function, "Claude did not prove that everything is closed"),
        }
    }

    /// The failure of anything that says the run is not closed.
    pub(crate) fn refuse(&self, rule: &str) -> Failure {
        match self.kind {
            Kind::Key => api_key::mismatch(),
            Kind::Compact { mode: false, .. } => compact::refused(rule),
            _ => refused(self.function, rule),
        }
        .contradicting()
    }

    fn require(&self, met: bool, rule: &str) -> Result<(), Failure> {
        if met { Ok(()) } else { Err(self.refuse(rule)) }
    }

    /// Claude reports the life of every queued command. A proven run queues one,
    /// the core's own prompt `own`: a report about another one, or about none,
    /// means that something else queued work. Returns whether `record` is one.
    pub(crate) fn lifecycle(&self, record: &Value, own: &str) -> Result<bool, Failure> {
        let reported = record["type"] == "command_lifecycle";
        self.require(
            !reported || record["command_uuid"] == own,
            "Claude reported a command that the run did not send",
        )?;
        Ok(reported)
    }

    /// Check the reply to `initialize`.
    pub(crate) fn initialized(&self, reply: &Value) -> Result<(), Failure> {
        if self.is_of_a_key() {
            return self.require(api_key::account_names_the_key(&reply["account"]), "");
        }
        if self.holds_to_the_mode() {
            self.require(
                reply["remote_control_available"] == false,
                "Claude did not report remote control as unavailable",
            )?;
            self.require(
                personal_subscription(&reply["account"]),
                "Claude did not report a personal subscription sign-in",
            )?;
        }
        let commands = match &self.kind {
            Kind::Compact { own, .. } => self.only_own_commands(&reply["commands"], own),
            _ => empty_list(&reply["commands"]),
        };
        self.require(
            commands
                && reply.get("skills").is_none_or(empty_list)
                && reply["agents"].as_array().is_some_and(|agents| agents.iter().all(built_in)),
            "Claude loaded commands, skills or agents of its own setup",
        )
    }

    /// Every command is the CLI's own and one of them alone answers to
    /// `compact`. A foreign skill or command of that name takes the mark away.
    fn only_own_commands(&self, commands: &Value, own: &OnceLock<HashSet<String>>) -> bool {
        let Some(list) = commands.as_array() else {
            return false;
        };
        let marked = list.iter().all(|command| command["builtin"] == true);
        if !marked || !codec::supports_builtin(commands, compaction::COMMAND) {
            return false;
        }
        let names = list.iter().flat_map(|command| {
            let aliases = command["aliases"].as_array().into_iter().flatten();
            std::iter::once(&command["name"]).chain(aliases)
        });
        // A second reply would widen nothing: it does not fit the exchange.
        own.set(names.filter_map(Value::as_str).map(str::to_owned).collect()).is_ok()
    }

    /// Check the reply to `get_settings`. A managed source may stand next to
    /// the flag settings if it passes the check made before the start.
    pub(crate) fn settings(&self, reply: &Value) -> Result<(), Failure> {
        let flags = json!({"source": "flagSettings", "settings": self.settings});
        let managed = match reply["sources"].as_array().map(Vec::as_slice) {
            Some([first]) if *first == flags => Map::new(),
            Some([first, second])
                if self.holds_to_the_mode() && *first == flags && second["source"] == "policySettings" => {
                second["settings"].as_object().filter(|settings| judged(settings)).cloned()
                    .ok_or_else(|| self.refuse("a managed settings source sets more than local calls allow"))?
            }
            _ => return Err(self.refuse("another settings source is in force")),
        };
        self.require(
            reply["effective"] == Value::Object(in_force(&self.settings, managed)),
            "a required setting is not in force",
        )?;
        if !self.holds_to_the_mode() {
            return Ok(());
        }
        self.require(
            reply["remote_control_policy_lock_reason"].as_str().is_some_and(|why| !why.is_empty()),
            "remote control is not locked",
        )?;
        self.require(
            reply["served_settings_state"] == "ineligible",
            "organization settings may apply to this account",
        )
    }

    /// Check the reply to `mcp_status` of a run without app servers.
    pub(crate) fn no_servers(&self, reply: &Value) -> Result<(), Failure> {
        self.require(empty_list(&reply["mcpServers"]), "an MCP server is loaded")
    }

    /// Check a `system/init` record, the first report after the prompt.
    pub(crate) fn report(&self, record: &Value) -> Result<(), Failure> {
        if !self.is_of_a_key() {
            self.own_setup(record)?;
        }
        let tools = names(&record["tools"]).is_some_and(|tools| {
            tools.iter().all(|tool| self.tools.iter().any(|allowed| allowed == tool))
        });
        self.require(
            tools
                && empty_list(&record["mcp_servers"])
                && record["permissionMode"] == "dontAsk"
                && if self.is_of_a_key() {
                    api_key::report_names_the_key(record)
                } else {
                    record["apiKeySource"] == "none"
                },
            "Claude reported tools, servers or a mode that the run did not ask for",
        )
    }

    /// What `system/init` says about commands, skills, agents and plugins. A
    /// tool that starts agents is not among the tools any run asks for, so
    /// agents are not judged by name.
    pub(crate) fn own_setup(&self, record: &Value) -> Result<(), Failure> {
        let plugins = record["plugins"].as_array().filter(|plugins| {
            plugins.iter().all(|plugin| plugin["path"] == "builtin")
        });
        let listed = |value: &Value| match &self.kind {
            // Only what `initialize` showed to be the CLI's own.
            Kind::Compact { own, .. } => names(value).zip(own.get())
                .is_some_and(|(names, own)| names.iter().all(|name| own.contains(*name))),
            _ => empty_list(value),
        };
        let unambiguous = !matches!(self.kind, Kind::Compact { .. })
            || super::codec::offers(record, "compact") == Some(true);
        self.require(
            unambiguous
                && listed(&record["slash_commands"])
                && listed(&record["skills"])
                && names(&record["agents"]).is_some()
                && plugins.is_some_and(|plugins| distinct(plugins.iter().map(|plugin| &plugin["name"]))),
            "Claude reported commands, skills, agents or plugins of its own setup",
        )
    }
}

fn flag_settings(argv: &[OsString]) -> Map<String, Value> {
    operand(argv, "--settings")
        .and_then(|settings| serde_json::from_str(settings).ok())
        .unwrap_or_default()
}

/// The running process has to show a personal subscription itself. It reports
/// no key or token source then, and its plan name is a display name.
///
/// No list of display names belongs here: they change without notice. The
/// status check before the start admits only Pro and Max by their fixed names.
/// What protects a run whose account changed in between is the proof's
/// `served_settings_state == "ineligible"`.
fn personal_subscription(account: &Value) -> bool {
    let plan = account["subscriptionType"].as_str().filter(|plan| !plan.is_empty());
    let organization = |plan: &str| {
        let plan = plan.to_ascii_lowercase();
        ["team", "enterprise", "business"].iter().any(|kind| plan.contains(kind))
    };
    account["apiProvider"] == "firstParty"
        && account.get("apiKeySource").is_none()
        && account.get("tokenSource").is_none()
        && plan.is_some_and(|plan| !organization(plan))
}

/// The flag settings with what the judged managed source adds.
fn in_force(flags: &Map<String, Value>, managed: Map<String, Value>) -> Map<String, Value> {
    let mut all = flags.clone();
    for (name, value) in managed {
        match (all.get_mut(&name), value) {
            (Some(Value::Object(ours)), Value::Object(theirs)) => ours.extend(theirs),
            (_, value) => {
                all.insert(name, value);
            }
        }
    }
    all
}

/// An agent with a mark of its origin has to be a built-in one. Today's CLI
/// gives no mark, so its names are not judged.
fn built_in(agent: &Value) -> bool {
    agent.get("source").is_none_or(|source| source == "built-in" || source == "builtin")
}

fn empty_list(value: &Value) -> bool {
    value.as_array().is_some_and(Vec::is_empty)
}

fn distinct<'a>(mut names: impl Iterator<Item = &'a Value>) -> bool {
    let mut seen = HashSet::new();
    names.all(|name| name.as_str().is_some_and(|name| seen.insert(name)))
}

/// The entries of a list of names without repeats.
fn names(value: &Value) -> Option<Vec<&str>> {
    let list = value.as_array()?;
    distinct(list.iter()).then(|| list.iter().filter_map(Value::as_str).collect())
}

#[cfg(test)]
pub(crate) mod tests;
