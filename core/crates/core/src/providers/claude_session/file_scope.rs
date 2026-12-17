//! File-tool observations for forwarded requests, not host filesystem isolation.
//! Schemas follow the Agent SDK TypeScript Tool Input Types reference.
//! Native target equivalence and creation behavior still require OS live qualification.
use crate::session::approval::{Proof, Qualification, filesystem::Workspace};
use crate::user_cli::screen::Screen;
use serde_json::Value;
use std::path::Path;

pub(super) struct Context<'a> {
    pub workspace: &'a Workspace,
    pub screen: &'a Screen,
    pub thread: &'a str,
    pub prompt: &'a str,
    pub mode: &'a str,
    pub generation: u64,
    pub turn: u64,
}

/// Decode a closed documented input, extracting only its explicit native target.
fn target<'a>(tool: &str, input: &'a Value) -> Option<&'a str> {
    let input = input.as_object()?;
    let (required, optional): (&[&str], &[&str]) = match tool {
        "Read" => (&["file_path"], &["offset", "limit", "pages", "allow_large"]),
        "Write" => (&["file_path", "content"], &[]),
        "Edit" => (&["file_path", "old_string", "new_string"], &["replace_all"]),
        _ => return None,
    };
    if !required
        .iter()
        .all(|key| input.get(*key).is_some_and(Value::is_string))
        || input.iter().any(|(key, value)| {
            if required.contains(&key.as_str()) {
                return false;
            }
            !optional.contains(&key.as_str())
                || match key.as_str() {
                    "offset" | "limit" => !value.is_number(),
                    "pages" => !value.is_string(),
                    "allow_large" | "replace_all" => !value.is_boolean(),
                    _ => true,
                }
        })
    {
        return None;
    }
    input["file_path"].as_str().filter(|s| !s.is_empty())
}

/// Missing or unsupported observations remain absent rather than widening scope.
pub(super) fn qualify(tool: &str, input: &Value, context: &Context<'_>) -> Option<Qualification> {
    let native = target(tool, input)?;
    // Windows native spelling/reparse equivalence is not yet qualified. Keep it refused.
    if cfg!(windows) {
        return None;
    }
    if native.contains(['\0', '\\', ':'])
        || native.starts_with("//")
        || native.split('/').any(|part| matches!(part, "." | ".."))
    {
        return None;
    }
    let path = context.workspace.resolve(Path::new(native)).ok()?;
    // Exact spelling avoids native normalization and symlink interpretation assumptions.
    if path.resolved().as_os_str() != Path::new(native).as_os_str() {
        return None;
    }
    if tool != "Read" && path.exists() && path.link_count() != Some(1) {
        return None;
    }
    if !path.exists() && (tool != "Write" || Path::new(native).parent()? != path.nearest_existing())
    {
        return None;
    }
    let path = path.excluding_screened(context.screen).ok()?;
    Some(Qualification {
        thread: Proof::Proven(context.thread.to_owned()),
        native_turn: Proof::Proven(context.prompt.to_owned()),
        mode: Proof::Proven(context.mode.to_owned()),
        attestation: Proof::Proven(context.generation),
        action_revision: Proof::Proven(context.turn),
        closed_schema: Proof::Proven(true),
        local_execution: Proof::Proven(true),
        bounded_effects: Proof::Proven(true),
        paths: vec![path],
    })
}

#[cfg(test)]
mod tests;
