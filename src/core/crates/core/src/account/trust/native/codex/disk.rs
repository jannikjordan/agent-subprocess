//! The trust entries of the config file Codex stores on disk.

use super::*;

pub(super) fn project_trust(config: &Value) -> Result<Map<String, Value>> {
    projects(config)?
        .into_iter()
        .flatten()
        .map(|(key, project)| Ok((key.clone(), json!(stored(Some(project))?))))
        .collect()
}

pub(super) fn disk_projects(config: &toml::Table) -> Result<Map<String, Value>> {
    let Some(projects) = config.get("projects") else {
        return Ok(Map::new());
    };
    let projects = projects.as_table().ok_or(CONFIG)?;
    projects
        .iter()
        .map(|(key, value)| {
            let project = value.as_table().ok_or(CONFIG)?;
            let state = match project.get(FIELD) {
                None => "absent",
                Some(value) => match value.as_str() {
                    Some("trusted") => "trusted",
                    Some("untrusted") => "denied",
                    _ => return Err(CONFIG),
                },
            };
            Ok((key.clone(), json!(state)))
        })
        .collect()
}

pub(super) fn disk_semantic(disk: &toml::Table) -> Result<Value> {
    fn float_bits(value: &toml::Value, bits: &mut Vec<u64>) {
        match value {
            toml::Value::Float(value) => bits.push(value.to_bits()),
            toml::Value::Array(items) => {
                for item in items {
                    float_bits(item, bits);
                }
            }
            toml::Value::Table(table) => {
                for value in table.values() {
                    float_bits(value, bits);
                }
            }
            _ => {}
        }
    }

    // TOML keeps scalar types distinct. Its serializer normalizes signed NaNs,
    // so bind the original float bits in the same deterministic table order.
    let mut bits = Vec::new();
    for value in disk.values() {
        float_bits(value, &mut bits);
    }
    let text = toml::to_string(disk).map_err(|_| CONFIG)?;
    Ok(json!([text, bits]))
}

pub(super) fn disk_from_semantic(semantic: &Value) -> Result<toml::Table> {
    toml::from_str(semantic[0].as_str().ok_or(CONFIG)?).map_err(|_| CONFIG)
}

pub(super) fn check_removal(bytes: &[u8], key: &str, remove_table: bool) -> Result<bool> {
    use crate::screening::user_cli::screen::codex::{bounded_toml, comments};
    use std::{collections::BTreeMap, ops::Range};
    use toml::Spanned;

    #[derive(Deserialize)]
    struct Layout {
        projects: Spanned<BTreeMap<String, Spanned<Project>>>,
    }

    #[derive(Deserialize)]
    struct Project {
        trust_level: Option<Spanned<String>>,
    }

    let comments = comments(bytes).map_err(|_| CONFIG)?;
    let text = bounded_toml(bytes).map_err(|_| CONFIG)?;
    let layout: Layout = toml::from_str(text).map_err(|_| CONFIG)?;
    let projects = layout.projects.get_ref();
    let project = projects.get(key).ok_or(DRIFT)?;
    let trust = project.get_ref().trust_level.as_ref().ok_or(DRIFT)?;
    // Native table deletion can remove adjacent TOML comments. Use parser
    // spans so quoted paths and dotted keys get the same protection.
    let attached = |span: Range<usize>| {
        let line_start = text[..span.start].rfind('\n').map_or(0, |end| end + 1);
        let leading = text[..line_start]
            .split_inclusive('\n')
            .rev()
            .take_while(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
            .map(str::len)
            .sum::<usize>();
        let line_end = text[span.end..]
            .find('\n')
            .map_or(text.len(), |end| span.end + end);
        (line_start - leading)..line_end
    };
    let mut removed = vec![attached(trust.span())];
    let parent = layout.projects.span();
    let parent_text = &text[parent.clone()];
    let inline_parent = parent_text.starts_with('{');
    if remove_table {
        removed.push(attached(project.span()));
        if projects.len() == 1 && inline_parent {
            removed.push(attached(parent));
        }
    }
    if comments.iter().any(|comment| {
        let offset = comment.as_ptr() as usize - bytes.as_ptr() as usize;
        removed.iter().any(|range| range.contains(&offset))
    }) {
        return Err(Problem::new(
            CONFIG.0,
            CONFIG.1,
            Cow::Borrowed(
                "Codex can delete comments attached to the trust entry or project table. Move those comments before previewing revoke.",
            ),
            None,
        ));
    }
    // An explicit [projects] header parses on its own as an empty table.
    // Implicit parent spans point to a child header or a segment of a dotted key.
    let explicit_parent = inline_parent
        || toml::from_str::<toml::Table>(parent_text)
            .ok()
            .and_then(|mut table| table.remove("projects"))
            .and_then(|value| value.as_table().map(toml::Table::is_empty))
            == Some(true);
    Ok(remove_table && projects.len() == 1 && !explicit_parent)
}
