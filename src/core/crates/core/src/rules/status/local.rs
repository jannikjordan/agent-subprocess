//! Closes the features "local only" does not offer, by the same table that
//! refuses the start.

use super::facts::Facts;
use super::{Query, Status};
use crate::account::auth::{claude_plan_account, claude_subscription_plan};
use crate::account::host_auth::Method;
use crate::base::failure::{Error, Failure};
use crate::rules::api_key;
use crate::providers::Provider;
use crate::rules::local_only::{Operation, Profile, Route, check};
use crate::rules::run_rules::table;
use crate::system::policy::LocalOnly;

/// Marks a row that stays open in the mode: the start still checks what a
/// question does not tell, such as extra arguments.
const CHECKED_AT_START: &str = "local_only";

/// Close each row whose request would be refused, a row that is closed for
/// another reason too: admission is asked first, so its reason is the first. A
/// row whose run the account's plan would refuse closes too. A policy that
/// cannot be read closes every row with its failure.
pub(crate) fn close(
    rows: &mut [Status],
    query: &Query,
    facts: &Facts,
    local: &Result<LocalOnly, Failure>,
) {
    for row in rows.iter_mut() {
        let verdict = match local {
            Ok(local) => verdict(*local, facts, query, row),
            Err(failure) => Err(failure.clone()),
        };
        match verdict {
            Err(failure) => *row = Status::closed(row.name, failure.code, failure.message),
            Ok(()) if row.available && local.as_ref().is_ok_and(|local| local.is_on()) => {
                row.deferred_checks.push(CHECKED_AT_START.to_owned());
            }
            Ok(()) => {}
        }
    }
}

fn verdict(
    local: LocalOnly,
    facts: &Facts,
    query: &Query,
    row: &Status,
) -> Result<(), Failure> {
    let asked = operation(facts.provider, query, row.name);
    let run = matches!(asked, Operation::Run(_));
    check(local, facts.provider, asked)?;
    // The plan is read before a run only, and only where the row is open yet.
    match &facts.plan {
        Some(plan)
            if local.is_on() && run && row.available && facts.provider == Provider::Claude =>
        {
            claude_subscription_plan(claude_plan_account(plan), local)
                .map(drop)
                .map_err(Error::into_failure)
        }
        _ => Ok(()),
    }
}

/// The request a row of this question stands for.
fn operation(provider: Provider, query: &Query, name: &str) -> Operation {
    match query {
        Query::Auth => sign_in(provider, name),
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

fn sign_in(provider: Provider, name: &str) -> Operation {
    let extra_arguments = false;
    match name {
        "auth_status" => Operation::Probe { extra_arguments },
        "sign_out" => Operation::SignOut { extra_arguments },
        _ => Operation::SignIn {
            by_code: name == Method::by_code(provider).feature(),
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
        extra_arguments: false,
        api_key: has(api_key::FEATURE),
        output_schema: has("output_schema"),
        reports: has("reports"),
        answer_deltas: has("answer_deltas"),
        turn_limit: has("max_turns"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::auth::decode_claude_account;
    use crate::system::policy::Source;
    use serde_json::json;

    #[test]
    fn a_run_row_and_the_admission_agree_about_the_plan() {
        let on = LocalOnly::On(Source::Client);
        let query = Query::Legacy(
            super::super::LegacyQuery::new("prompt_only".to_owned(), None, false, Vec::new())
                .unwrap(),
        );
        for plan in ["pro", "Max", "team", "enterprise", "ultra", "free", "unknown"] {
            // What the account check does with Claude's own status answer.
            let data = json!({"loggedIn":true, "authMethod":"claude.ai",
                "apiProvider":"firstParty", "subscriptionType":plan});
            let account = decode_claude_account(data.as_object().unwrap(), 0, false).unwrap();
            let admitted = claude_subscription_plan(account, on)
                .map(drop)
                .map_err(Error::into_failure);
            let entry = json!({"provider":"claude", "plan":plan});
            let facts = Facts::read(&entry, &json!([]), None).unwrap();
            let mut rows = [Status::open("text")];
            close(&mut rows, &query, &facts, &Ok(on));
            assert_eq!(rows[0].available, admitted.is_ok(), "{plan}");
            let message = admitted.err().map(|failure| failure.message);
            assert_eq!(rows[0].message, message, "{plan}");
            let mut rows = [Status::open("text")];
            close(&mut rows, &query, &facts, &Ok(LocalOnly::Off));
            assert!(rows[0].available && rows[0].deferred_checks.is_empty(), "{plan}");
        }
    }

    #[test]
    fn a_row_that_stays_open_in_the_mode_says_that_the_start_checks_again() {
        let facts = Facts::read(&json!({"provider":"claude"}), &json!([]), None).unwrap();
        let mut rows = [Status::open("auth_status")];
        close(&mut rows, &Query::Auth, &facts, &Ok(LocalOnly::On(Source::Client)));
        assert!(rows[0].available);
        assert_eq!(rows[0].deferred_checks, [CHECKED_AT_START]);
    }
}
