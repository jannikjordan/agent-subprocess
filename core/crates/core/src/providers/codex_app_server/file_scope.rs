//! The file changes a standing `auto_approve` may accept: new files and edits inside the
//! workspace. Codex repeats a failed patch without its sandbox under the same decision,
//! so these checks are the boundary, not that sandbox.
//! https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/core/src/tools/orchestrator.rs

use super::approvals::{members, nonempty};
use super::path_uri::names_local_path;
use crate::session::approval::{
    Qualification,
    filesystem::{FileUse, Workspace},
};
use crate::user_cli::screen::Screen;
use serde_json::Value;
use std::{path::Path, sync::Arc};

/// Every change costs blocking file system checks in the core.
const MAX_CHANGES: usize = 256;

/// The canonical workspace and screened sources of one configured run.
pub(super) struct FileScope {
    workspace: Workspace,
    screen: Arc<Screen>,
}

impl FileScope {
    pub fn retain(cwd: &Path, screen: Arc<Screen>) -> Option<Self> {
        let workspace = Workspace::retain(cwd).ok()?;
        Some(Self { workspace, screen })
    }

    /// Prove the scope of a request for a patch that `is_closed` accepted.
    /// Anything unknown or unsupported leaves the request without proof.
    pub fn qualify(
        &self,
        params: &Value,
        patch: &Value,
        generation: u64,
        turn: u64,
    ) -> Option<Qualification> {
        let changes = patch.as_array().filter(|all| all.len() <= MAX_CHANGES)?;
        if !request_is_closed(params) {
            return None;
        }
        let paths = changes
            .iter()
            .map(|change| {
                let usage = match change["kind"].as_str()? {
                    "add" => FileUse::Create,
                    "update" => FileUse::Update,
                    _ => return None,
                };
                // Codex shows a name that is not UTF-8 with replacement characters.
                let native = change["path"]
                    .as_str()
                    .filter(|path| !path.contains('\u{fffd}'))?;
                let target = self.workspace.file_target(native, usage, &self.screen)?;
                // Codex cannot write it, but repeats the whole patch after the failure,
                // which can apply the other edits twice.
                let read_only = usage == FileUse::Update
                    && std::fs::metadata(target.resolved())
                        .ok()?
                        .permissions()
                        .readonly();
                (!read_only).then_some(target)
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Qualification::proven(
            params["threadId"].as_str()?,
            params["turnId"].as_str()?,
            // A configured run has no other approval mode.
            "ask",
            generation,
            turn,
            paths,
        ))
    }
}

/// Codex fills `reason` and `grantRoot` when it asks for more than the shown patch.
fn request_is_closed(params: &Value) -> bool {
    members(params, |key, value| match key {
        "threadId" | "turnId" | "itemId" => nonempty(value),
        "startedAtMs" => value.is_i64(),
        "environmentId" => value == "local",
        "reason" | "grantRoot" => value.is_null(),
        _ => false,
    })
}

/// Whether an `item/started` frame has only known members and only adds or edits files in
/// the local environment. Manual cards ignore unknown members, a grant must not.
pub(super) fn is_closed(params: &Value) -> bool {
    members(params, |key, value| match key {
        "threadId" | "turnId" => nonempty(value),
        "startedAtMs" => value.is_i64(),
        "environmentId" => value == "local",
        "item" => members(value, |key, value| match key {
            "id" => nonempty(value),
            "type" => value == "fileChange",
            "status" => value == "inProgress",
            "startedAtMs" | "completedAtMs" => value.is_null() || value.is_i64(),
            "environmentId" => value == "local",
            "changes" => value.as_array().is_some_and(|changes| {
                // Codex 0.181 states a location for every change, 0.180 for none.
                let stated = changes.iter().any(|change| change.get("pathUri").is_some());
                changes.iter().all(|change| change_is_closed(change, stated))
            }),
            _ => false,
        }),
        _ => false,
    })
}

fn change_is_closed(change: &Value, stated: bool) -> bool {
    let kind = &change["kind"];
    let located = match (change["pathUri"].as_str(), change["path"].as_str()) {
        (Some(uri), Some(path)) => names_local_path(uri, path),
        _ => !stated,
    };
    located
        && members(change, |key, _| {
            matches!(key, "path" | "pathUri" | "kind" | "diff")
        })
        && members(kind, |key, value| match key {
            "type" => value == "add" || value == "update",
            "move_path" | "movePathUri" => kind["type"] == "update" && value.is_null(),
            _ => false,
        })
}

#[cfg(test)]
mod tests;
