//! One SDK frame, from its bytes to what the core does with it.

mod check;
mod inventory;
mod local;
mod run;
mod session;
mod status;

pub use check::CheckFrame;
pub use inventory::InventoryFrame;
pub(crate) use local::local_status_answer;
pub(in crate::wire) use local::wishes;
pub(crate) use run::{REMOVED_ATTESTATION, model_choice};
pub use run::RunFrame;
pub use status::StatusFrame;
#[cfg(test)]
pub(in crate::wire) use run::run_selector_failure;
pub(in crate::wire) use session::parse_session_frame;

use crate::providers::Provider;
use crate::wire::fields::is_wire_id;
use crate::wire::members::{Field, Members, members, plain};
use check::parse_check_frame;
use inventory::{INVENTORY, parse_inventory};
use local::parse_local_status_frame;
use run::parse_run_frame;
use serde_json::{Map, Value};
use session::SESSION_IDENTITY;
use status::parse_status_frame;
pub(in crate::wire) use session::OPEN_SESSION;

/// A sign-in code on its way to the CLI. Its text never prints.
pub struct SignInCode(String);

impl SignInCode {
    /// The code without its outer whitespace; none when it is too long to keep.
    pub(crate) fn read(code: &str) -> Option<Self> {
        let code = code.trim();
        (code.len() <= crate::rules::run_rules::table::AUTH_CODE_LENGTH.1).then(|| Self(code.into()))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SignInCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SignInCode")
    }
}

/// Run identity echoed in every event frame.
#[derive(Clone, Debug)]
pub struct RunIdentity {
    pub run_id: String,
    pub provider: Provider,
}

/// What the stdin reader saw.
#[derive(Debug)]
pub enum Inbound {
    /// What the request that follows asks for under "local only". The reader
    /// sends it only where the client set one of the options.
    LocalOnly(crate::system::policy::Asked),
    /// The `local_only_status` question, by its ID.
    LocalOnlyStatus(String),
    Check(CheckFrame),
    Status(StatusFrame),
    Run(RunFrame),
    Inventory(InventoryFrame),
    Auth(
        crate::account::host_auth::Identity,
        Option<crate::account::host_auth::Request>,
    ),
    /// A code the app submits to a running sign-in; none for one refused unread.
    AuthCode(Option<SignInCode>),
    WorkspaceTrust(RunIdentity, Option<crate::account::trust::Request>),
    InstallCli(RunIdentity, Option<crate::install::host_install::Request>),
    CliUpdate(RunIdentity, Option<crate::install::host_install::update::Request>),
    OpenSession(RunIdentity, Option<Map<String, Value>>),
    SelfTest(RunIdentity, Option<crate::run::self_test::Request>),
    ChatChange(RunIdentity, Option<crate::chats::Request>),
    /// An empty map carries a rejected frame with a usable command ID.
    Command(String, Map<String, Value>),
    SessionOverflow,
    EventCredit(String, u64),
    Cancel,
    /// A `run` frame that broke its schema but names a valid run and provider.
    InvalidRun {
        run_id: String,
        provider: Provider,
        scoped: bool,
    },
    /// A `list_providers` frame that broke its schema.
    InvalidInventory,
    /// Anything else that is not a valid frame.
    Invalid,
    Eof,
}

/// A host operation: its identity, and its request when the whole frame fits.
fn host_operation<T: serde::de::DeserializeOwned>(
    text: &str,
    frame: fn(RunIdentity, Option<T>) -> Inbound,
) -> Inbound {
    members(text, TRUST_IDENTITY)
        .and_then(|header| identity(&header, "operation_id"))
        .map_or(Inbound::Invalid, |id| {
            frame(id, serde_json::from_str(text).ok())
        })
}

fn identity(frame: &Map<String, Value>, key: &str) -> Option<RunIdentity> {
    let id = frame.get(key)?.as_str()?.to_owned();
    let provider = Provider::parse(frame.get("provider")?.as_str()?)?;
    is_wire_id(&id).then_some(RunIdentity {
        run_id: id,
        provider,
    })
}

const AUTH_IDENTITY: &[Field] = &[
    plain("type"),
    plain("auth_id"),
    plain("provider"),
    plain("action"),
];

const HEADER: &[Field] = &[plain("type"), plain("run_id"), plain("provider")];
const TRUST_IDENTITY: &[Field] = &[plain("operation_id"), plain("provider")];

const WINDOW: &[Field] = &[plain("frames"), plain("bytes")];

/// Parse one SDK frame. `first` selects which frame types are in order.
///
/// The frame type and run identity are read first, so a malformed request
/// member can still be attributed to its run.
pub fn parse_frame(line: &[u8], first: bool) -> Inbound {
    parse_operation_frame(line, first, false)
}

pub(super) fn parse_operation_frame(line: &[u8], first: bool, session: bool) -> Inbound {
    let Ok(text) = std::str::from_utf8(line) else {
        return Inbound::Invalid;
    };
    if session {
        return parse_session_frame(text);
    }
    let Some(header) = members(text, HEADER) else {
        return Inbound::Invalid;
    };
    match (header.get("type").and_then(Value::as_str), first) {
        (Some("auth"), true) => {
            let mut repeated = false;
            let header = Members {
                fields: AUTH_IDENTITY,
                repeated: Some(&mut repeated),
                presence_only: false,
            }
            .read(text);
            if repeated {
                return Inbound::Invalid;
            }
            header
                .and_then(crate::account::host_auth::Identity::parse)
                .map_or(Inbound::Invalid, |id| {
                    let request =
                        crate::providers::parse_object(text, &crate::providers::Shape::Unique)
                            .and_then(|frame| crate::account::host_auth::Request::parse(&id, frame));
                    Inbound::Auth(id, request)
                })
        }
        (Some("check"), true) => parse_check_frame(text),
        (Some("feature_status"), true) => parse_status_frame(text),
        (Some("local_only_status"), true) => parse_local_status_frame(text),
        (Some("run"), true) => parse_run_frame(text, header),
        (Some("list_providers"), true) => members(text, INVENTORY)
            .map_or(Inbound::InvalidInventory, |frame| parse_inventory(&frame)),
        (Some("install_cli"), true) => host_operation(text, Inbound::InstallCli),
        (Some("cli_update"), true) => host_operation(text, Inbound::CliUpdate),
        (Some("self_test"), true) => host_operation(text, Inbound::SelfTest),
        (Some("chat_change"), true) => host_operation(text, Inbound::ChatChange),
        (Some("workspace_trust"), true) => host_operation(text, Inbound::WorkspaceTrust),
        (Some("open_session"), true) => members(text, SESSION_IDENTITY)
            .and_then(|header| identity(&header, "session_ref"))
            .map_or(Inbound::Invalid, |id| {
                Inbound::OpenSession(id, members(text, OPEN_SESSION))
            }),
        (Some("cancel"), false) => Inbound::Cancel,
        _ => Inbound::Invalid,
    }
}
