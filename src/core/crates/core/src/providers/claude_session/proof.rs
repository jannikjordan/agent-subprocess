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
use serde_json::{Map, Value};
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
    /// Set where the proof judges a version and no prompt waits for it.
    version: bool,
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
        Self { kind: Kind::Mode, version: false, function: RUN, settings, tools }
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

    /// The same proof of a version: an account that cannot show being closed
    /// says nothing about the version, so its parts only count as missing.
    pub(crate) fn of_a_version(self) -> Self {
        Self { version: true, ..self }
    }

    /// A part that depends on the account.
    fn of_the_account(&self, met: Option<bool>) -> Option<bool> {
        met.filter(|met| *met || !self.version)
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
        self.unmet(rule).contradicting()
    }

    /// The refusal of a rule, in the words of what is proven.
    fn unmet(&self, rule: &str) -> Failure {
        match self.kind {
            Kind::Key => api_key::mismatch(),
            Kind::Compact { mode: false, .. } => compact::refused(rule),
            _ => refused(self.function, rule),
        }
    }

    fn require(&self, met: bool, rule: &str) -> Result<(), Failure> {
        if met { Ok(()) } else { Err(self.refuse(rule)) }
    }

    /// Decide a reply after all its parts were read, each one shown, missing
    /// (`None`) or contradicted: a contradiction wins over whatever is missing.
    /// A missing part refuses too, but says nothing against being closed.
    fn verdict(&self, parts: &[(Option<bool>, &str)]) -> Result<(), Failure> {
        if let Some((_, rule)) = parts.iter().find(|(met, _)| *met == Some(false)) {
            return Err(self.refuse(rule));
        }
        match parts.iter().find(|(met, _)| met.is_none()) {
            Some((_, rule)) => Err(self.unmet(rule)),
            None => Ok(()),
        }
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
        let mut parts = Vec::new();
        if self.holds_to_the_mode() {
            parts.extend([
                (
                    member(reply, "remote_control_available").map(|available| *available == false),
                    "Claude did not report remote control as unavailable",
                ),
                (
                    self.of_the_account(personal_account(reply)),
                    "Claude did not report a personal subscription sign-in",
                ),
            ]);
        }
        let own_agents = |agents: &Value| {
            agents.as_array().is_some_and(|agents| agents.iter().all(built_in))
        };
        let commands = member(reply, "commands").map(|commands| match &self.kind {
            Kind::Compact { own, .. } => self.only_own_commands(commands, own),
            _ => empty_list(commands),
        });
        let own = "Claude loaded commands, skills or agents of its own setup";
        parts.extend([
            (commands, own),
            // Optional: only an absent member or an empty list.
            (Some(reply.get("skills").is_none_or(empty_list)), own),
            (member(reply, "agents").map(own_agents), own),
        ]);
        self.verdict(&parts)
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
        let (mut parts, managed) = self.sources(reply);
        let effective = member(reply, "effective").and_then(|effective| match managed {
            Some(managed) => Some(*effective == Value::Object(in_force(&self.settings, managed))),
            // What a managed source adds is unknown, what it may add is not.
            // Without the mode it may add nothing.
            None if self.holds_to_the_mode() => {
                (!may_be_in_force(&self.settings, effective)).then_some(false)
            }
            None => (effective.as_object() != Some(&self.settings)).then_some(false),
        });
        parts.push((effective, "a required setting is not in force"));
        if self.holds_to_the_mode() {
            parts.extend([
                (
                    member(reply, "remote_control_policy_lock_reason")
                        .map(|why| why.as_str().is_some_and(|why| !why.is_empty())),
                    "remote control is not locked",
                ),
                (
                    // Whether an organization serves settings depends on the account.
                    self.of_the_account(
                        member(reply, "served_settings_state").map(|state| *state == "ineligible"),
                    ),
                    "organization settings may apply to this account",
                ),
            ]);
        }
        self.verdict(&parts)
    }

    /// The parts of `sources`, and what a managed source adds if that is known.
    fn sources(&self, reply: &Value) -> (Vec<(Option<bool>, &'static str)>, Option<Map<String, Value>>) {
        const OTHER: &str = "another settings source is in force";
        const MANAGED: &str = "a managed settings source sets more than local calls allow";
        let Some(sources) = member(reply, "sources") else {
            return (vec![(None, "Claude did not name its settings sources")], None);
        };
        let (flags, policy) = match sources.as_array().map(Vec::as_slice) {
            Some([flags]) => (flags, None),
            // A managed record is judged only with the mode.
            Some([flags, policy]) if self.holds_to_the_mode() => (flags, Some(policy)),
            _ => return (vec![(Some(false), OTHER)], None),
        };
        // The flag record holds its name and the settings, nothing else.
        let only_ours = flags.as_object().is_some_and(|record| {
            record.keys().all(|name| name == "source" || name == "settings")
        });
        let ours = source(flags, "flagSettings", |settings| settings.as_object() == Some(&self.settings));
        let mut parts = vec![(if only_ours { ours } else { Some(false) }, OTHER)];
        let Some(policy) = policy else {
            let known = parts[0].0 == Some(true);
            return (parts, known.then(Map::new));
        };
        let allowed = |settings: &Value| settings.as_object().is_some_and(judged);
        let named = policy["source"] == "policySettings";
        parts.push((source(policy, "policySettings", allowed), if named { MANAGED } else { OTHER }));
        let managed = policy["settings"].as_object().filter(|_| parts[1].0 == Some(true)).cloned();
        (parts, managed)
    }

    /// Check the reply to `mcp_status` of a run without app servers.
    pub(crate) fn no_servers(&self, reply: &Value) -> Result<(), Failure> {
        let servers = member(reply, "mcpServers");
        let checked = self.verdict(&[(servers.map(empty_list), "an MCP server is loaded")]);
        offering(checked, servers.is_some_and(loaded))
    }

    /// Check a `system/init` record, the first report after the prompt.
    pub(crate) fn report(&self, record: &Value) -> Result<(), Failure> {
        let offered = loaded(&record["mcp_servers"])
            || names(&record["tools"]).is_some_and(|tools| !self.allows(&tools));
        offering(self.judge_report(record), offered)
    }

    fn allows(&self, tools: &[&str]) -> bool {
        tools.iter().all(|tool| self.tools.iter().any(|allowed| allowed == tool))
    }

    fn judge_report(&self, record: &Value) -> Result<(), Failure> {
        if !self.is_of_a_key() {
            self.own_setup(record)?;
        }
        let tools = names(&record["tools"]).is_some_and(|tools| self.allows(&tools));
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
///
/// None when the reply leaves out what would name the account and says nothing
/// against a personal one.
fn personal_account(initialize: &Value) -> Option<bool> {
    let account = member(initialize, "account")?;
    if !account.is_object() {
        return Some(false);
    }
    let organization = |plan: &str| {
        let plan = plan.to_ascii_lowercase();
        ["team", "enterprise", "business"].iter().any(|kind| plan.contains(kind))
    };
    all_shown([
        member(account, "apiProvider").map(|provider| *provider == "firstParty"),
        Some(account.get("apiKeySource").is_none() && account.get("tokenSource").is_none()),
        member(account, "subscriptionType")
            .map(|plan| plan.as_str().is_some_and(|plan| !plan.is_empty() && !organization(plan))),
    ])
}

/// A member that is there. `null` says no more than a missing one.
fn member<'a>(reply: &'a Value, name: &str) -> Option<&'a Value> {
    reply.get(name).filter(|value| !value.is_null())
}

