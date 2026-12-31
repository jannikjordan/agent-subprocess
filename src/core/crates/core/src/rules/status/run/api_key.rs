//! The status with an API key, by the table that refuses the start.

use super::{Ask, Status, plain};
use crate::rules::api_key::{FEATURE, Route, check};
use crate::rules::run_rules::table;

/// The row of the key itself: a plain text run of this question, on a core
/// that takes a key. `close` then asks the table.
pub(super) fn status(ask: &Ask) -> Status {
    if !ask.facts.has_core(FEATURE) {
        return Status::closed(FEATURE, "unsupported_setting", table::STATUS_API_KEY_UPGRADE);
    }
    let names: Vec<&str> = ask.query.selected.iter().copied().filter(|name| *name != FEATURE).collect();
    Status { name: FEATURE, ..plain(ask, "text", &names) }
}

/// Close each row whose request with a key would be refused.
pub(super) fn close(ask: &Ask, mut rows: Vec<Status>) -> Vec<Status> {
    let selected = ask.query.selected.contains(&FEATURE);
    for row in &mut rows {
        if (selected || row.name == FEATURE)
            && let Err(failure) = check(route(ask, row.name))
        {
            *row = Status::closed(row.name, failure.code, failure.message);
        }
    }
    rows
}

/// The request a row of this question stands for, with a key.
fn route<'a>(ask: &'a Ask, name: &str) -> Route<'a> {
    let has = |wanted: &str| name == wanted || ask.query.selected.contains(&wanted);
    let permissions = if has("user_cli") {
        "user_cli"
    } else if has("workspace_read") {
        "workspace_read"
    } else {
        &ask.query.permissions
    };
    Route {
        provider: Some(ask.facts.provider),
        chat: ask.query.chat || has("interactive"),
        permissions,
        app_tools: false,
        images: has("image_input"),
        usage_guard: has("usage_headroom"),
        native_tools: !ask.tools.is_empty()
            || table::NATIVE_TOOLS.iter().any(|(tool, _)| *tool == name),
    }
}
