//! Closes the features "local only" does not offer, by the same table that
//! refuses the start.

use super::{Query, RunQuery, Status};
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::rules::local_only::{Operation, Profile, Route, check};
use crate::rules::run_rules::table;
use crate::system::policy::LocalOnly;

/// Close each open row whose request would be refused. A policy that cannot
/// be read closes every row with its failure.
pub(crate) fn close(
    rows: &mut [Status],
    query: &Query,
    provider: Provider,
    local: &Result<LocalOnly, Failure>,
) {
    for row in rows.iter_mut().filter(|row| row.available) {
        let verdict = match local {
            Ok(local) => check(*local, provider, operation(query, row.name)),
            Err(failure) => Err(failure.clone()),
        };
        if let Err(failure) = verdict {
            *row = Status::closed(row.name, failure.code, failure.message);
        }
    }
}

/// The request a row of this question stands for.
fn operation(query: &Query, name: &str) -> Operation {
    match query {
        Query::Auth => sign_in(name),
        Query::Legacy(query) => Operation::Run(Route {
            profile: Profile::parse(&query.permissions),
            ..Route::default()
        }),
        Query::Run(query) if query.chat || name == "interactive" => Operation::Chat,
        Query::Run(query) => Operation::Run(route(query, name)),
    }
}

fn sign_in(name: &str) -> Operation {
    let extra_arguments = false;
    match name {
        "auth_status" => Operation::Probe { extra_arguments },
        "sign_out" => Operation::SignOut { extra_arguments },
        _ => Operation::SignIn {
            by_code: name == "code_sign_in",
            extra_arguments,
        },
    }
}

fn route(query: &RunQuery, name: &str) -> Route {
    let names: Vec<&str> = query.selected.iter().copied().chain([name]).collect();
    let has = |wanted: &str| names.contains(&wanted);
    let profile = if has("user_cli") {
        Profile::Configured
    } else if has("workspace_read") {
        Profile::WorkspaceRead
    } else {
        Profile::parse(&query.permissions)
    };
    Route {
        profile,
        images: has("image_input"),
        native_tools: query.names_native_tools()
            || table::NATIVE_TOOLS.iter().any(|(tool, _)| *tool == name),
        turn_limit: has("max_turns"),
        reporting: ["run_usage", "live_usage", "turn_usage"].iter().any(|used| has(used)),
        extra_arguments: false,
    }
}