/// A record of `sources`: one named otherwise contradicts, one without its
/// settings shows nothing.
fn source(record: &Value, name: &str, allowed: impl FnOnce(&Value) -> bool) -> Option<bool> {
    if record["source"] != name {
        return Some(false);
    }
    member(record, "settings").map(allowed)
}

/// Whether these effective settings can be the flag settings with what some
/// managed source may add.
fn may_be_in_force(flags: &Map<String, Value>, effective: &Value) -> bool {
    let Some(effective) = effective.as_object() else { return false };
    let added: Map<String, Value> = effective
        .iter()
        .filter_map(|(name, value)| {
            let beyond = match (flags.get(name), value) {
                (Some(ours), value) if ours == value => return None,
                (Some(Value::Object(ours)), Value::Object(theirs)) => Value::Object(
                    theirs.iter().filter(|(name, value)| ours.get(*name) != Some(*value))
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect(),
                ),
                _ => value.clone(),
            };
            Some((name.clone(), beyond))
        })
        .collect();
    judged(&added) && in_force(flags, added) == *effective
}

/// One contradiction decides; otherwise every part has to be there.
fn all_shown(parts: [Option<bool>; 3]) -> Option<bool> {
    if parts.contains(&Some(false)) {
        return Some(false);
    }
    parts.into_iter().collect::<Option<Vec<_>>>().map(|_| true)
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

/// Whether a list names something. A missing list names nothing.
fn loaded(list: &Value) -> bool {
    list.as_array().is_some_and(|list| !list.is_empty())
}

/// Mark a refusal of a proof where the CLI showed a tool or a server it offers.
fn offering(checked: Result<(), Failure>, offered: bool) -> Result<(), Failure> {
    checked.map_err(|failure| if offered { failure.defect() } else { failure })
}

#[cfg(test)]
pub(crate) mod tests;
