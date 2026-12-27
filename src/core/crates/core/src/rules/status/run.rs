//! The status of one run, in the order of the feature registry.

mod admission;
mod app;
mod evaluate;
mod model;
mod native;

use super::Status;
use super::facts::{Facts, RunFacts};
use crate::providers::Provider;
use crate::rules::run_rules::{NativeTool, table};
use crate::system::platform::Platform;
use serde_json::Value;

/// The selectors of a `run` question, each already one of its closed values.
#[derive(Debug)]
pub(crate) struct RunQuery {
    pub(crate) permissions: String,
    /// Absent stands for `ephemeral`.
    pub(crate) session: String,
    pub(crate) resume: bool,
    pub(crate) selected: Vec<&'static str>,
    pub(crate) approval_mode: String,
    /// As written: a value that is no list of tools is refused.
    pub(crate) native_tools: Value,
}

impl RunQuery {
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

    /// The problem a route has, where the worker reported that route.
    fn route(&self, key: &str) -> Option<&Option<String>> {
        let checks = &self.run_facts()?.route_checks;
        checks.iter().find_map(|(route, problem)| (route == key).then_some(problem))
    }

    /// The facts of the candidate's version as numbers.
    fn version(&self) -> Option<[u32; 3]> {
        crate::install::compat::banner_release(self.facts.provider, self.run_facts()?.version.as_deref()?)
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
        self.facts.provider == Provider::Codex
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
    if query.permissions == "app_tools" {
        return app::statuses(&ask);
    }
    let mut statuses: Vec<Status> = table::DISCOVERY_FEATURES
        .iter()
        .filter_map(|&name| feature(&ask, name))
        .collect();
    statuses.extend(table::NATIVE_TOOLS.iter().map(|&(name, _)| tool(&ask, name)));
    statuses
}

/// One registry feature; None where it does not belong to a run.
fn feature(ask: &Ask, name: &'static str) -> Option<Status> {
    if let Some(part) = app::part_refusal(name) {
        return ask.query.selected.contains(&name).then_some(part);
    }
    if name == crate::run::run_usage::TURN_USAGE {
        return None;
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
    if let Some((code, message)) = evaluate::refusal(ask, names) {
        let limit = code == "limit_unsupported";
        return Status {
            remedy: limit.then(|| crate::rules::turn_limit::REMEDY.to_owned()),
            ..Status::closed(name, &code, message)
        };
    }
    let mut status = Status::open(name);
    status.deferred_checks = ask.run_facts().map_or_else(Vec::new, |facts| facts.deferred.clone());
    if ask.facts.provider == Provider::Codex && names.contains(&"reports") {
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
