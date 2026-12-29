//! Model metadata from the installed provider CLIs.
use crate::base::failure::Failure;
use crate::providers::{Provider, is_model_token, is_token, split_variant};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

mod listing;
mod names;
pub(crate) use listing::listing;

pub(crate) const REPLY_BUDGET: usize = 2 * 1024 * 1024;
pub(crate) const FEATURE: &str = "model_catalog";
pub(crate) const ALIASES: &str = "codex_model_aliases";
/// A list request may ask for entries with families instead of launch selectors.
pub(crate) const NAMES: &str = "model_names";
/// A chat may name a Codex family with `model_literal` in `open_session`.
pub(crate) const CHAT_NAMES: &str = "chat_model_names";
pub(crate) const UNAVAILABLE: &str = "model_catalog_unavailable";
pub(crate) const MISMATCH: &str = "model_selection_mismatch";

pub(crate) fn is_error(code: &str) -> bool {
    matches!(
        code,
        UNAVAILABLE
            | MISMATCH
            | "unknown_model_family"
            | "model_family_unverifiable"
            | "model_effort_unsupported"
    )
}

/// Sessions have no model codes: the code becomes the reason of a setting error.
pub(crate) fn session_failure(failure: Failure) -> Failure {
    if is_error(failure.code) {
        Failure::unsupported(failure.message).with_reason(failure.code)
    } else {
        failure
    }
}

pub(crate) fn unavailable() -> Failure {
    Failure::new(
        UNAVAILABLE,
        "Could not read the CLI model catalog for this operation.",
    )
}

pub(crate) fn family_token(value: &str) -> bool {
    is_token(value) && value.bytes().all(|byte| byte.is_ascii_lowercase())
}

/// One row of a CLI catalog, as read. `listing` turns rows into wire entries.
pub(crate) struct Model {
    /// Codex's picker ID, or Claude's resolved ID with the selector as fallback.
    id: String,
    /// The launch name or selector the CLI listed.
    model: String,
    display_name: String,
    effort_levels: Vec<String>,
    context_window: Option<u64>,
    /// Claude named the ID its selector resolves to.
    resolved: bool,
    /// Codex's own default mark.
    is_default: bool,
    /// The short name that `resolve` answers with this Codex row.
    latest: Option<String>,
}

fn invalid_family() -> Failure {
    Failure::new(
        "model_family_unverifiable",
        "Codex returned inconsistent model family metadata.",
    )
}

fn version(id: &str, family: &str) -> Option<(u64, u64)> {
    let (version, suffix) = id.strip_prefix("gpt-")?.rsplit_once('-')?;
    if suffix != family {
        return None;
    }
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    let number = |part: &str| names::digits(part).then(|| part.parse::<u64>().ok()).flatten();
    Some((number(major)?, number(minor)?))
}

fn field<'a>(row: &'a Value, key: &str) -> Result<&'a str, Failure> {
    row[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(unavailable)
}

fn token_field<'a>(row: &'a Value, key: &str) -> Result<&'a str, Failure> {
    Ok(field(row, key)?).and_then(|value| is_token(value).then_some(value).ok_or_else(unavailable))
}

