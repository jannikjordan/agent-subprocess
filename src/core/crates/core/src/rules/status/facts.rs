//! One provider's inventory entry, as `list_providers` sent it, read as data
//! from outside: a closed shape with limits, and facts that contradict one
//! another make the whole entry unreadable. No value reaches a log or an error.

mod auth;
mod candidate;
mod entry;
#[cfg(test)]
mod tests;

use crate::providers::Provider;
pub(crate) use candidate::{APP_PARTS, Candidate, ChatFacts, RunFacts};
use serde_json::{Map, Value};

/// Longer texts are no fact a core sends.
const MAX_TEXT: usize = 32 * 1024;
/// The longest path a core can start: 32767 UTF-16 units on Windows.
const MAX_PATH: usize = 3 * MAX_TEXT;
/// The limit of a text an answer may repeat. The longest message a core writes
/// has under 2 KiB.
const MAX_PROBLEM: usize = 4 * 1024;
/// The most models and limit windows.
const MAX_ITEMS: usize = 512;
/// The most routes and evidence rows. A core sends under 90 of either.
const MAX_ROUTES: usize = 128;
/// The most deferred checks and the length of one name. A core sends six.
const MAX_CHECKS: usize = 16;
const MAX_CHECK_NAME: usize = 64;
/// The most feature names of a core.
const MAX_FEATURES: usize = 128;

/// What the status rules read. Everything else of an entry is only checked.
pub(crate) struct Facts {
    pub(crate) provider: Provider,
    pub(crate) executable: bool,
    /// The account's plan, where the entry holds it.
    pub(crate) plan: Option<String>,
    pub(crate) error_message: Option<String>,
    /// The provider's `features`.
    pub(crate) features: Vec<String>,
    /// The `hello.features` of the core that sent the entry.
    pub(crate) core_features: Vec<String>,
    /// The operation the inventory was asked for.
    pub(crate) requested: Option<String>,
    pub(crate) models_listed: bool,
    pub(crate) model_catalog_error: Option<String>,
    pub(crate) run: Option<RunFacts>,
    pub(crate) interactive: Option<Box<ChatFacts>>,
    pub(crate) auth: Vec<(String, Option<String>)>,
    pub(crate) detection: Option<auth::Detection>,
    /// The GUI route's reason, where the entry reports the route.
    pub(crate) gui: Option<Option<String>>,
}

impl std::fmt::Debug for Facts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Facts")
    }
}

impl Facts {
    /// None for an entry a core of this version cannot have sent.
    pub(crate) fn read(
        entry: &Value,
        core_features: &Value,
        requested: Option<&Value>,
    ) -> Option<Self> {
        let core_features = list(core_features, MAX_FEATURES)?
            .iter()
            .map(text)
            .collect::<Option<_>>()?;
        let requested = match requested {
            None | Some(Value::Null) => None,
            Some(value) => Some(text(value).filter(|name| {
                matches!(name.as_str(), "run" | "interactive" | "auth")
            })?),
        };
        let mut facts = entry::read(entry)?;
        facts.core_features = core_features;
        facts.requested = requested;
        Some(facts)
    }

    pub(crate) fn has_core(&self, feature: &str) -> bool {
        self.core_features.iter().any(|name| name == feature)
    }
}

/// An object with no member beyond `allowed`.
fn object<'a>(value: &'a Value, allowed: &[&str]) -> Option<&'a Map<String, Value>> {
    value
        .as_object()
        .filter(|object| object.keys().all(|name| allowed.contains(&name.as_str())))
}

fn list(value: &Value, limit: usize) -> Option<&Vec<Value>> {
    value.as_array().filter(|items| items.len() <= limit)
}

fn text(value: &Value) -> Option<String> {
    text_within(value, MAX_TEXT)
}

fn text_within(value: &Value, limit: usize) -> Option<String> {
    value
        .as_str()
        .filter(|text| text.len() <= limit)
        .map(str::to_owned)
}

fn texts(value: &Value) -> Option<Vec<String>> {
    list(value, MAX_ITEMS)?.iter().map(text).collect()
}

/// A text an answer may repeat.
fn problem(value: &Value) -> Option<String> {
    text(value).filter(|text| text.len() <= MAX_PROBLEM)
}

/// Such a text or null.
fn optional_problem(value: &Value) -> Option<Option<String>> {
    match value {
        Value::Null => Some(None),
        other => problem(other).map(Some),
    }
}

/// A text or null; None for anything else.
fn optional_text(value: &Value) -> Option<Option<String>> {
    match value {
        Value::Null => Some(None),
        other => text(other).map(Some),
    }
}

/// The text of an optional member, absent counting as null.
fn optional_member(object: &Map<String, Value>, name: &str) -> Option<Option<String>> {
    object.get(name).map_or(Some(None), optional_text)
}

/// Registered names, each with a problem text or null.
fn problems(value: &Value, known: impl Fn(&str) -> bool) -> Option<Vec<(String, Option<String>)>> {
    let object = value.as_object().filter(|object| object.len() <= MAX_ROUTES)?;
    object
        .iter()
        .map(|(name, value)| Some((known(name).then(|| name.clone())?, optional_problem(value)?)))
        .collect()
}
