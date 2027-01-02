//! The status of one run or chat, in the order of the feature registry.

mod admission;
mod api_key;
mod app;
mod chat;
mod evaluate;
mod model;
mod native;

pub(crate) use app::PROFILE as APP_PROFILE;

use crate::rules::api_key as key_rules;
use crate::rules::sub_agents;
use super::Status;
use super::facts::{Candidate, ChatFacts, Facts, RunFacts};
use crate::install::compat::CODEX_ISOLATED_MINIMUM;
use crate::rules::evidence;
use crate::providers::{Provider, compaction};
use crate::rules::run_rules::{NativeTool, table};
use crate::system::platform::Platform;
use serde_json::Value;

/// The selectors of a `run` or `interactive` question, each one of its closed
/// values, with the defaults of its operation filled in.
#[derive(Debug)]
pub(crate) struct RunQuery {
    pub(crate) chat: bool,
    pub(crate) permissions: String,
    pub(crate) session: String,
    pub(crate) resume: bool,
    pub(crate) selected: Vec<&'static str>,
    pub(crate) approval_mode: String,
    /// As written: a value that is no list of tools is refused.
    pub(crate) native_tools: Value,
}

impl RunQuery {
    /// A run is ephemeral unless it says otherwise. A chat is persistent and,
    /// where the question names no profile, runs `user_cli`. None for a resume
    /// that is not persistent.
    pub(crate) fn new(
        chat: bool,
        permissions: String,
        session: Option<String>,
        resume: bool,
        selected: Vec<&'static str>,
        approval_mode: String,
        native_tools: Value,
    ) -> Option<Self> {
        let session = session
            .unwrap_or_else(|| if chat { "persistent" } else { "ephemeral" }.to_owned());
        let permissions = match permissions.as_str() {
            "prompt_only" if chat => "user_cli".to_owned(),
            _ => permissions,
        };
        (!resume || session == "persistent").then_some(Self {
            chat,
            permissions,
            session,
            resume,
            selected,
            approval_mode,
            native_tools,
        })
    }

    /// Whether the question carries a value for `native_tools`, registered or not.
    pub(super) fn names_native_tools(&self) -> bool {
        match &self.native_tools {
            Value::Null => false,
            Value::Bool(set) => *set,
            Value::Number(number) => number.as_f64() != Some(0.0),
            Value::String(text) => !text.is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Object(members) => !members.is_empty(),
        }
    }

    /// The written tool names; a value that is no list counts as one unknown name.
    pub(super) fn native_tools(&self) -> Vec<Option<&str>> {
        match self.native_tools.as_array() {
            Some(items) => items.iter().map(Value::as_str).collect(),
            None => vec![None],
        }
    }
}

/// The templates of an image generation: one feature of the registry and the
/// native tool it composes with.
const IMAGE_INPUT: &str = "image_input";
const IMAGE_GENERATION: &str = "image_generation";
const USAGE_HEADROOM: &str = "usage_headroom";
const ADMISSION: [&str; 2] = [USAGE_HEADROOM, IMAGE_INPUT];

/// One question and the facts it is answered from.
struct Ask<'a> {
    query: &'a RunQuery,
    tools: &'a [NativeTool],
    facts: &'a Facts,
    platform: Platform,
}

impl Ask<'_> {
    fn retention(&self) -> &str {
        if self.query.resume { "resume" } else { &self.query.session }
    }

    fn label(&self) -> &'static str {
        match self.facts.provider {
            Provider::Codex => "Codex",
            Provider::Claude => "Claude",
        }
    }

    fn run_facts(&self) -> Option<&RunFacts> {
        self.facts.run.as_ref()
    }

    fn chat_facts(&self) -> Option<&ChatFacts> {
        self.facts.interactive.as_deref()
    }

    /// The facts of the operation asked about.
    fn candidate(&self) -> Option<&Candidate> {
        if self.query.chat {
            self.chat_facts().map(|facts| &facts.candidate)
        } else {
            self.run_facts().map(|facts| &facts.candidate)
        }
    }

    fn operation(&self) -> &'static str {
        if self.query.chat { "interactive" } else { "run" }
    }

    /// The problem a route has, where the worker reported that route.
    fn route(&self, key: &str) -> Option<&Option<String>> {
        let checks = &self.candidate()?.route_checks;
        checks.iter().find_map(|(route, problem)| (route == key).then_some(problem))
    }

    /// The facts of the candidate's version as numbers.
    fn version(&self) -> Option<[u32; 3]> {
        crate::install::compat::banner_release(self.facts.provider, self.candidate()?.version.as_deref()?)
    }

    /// (profile, retention) the selected names take.
    fn route_of<'b>(&'b self, names: &[&str]) -> (&'b str, &'b str) {
        let has = |name| names.contains(&name);
        let profile = if has("user_cli") {
            "user_cli"
        } else if has("workspace_read") {
            "workspace_read"
        } else {
            &self.query.permissions
        };
        let keep = if has("resume") {
            "resume"
        } else if has("persistent") {
            "persistent"
        } else {
            self.retention()
        };
        (profile, keep)
    }

    fn selects_admission(&self) -> bool {
        self.query.selected.iter().any(|name| ADMISSION.contains(name))
    }

    /// Images as templates of a Codex generation take both parts.
    fn templated(&self, name: &str) -> bool {
        !self.query.chat
            && self.facts.provider == Provider::Codex
            && matches!(self.tools, [(IMAGE_GENERATION, _)])
            && (name == IMAGE_INPUT
                || name == IMAGE_GENERATION && self.query.selected.contains(&IMAGE_INPUT))
    }
}

