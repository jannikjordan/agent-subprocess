//! Closes the features "local only" does not offer, by the same table that
//! refuses the start.

use super::{Query, Status};
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::rules::local_only::{Operation, Profile, Route, check};
use crate::rules::run_rules::table;
use crate::system::policy::LocalOnly;

/// Close each row whose request would be refused, a row that is closed for
/// another reason too: admission is asked first, so its reason is the first. A
/// policy that cannot be read closes every row with its failure.
pub(crate) fn close(
    rows: &mut [Status],
    query: &Query,
    provider: Provider,
    local: &Result<LocalOnly, Failure>,
) {
    for row in rows.iter_mut() {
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
        Query::Legacy(query) => Operation::Run(route(
            (&query.permissions, &query.selected),
            false,
            name,
        )),
        Query::Run(query) if query.chat || name == "interactive" => Operation::Chat,
        Query::Run(query) => Operation::Run(route(
            (&query.permissions, &query.selected),
            query.names_native_tools(),
            name,
        )),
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

/// The route of the row `name`, together with what the question selects.
fn route(
    (permissions, selected): (&str, &[&str]),
    names_native_tools: bool,
    name: &str,
) -> Route {
    let has = |wanted: &str| name == wanted || selected.contains(&wanted);
    let profile = if has("user_cli") {
        Profile::Configured
    } else if has("workspace_read") {
        Profile::WorkspaceRead
    } else {
        Profile::parse(permissions)
    };
    Route {
        profile,
        images: has("image_input"),
        native_tools: names_native_tools
            || table::NATIVE_TOOLS.iter().any(|(tool, _)| *tool == name),
        tool_inventory: false,
        extra_arguments: false,
    }
}
