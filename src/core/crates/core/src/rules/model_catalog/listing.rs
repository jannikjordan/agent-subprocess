//! Catalog rows as wire entries: with families, or for SDKs up to 0.18 with the
//! launch selectors they read.
use super::names::known_name;
use super::{Model, family_token};
use crate::providers::Provider;
use serde_json::{Value, json};
use std::collections::HashSet;

/// Claude's own row for its default model. It names no model of its own.
const DEFAULT_ROW: &str = "default";

#[derive(serde::Serialize)]
struct Entry<'a> {
    id: &'a str,
    display_name: String,
    effort_levels: &'a [String],
    context_window: Option<u64>,
    family: Option<String>,
    /// The short family name selects this model.
    is_latest: bool,
    is_default: bool,
}

/// The entries of one catalog. `names` is what the request asked for.
pub(crate) fn listing(provider: Provider, models: &[Model], names: bool) -> Value {
    if !names {
        return models.iter().map(|row| selector_entry(provider, row)).collect();
    }
    json!(once_each(match provider {
        Provider::Codex => models.iter().map(codex).collect(),
        Provider::Claude => claude(models),
    }))
}

/// Every row as SDKs up to 0.18 read it, the default row included.
fn selector_entry(provider: Provider, row: &Model) -> Value {
    let alias = match provider {
        Provider::Codex => row.latest.as_ref(),
        Provider::Claude => Some(&row.model).filter(|model| **model != row.id),
    };
    json!({
        "id": row.id,
        "model": row.model,
        "display_name": row.display_name,
        "effort_levels": row.effort_levels,
        "context_window": row.context_window,
        "aliases": alias.into_iter().collect::<Vec<_>>(),
    })
}

fn codex(row: &Model) -> Entry<'_> {
    // The launch name, which is what `id` promises.
    let name = known_name(Provider::Codex, &row.model);
    Entry {
        id: &row.model,
        family: name.as_ref().map(|name| name.family.clone()),
        display_name: name.map_or_else(|| row.display_name.clone(), |name| name.display),
        effort_levels: &row.effort_levels,
        context_window: row.context_window,
        is_latest: row.latest.is_some(),
        is_default: row.is_default,
    }
}

/// Claude's default row only marks the model it resolves to, and lists it
/// where no other row does.
fn claude(models: &[Model]) -> Vec<Entry<'_>> {
    let default = models
        .iter()
        .find(|row| row.model == DEFAULT_ROW && row.resolved && row.id != DEFAULT_ROW)
        .map(|row| row.id.as_str());
    let listed: HashSet<&str> = models
        .iter()
        .filter(|row| row.model != DEFAULT_ROW)
        .map(|row| row.id.as_str())
        .collect();
    models
        .iter()
        .filter(|row| {
            row.model != DEFAULT_ROW
                || default.is_some_and(|id| id == row.id && !listed.contains(id))
        })
        .map(|row| claude_entry(row, default))
        .collect()
}

fn claude_entry<'a>(row: &'a Model, default: Option<&str>) -> Entry<'a> {
    // Without a resolved ID a plain word is all that is known of the model.
    let word = !row.resolved && family_token(&row.model);
    let name = (!word)
        .then(|| known_name(Provider::Claude, &row.id))
        .flatten();
    let is_latest = word
        || row.resolved
            && name
                .as_ref()
                .is_some_and(|name| !name.variant && name.family == row.model);
    let family = match &name {
        Some(name) => Some(name.family.clone()),
        None => word.then(|| row.model.clone()),
    };
    // The default row's own name says nothing about the model.
    let fallback = if row.model == DEFAULT_ROW {
        &row.id
    } else {
        &row.display_name
    };
    Entry {
        id: &row.id,
        display_name: name.map_or_else(|| fallback.clone(), |name| name.display),
        effort_levels: &row.effort_levels,
        context_window: row.context_window,
        family,
        is_latest,
        is_default: default == Some(row.id.as_str()),
    }
}

/// List every ID once, in the CLI's order.
fn once_each(rows: Vec<Entry<'_>>) -> Vec<Entry<'_>> {
    let mut entries: Vec<Entry> = Vec::new();
    for row in rows {
        match entries.iter_mut().find(|entry| entry.id == row.id) {
            Some(first) => {
                first.is_latest |= row.is_latest;
                first.is_default |= row.is_default;
            }
            None => entries.push(row),
        }
    }
    entries
}
