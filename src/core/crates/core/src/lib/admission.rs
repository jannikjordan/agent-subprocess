//! The one place where an operation is admitted under "local only". It asks
//! the policy and the table before anything is started, and writes the refusal
//! in the shape of the operation.

use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::rules::local_only::{Operation, Profile, Route, check};
use crate::system::policy::{Asked, LocalOnly};
use crate::wire::protocol::{Inbound, RunFrame, RunIdentity, Writer, failed_result};
use crate::{chats, run, session};
use serde_json::{Value, json};

/// The decision for the operation of `first`, or nothing where it was refused
/// and its result is written. A frame that starts nothing passes with `Off`.
pub(super) fn admit(first: &Inbound, asked: Asked, writer: &Writer) -> Option<LocalOnly> {
    let decided = LocalOnly::decide(asked);
    let Some((provider, operation)) = operation(first) else {
        // An inventory spans both providers: each entry is judged by itself,
        // unless the policy cannot be read at all.
        if let (Inbound::Inventory(_), Err(failure)) = (first, &decided) {
            writer.finish_inventory(run::operation::failed_inventory(failure));
            return None;
        }
        return Some(decided.unwrap_or(LocalOnly::Off));
    };
    match decided.and_then(|local| check(local, provider, operation).map(|()| local)) {
        Ok(local) => Some(local),
        Err(failure) => {
            refuse(first, &failure, writer);
            None
        }
    }
}

/// The provider and operation of a frame that can start a process. Every
/// inbound frame is named here, so a new one does not compile without one.
fn operation(first: &Inbound) -> Option<(Provider, Operation)> {
    match first {
        Inbound::Run(request) => Some((request.provider, Operation::Run(route(request)))),
        Inbound::OpenSession(id, _) => Some((id.provider, Operation::Chat)),
        // A request the core could not read starts nothing.
        Inbound::Auth(id, request) => request
            .as_ref()
            .map(|request| (id.provider(), id.operation(request))),
        Inbound::WorkspaceTrust(id, request) => {
            request.as_ref().map(|_| (id.provider, Operation::Trust))
        }
        Inbound::InstallCli(id, request) => {
            request.as_ref().map(|_| (id.provider, Operation::Install))
        }
        Inbound::CliUpdate(id, request) => {
            request.as_ref().map(|_| (id.provider, Operation::Update))
        }
        Inbound::SelfTest(id, request) => {
            request.as_ref().map(|request| (id.provider, request.operation()))
        }
        Inbound::ChatChange(id, request) => {
            request.as_ref().map(|request| (id.provider, request.operation()))
        }
        Inbound::Inventory(_)
        | Inbound::InvalidRun { .. }
        | Inbound::InvalidInventory
        | Inbound::LocalOnly(_)
        | Inbound::LocalOnlyStatus(_)
        | Inbound::Check(_)
        | Inbound::Status(_)
        | Inbound::AuthCode(_)
        | Inbound::Command(..)
        | Inbound::SessionOverflow
        | Inbound::EventCredit(..)
        | Inbound::Cancel
        | Inbound::Invalid
        | Inbound::Eof => None,
    }
}

fn route(request: &RunFrame) -> Route {
    Route {
        profile: Profile::parse(&request.permissions),
        images: !request.images.is_empty(),
        native_tools: request.uses_native_tools(),
        extra_arguments: request.executable.as_ref().is_some_and(|words| words.len() > 1),
        api_key: request.auth.key().is_some(),
        output_schema: request.output_schema.is_some(),
        reports: request.reports.is_some(),
        turn_limit: request.max_turns.is_some(),
    }
}

fn refuse(first: &Inbound, failure: &Failure, writer: &Writer) {
    match first {
        Inbound::Run(request) => {
            writer.finish_run(failed_result(&request.run_id, request.provider, failure));
        }
        Inbound::OpenSession(id, _) => session::refuse(writer, id, failure.clone()),
        Inbound::Auth(id, _) => writer.finish_auth(id.refused(failure.clone())),
        Inbound::WorkspaceTrust(id, _) => writer.finish_trust(trust_refusal(id, failure)),
        Inbound::InstallCli(id, _) => writer.finish_install(install_refusal(id, failure)),
        Inbound::CliUpdate(id, Some(request)) => {
            writer.finish_update(request.refused(id, failure));
        }
        Inbound::SelfTest(id, request) => {
            writer.finish_self_test(run::self_test::refused(id, request.as_ref(), failure));
        }
        Inbound::ChatChange(id, _) => writer.finish_chat(chats::refused(id, failure)),
        _ => writer.close(),
    }
}

fn trust_refusal(id: &RunIdentity, failure: &Failure) -> Value {
    let mut error = failure.to_json();
    error["reason"] = json!("workspace_trust_denied");
    json!({
        "operation_id": id.run_id, "provider": id.provider.name(), "outcome": "error",
        "mutation_state": "not_started", "helper_state": "stopped", "error": error,
    })
}

fn install_refusal(id: &RunIdentity, failure: &Failure) -> Value {
    json!({
        "operation_id": id.run_id, "provider": id.provider.name(), "outcome": "error",
        "error": failure.to_json(),
    })
}

#[cfg(test)]
#[path = "admission/tests.rs"]
mod tests;