/// Every feature, then every native tool.
pub(super) fn statuses(
    query: &RunQuery,
    tools: &[NativeTool],
    facts: &Facts,
    platform: Platform,
) -> Vec<Status> {
    let ask = Ask { query, tools, facts, platform };
    if query.permissions == APP_PROFILE {
        return api_key::close(&ask, app::statuses(&ask));
    }
    let mut statuses: Vec<Status> = table::DISCOVERY_FEATURES
        .iter()
        .filter_map(|&name| feature(&ask, name))
        .collect();
    // A chat lists native tools only when the question names one.
    if !query.chat || !tools.is_empty() {
        statuses.extend(table::NATIVE_TOOLS.iter().map(|&(name, _)| tool(&ask, name)));
    }
    for status in &mut statuses {
        isolated_floor(&ask, status);
    }
    api_key::close(&ask, statuses)
}

/// Whether this question lists the feature, by its scope in the registry.
fn listed(ask: &Ask, name: &str) -> bool {
    match table::DISCOVERY_SCOPES.iter().find(|(scoped, _)| *scoped == name) {
        Some((_, "run")) => !ask.query.chat,
        Some((_, "chat")) => ask.query.chat,
        Some(_) => ask.query.selected.contains(&name),
        None => true,
    }
}

/// One registry feature; None where the question does not list it.
fn feature(ask: &Ask, name: &'static str) -> Option<Status> {
    // A run's `sub_agents` is its native tool, which `tool` answers for.
    if !listed(ask, name) || (name == sub_agents::FEATURE && !ask.query.chat) {
        return None;
    }
    if let Some(part) = app::part_refusal(name) {
        return Some(part);
    }
    if name == key_rules::FEATURE {
        return Some(api_key::status(ask));
    }
    if model::is_model_feature(name) {
        return Some(model::status(ask, name));
    }
    if ADMISSION.contains(&name) {
        return Some(if ask.templated(name) {
            admission::templated(ask, name)
        } else {
            admission::status(ask, name, false)
        });
    }
    if ask.selects_admission() && !matches!(name, "text" | "timeout") {
        return Some(admission::other_combination(name));
    }
    let names: Vec<&str> = ask.query.selected.iter().copied().chain([name]).collect();
    let metered = |feature: &&str| {
        table::RUN_USAGE_FEATURES.contains(feature)
            || [crate::rules::turn_limit::FEATURE, crate::run::run_usage::TURN_USAGE].contains(feature)
    };
    if !ask.tools.is_empty() && !names.iter().any(metered) {
        return Some(native::status(ask, name, &names, ask.tools));
    }
    Some(plain(ask, name, &names))
}

/// A feature judged by the selection rules and the worker's facts alone.
fn plain(ask: &Ask, name: &'static str, names: &[&str]) -> Status {
    let mut status = match evaluate::refusal(ask, names) {
        Some((code, message)) => {
            let limit = code == "limit_unsupported";
            Status {
                remedy: limit.then(|| crate::rules::turn_limit::REMEDY.to_owned()),
                ..Status::closed(name, &code, message)
            }
        }
        None => open_plain(ask, name, names),
    };
    if ask.query.chat && ask.retention() == "ephemeral" {
        status.minimum_version = ask.chat_facts().map(|facts| facts.minimum_version.clone());
    }
    if name == crate::run::run_usage::TURN_USAGE {
        status.live_verified = Some(status.available);
    }
    status
}

/// Live text of a restricted Codex run takes the isolated thread. Its floor
/// closes every row of a selection that asks for it, and the live text row
/// names it.
fn isolated_floor(ask: &Ask, status: &mut Status) {
    let names: Vec<&str> = ask.query.selected.iter().copied().chain([status.name]).collect();
    let live = names.contains(&evidence::ANSWER_DELTAS);
    let restricted = !ask.query.chat && ask.route_of(&names).0 == "prompt_only";
    if !live || !restricted || ask.facts.provider != Provider::Codex || !status.available {
        return;
    }
    let [major, minor, patch] = CODEX_ISOLATED_MINIMUM;
    let minimum = format!("{major}.{minor}.{patch}");
    if ask.version().is_none_or(|version| version < CODEX_ISOLATED_MINIMUM) {
        let message = table::STATUS_ISOLATED_MINIMUM
            .replace("{label}", ask.label())
            .replace("{version}", &minimum);
        let verified = status.live_verified.map(|_| false);
        *status = Status::closed(status.name, "unsupported_setting", message);
        status.live_verified = verified;
    }
    if status.name == evidence::ANSWER_DELTAS {
        status.minimum_version = Some(minimum);
    }
}

fn open_plain(ask: &Ask, name: &'static str, names: &[&str]) -> Status {
    let mut status = Status::open(name);
    status.deferred_checks = ask.candidate().map_or_else(Vec::new, |facts| facts.deferred.clone());
    // Claude names its commands only once the session has started.
    if name == compaction::COMMAND && ask.facts.provider == Provider::Claude {
        status.deferred_checks.push("cli_commands".to_owned());
    }
    if !ask.query.chat && ask.facts.provider == Provider::Codex && names.contains(&"reports") {
        status.deferred_checks.push("developer_instructions".to_owned());
        status.message = Some(table::STATUS_REPORTS_CODEX.to_owned());
    }
    status
}

/// The entry of one native tool.
fn tool(ask: &Ask, name: &'static str) -> Status {
    if ask.templated(name) {
        return admission::templated(ask, name);
    }
    if ask.selects_admission() {
        return admission::other_combination(name);
    }
    let mut selection = ask.tools.to_vec();
    selection.extend(
        table::NATIVE_TOOLS
            .iter()
            .filter(|entry| entry.0 == name && !ask.tools.contains(entry)),
    );
    native::status(ask, name, &ask.query.selected, &selection)
}
