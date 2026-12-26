//! Model metadata from the installed provider CLIs.
use crate::base::failure::Failure;
use crate::providers::{Provider, is_model_token, is_token};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashSet;

pub(crate) const REPLY_BUDGET: usize = 2 * 1024 * 1024;
pub(crate) const FEATURE: &str = "model_catalog";
pub(crate) const ALIASES: &str = "codex_model_aliases";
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

pub(crate) fn unavailable() -> Failure {
    Failure::new(
        UNAVAILABLE,
        "Could not read the CLI model catalog for this operation.",
    )
}

pub(crate) fn family_token(value: &str) -> bool {
    is_token(value) && value.bytes().all(|byte| byte.is_ascii_lowercase())
}

#[derive(Serialize)]
pub(crate) struct Model {
    id: String,
    model: String,
    display_name: String,
    effort_levels: Vec<String>,
    context_window: Option<u64>,
    aliases: Vec<String>,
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
    let number = |part: &str| {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        part.parse::<u64>().ok()
    };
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
                    aliases: Vec::new(),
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

    pub(crate) fn inventory(mut self) -> Vec<Model> {
        let aliases: Vec<_> = self
            .models
            .iter()
            .filter_map(|row| {
                let (_, family) = row.id.rsplit_once('-')?;
                if !family_token(family)
                    || self.resolve(family, None).ok().as_deref() != Some(&row.id)
                {
                    return None;
                }
                Some((row.id.clone(), family.to_owned()))
            })
            .collect();
        for row in &mut self.models {
            row.aliases.extend(
                aliases
                    .iter()
                    .filter(|(id, _)| id == &row.id)
                    .map(|(_, family)| family.clone()),
            );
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
            let id = match row.get("resolvedModel") {
                None | Some(Value::Null) => model,
                _ => selector("resolvedModel")?,
            };
            let effort_levels = match row.get("supportedEffortLevels") {
                None | Some(Value::Null) => Vec::new(),
                Some(value) => efforts(value, Value::as_str)?,
            };
            Ok(Model {
                id: id.into(),
                model: model.into(),
                display_name: field(row, "displayName")?.into(),
                effort_levels,
                context_window: None,
                aliases: (model != id)
                    .then(|| model.to_owned())
                    .into_iter()
                    .collect(),
            })
        })
        .collect()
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