fn efforts(value: &Value, read: impl Fn(&Value) -> Option<&str>) -> Result<Vec<String>, Failure> {
    value
        .as_array()
        .ok_or_else(unavailable)?
        .iter()
        .map(|entry| {
            read(entry)
                .filter(|value| is_token(value))
                .map(str::to_owned)
                .ok_or_else(unavailable)
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct CodexCatalog {
    pages: usize,
    rows: usize,
    cursors: HashSet<String>,
    models: Vec<Model>,
    inputs: Vec<ModelInput>,
}

/// What an image run needs to know about a model. A hidden model can be
/// selected by name, so it has a row here.
pub(crate) struct ModelInput {
    pub(crate) model: String,
    pub(crate) images: bool,
    pub(crate) default_effort: Option<String>,
    is_default: bool,
}

impl CodexCatalog {
    pub(crate) fn params(cursor: Option<&str>, include_hidden: bool) -> Value {
        json!({"limit": 50, "cursor": cursor, "includeHidden": include_hidden})
    }

    /// The row of the selected model, or of the default one.
    pub(crate) fn input(&self, model: Option<&str>) -> Option<&ModelInput> {
        self.inputs.iter().find(|row| model.map_or(row.is_default, |model| row.model == model))
    }

    /// Append a validated page and return the opaque cursor for the next one.
    pub(crate) fn page(&mut self, value: &Value) -> Result<Option<String>, Failure> {
        self.pages += 1;
        let data = value["data"].as_array().ok_or_else(unavailable)?;
        self.rows += data.len();
        if self.pages > 16 || self.rows > 512 {
            return Err(unavailable());
        }
        for row in data {
            let hidden = row["hidden"].as_bool().ok_or_else(unavailable)?;
            let id = token_field(row, "id")?;
            let model = token_field(row, "model")?;
            let display_name = field(row, "displayName")?.to_owned();
            let effort_levels = efforts(&row["supportedReasoningEfforts"], |entry| {
                entry["reasoningEffort"].as_str()
            })?;
            self.inputs.push(ModelInput {
                model: model.into(),
                images: row["inputModalities"]
                    .as_array()
                    .is_some_and(|modalities| modalities.iter().any(|kind| kind == "image")),
                default_effort: token_field(row, "defaultReasoningEffort").ok().map(str::to_owned),
                is_default: row["isDefault"] == true,
            });
            if !hidden {
                self.models.push(Model {
                    id: id.into(),
                    model: model.into(),
                    display_name,
                    effort_levels,
                    context_window: None,
                    resolved: false,
                    is_default: row["isDefault"] == true,
                    latest: None,
                });
            }
        }
        match value.get("nextCursor") {
            Some(Value::Null) => Ok(None),
            Some(Value::String(cursor))
                if !cursor.is_empty() && self.pages < 16 && self.cursors.insert(cursor.clone()) =>
            {
                Ok(Some(cursor.clone()))
            }
            _ => Err(unavailable()),
        }
    }

    pub(crate) fn resolve(&self, family: &str, effort: Option<&str>) -> Result<String, Failure> {
        let suffix = format!("-{family}");
        let mut members = self
            .models
            .iter()
            .filter(|row| row.id.ends_with(&suffix) || row.model.ends_with(&suffix));
        let Some(first) = members.next() else {
            return Err(Failure::new(
                "unknown_model_family",
                "Codex does not list a visible model in this family.",
            ));
        };
        let checked_version = |row: &Model| {
            if row.id != row.model {
                return Err(invalid_family());
            }
            version(&row.id, family).ok_or_else(invalid_family)
        };
        let newest = checked_version(first)?;
        for row in members {
            if checked_version(row)? >= newest {
                return Err(invalid_family());
            }
        }
        if effort.is_some_and(|effort| !first.effort_levels.iter().any(|value| value == effort)) {
            return Err(Failure::new(
                "model_effort_unsupported",
                "The selected Codex model does not list the requested effort.",
            ));
        }
        Ok(first.id.clone())
    }

    /// The visible rows, each with the short name that selects it.
    pub(crate) fn inventory(mut self) -> Vec<Model> {
        let latest: Vec<_> = self
            .models
            .iter()
            .map(|row| {
                let (_, family) = row.id.rsplit_once('-')?;
                (family_token(family)
                    && self.resolve(family, None).ok().as_ref() == Some(&row.id))
                .then(|| family.to_owned())
            })
            .collect();
        for (row, latest) in self.models.iter_mut().zip(latest) {
            row.latest = latest;
        }
        self.models
    }
}

pub(crate) fn claude_models(value: &Value) -> Result<Vec<Model>, Failure> {
    value["models"]
        .as_array()
        .filter(|rows| rows.len() <= 512)
        .ok_or_else(unavailable)?
        .iter()
        .map(|row| {
            let selector = |key| {
                let value = field(row, key)?;
                is_model_token(Provider::Claude, value).then_some(value).ok_or_else(unavailable)
            };
            let model = selector("value")?;
            let resolved = match row.get("resolvedModel") {
                None | Some(Value::Null) => None,
                _ => Some(selector("resolvedModel")?),
            };
            let effort_levels = match row.get("supportedEffortLevels") {
                None | Some(Value::Null) => Vec::new(),
                Some(value) => efforts(value, Value::as_str)?,
            };
            // A selector suffix such as `[1m]` picks another variant of the model.
            let (base, variant) = split_variant(model);
            let suffix = variant.map(|_| &model[base.len()..]);
            let id = match (resolved, suffix) {
                (Some(resolved), Some(suffix)) if !resolved.ends_with(suffix) => format!("{resolved}{suffix}"),
                _ => resolved.unwrap_or(model).to_owned(),
            };
            // The suffix can take an ID over the limit of every model ID.
            if !is_model_token(Provider::Claude, &id) {
                return Err(unavailable());
            }
            Ok(Model {
                id,
                model: model.into(),
                display_name: field(row, "displayName")?.into(),
                effort_levels,
                context_window: None,
                resolved: resolved.is_some(),
                is_default: false,
                latest: None,
            })
        })
        .collect()
}

/// The ID that each listed selector stands for, where the CLI says so.
pub(crate) fn selector_ids(models: Vec<Model>) -> HashMap<String, String> {
    models.into_iter().filter(|row| row.resolved).map(|row| (row.model, row.id)).collect()
}

/// Whether a model the app wrote names a Codex family instead of a model ID.
pub(crate) fn names_family(provider: Provider, literal: bool, model: &str) -> bool {
    provider == Provider::Codex
        && !literal
        && !model.is_empty()
        && model.bytes().all(|byte| byte.is_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, model: &str) -> Value {
        json!({"id":id,"model":model,"displayName":"Fixture","hidden":false,
            "supportedReasoningEfforts":[{"reasoningEffort":"low"}]})
    }

    fn catalog(rows: Vec<Value>) -> CodexCatalog {
        let mut catalog = CodexCatalog::default();
        assert!(
            catalog
                .page(&json!({"data":rows,"nextCursor":null}))
                .unwrap()
                .is_none()
        );
        catalog
    }

    mod lists;

    #[test]
    fn a_selector_suffix_stays_on_the_launch_id() {
        let rows = json!({"models":[
            {"value":"opus","resolvedModel":"claude-opus-5","displayName":"Opus"},
            {"value":"opus[1m]","resolvedModel":"claude-opus-5","displayName":"Opus 1M"},
        ]});
        let ids: Vec<_> = claude_models(&rows).unwrap().into_iter().map(|row| row.id).collect();
        assert_eq!(ids, ["claude-opus-5", "claude-opus-5[1m]"]);
    }

    #[test]
    fn any_variant_suffix_is_read_and_stays_on_the_launch_id() {
        let rows = json!({"models":[
            {"value":"claude-mythos-1[2m]","displayName":"Mythos 2M"},
            {"value":"mythos[200k]","resolvedModel":"claude-mythos-1","displayName":"Mythos"},
        ]});
        let ids: Vec<_> = claude_models(&rows).unwrap().into_iter().map(|row| row.id).collect();
        assert_eq!(ids, ["claude-mythos-1[2m]", "claude-mythos-1[200k]"]);
        for value in ["claude-mythos-1[]", "claude-mythos-1[2 m]", "claude-mythos-1[2m][1m]", "[1m]"] {
            let rows = json!({"models":[{"value":value,"displayName":"Mythos"}]});
            assert!(claude_models(&rows).is_err(), "{value}");
        }
    }

    #[test]
    fn a_suffix_that_takes_the_id_over_the_limit_is_a_bad_row() {
        let resolved = format!("claude-{}", "a".repeat(190));
        let rows = json!({"models":[
            {"value":"opus[1m]","resolvedModel":resolved,"displayName":"Opus 1M"},
        ]});
        assert!(claude_models(&rows).is_err());
    }

    #[test]
    fn model_family_checks_numeric_order_and_effort() {
        let latest = row("gpt-6.10-sol", "gpt-6.10-sol");
        let older = row("gpt-6.2-sol", "gpt-6.2-sol");
        let ordered = catalog(vec![latest.clone(), older.clone()]);
        assert_eq!(ordered.resolve("sol", Some("low")).unwrap(), "gpt-6.10-sol");
        assert_eq!(
            ordered.resolve("sol", Some("high")).unwrap_err().code,
            "model_effort_unsupported"
        );
        let inverted = catalog(vec![older, latest.clone()]);
        let tied = catalog(vec![latest.clone(), latest]);
        let diverged = catalog(vec![row("gpt-6.10-sol", "gpt-6.10-luna")]);
        let malformed = catalog(vec![row("gpt-next-sol", "gpt-next-sol")]);
        for invalid in [inverted, tied, diverged, malformed] {
            assert_eq!(
                invalid.resolve("sol", None).unwrap_err().code,
                "model_family_unverifiable"
            );
        }
    }

    #[test]
    fn model_catalog_rejects_repeated_cursor() {
        let mut catalog = CodexCatalog::default();
        let reply = json!({"data":[],"nextCursor":"loop"});
        assert_eq!(catalog.page(&reply).unwrap().as_deref(), Some("loop"));
        assert_eq!(catalog.page(&reply).unwrap_err().code, UNAVAILABLE);
    }
}
