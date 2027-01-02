//! `delete_chat` and `archive_chat`: one operation that changes one saved chat,
//! named by its full ID. No prompt is sent. The provider's part does the change
//! and proves it; the claim, the record of an unfinished delete and the entry
//! of "local calls only" are handled here.

use crate::account::host_auth::select;
use crate::base::failure::{Failure, Result};
use crate::providers::codex_app_server::{chats as codex, local_only::launch as local_launch};
use crate::providers::{Provider, codex_auth_launch, config_path, is_session_id, restrict_environment};
use crate::rules::local_only::{Operation, refused as local_refusal};
use crate::run::operation::{check_executable, deadline_after, probe_directory};
use crate::system::claims::{Claim, Marker, Store};
use crate::system::platform;
use crate::system::policy::LocalOnly;
use crate::system::process::{self, CHILD_ENVIRONMENT, Stop};
use crate::wire::fields::{deadline, executable};
use crate::wire::protocol::RunIdentity;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::time::Instant;

/// The `hello` feature of the operation.
pub(crate) const FEATURE: &str = "chat_change";
const NOT_CLAUDE: &str = "delete_chat and archive_chat are not offered for Claude Code chats yet.";
const ONE_ID: &str = "Give the full ID of one chat, as the library reported it.";
const FUNCTION: &str = "Changing a saved chat";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Delete,
    Archive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Deleted,
    NotFound,
    Archived,
    AlreadyArchived,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    #[serde(rename = "type")]
    _kind: String,
    #[serde(rename = "operation_id")]
    _id: String,
    #[serde(rename = "provider")]
    _provider: String,
    /// Read by the stdin reader, as is the next.
    #[serde(default, rename = "local_only")]
    _local_only: bool,
    #[serde(default, rename = "require_local_only")]
    _require_local_only: bool,
    action: Action,
    session_id: String,
    cwd: String,
    #[serde(deserialize_with = "seconds")]
    deadline_seconds: f64,
    #[serde(default, deserialize_with = "launcher")]
    executable: Option<Vec<String>>,
}

fn seconds<'de, D: Deserializer<'de>>(input: D) -> std::result::Result<f64, D::Error> {
    let frame = Map::from_iter([("deadline_seconds".to_owned(), Value::deserialize(input)?)]);
    deadline(&frame).map_err(|()| D::Error::custom("deadline_seconds"))
}

fn launcher<'de, D: Deserializer<'de>>(input: D) -> std::result::Result<Option<Vec<String>>, D::Error> {
    let value = Value::deserialize(input)?;
    executable(Some(&value)).map_err(|()| D::Error::custom("executable"))
}

impl Request {
    /// What "local only" judges.
    pub(crate) fn operation(&self) -> Operation {
        let extra_arguments = self.executable.as_ref().is_some_and(|words| words.len() > 1);
        Operation::SavedChat { extra_arguments }
    }
}

/// One change of one chat, with what is claimed and known about it.
pub(crate) struct Target {
    pub(crate) id: String,
    /// The resolved working directory of the call.
    pub(crate) workspace: PathBuf,
    /// The bound account folder.
    pub(crate) store: Store,
    pub(crate) local_only: LocalOnly,
    pub(crate) environment: Vec<(OsString, OsString)>,
    /// The claim of the chat, then those of its sub-agents.
    pub(crate) held: Vec<Claim>,
    /// The record of an unfinished delete of this chat.
    pub(crate) marker: Option<Marker>,
    /// Whether the entry of "local calls only" names this workspace.
    pub(crate) recorded: Option<bool>,
    /// The chats of this call that a failure leaves unchanged or stored.
    pub(crate) remaining: Vec<String>,
}

/// The result frame's body.
fn finished(id: &RunIdentity, result: std::result::Result<Outcome, (Failure, Vec<String>)>) -> Value {
    let mut body = json!({"operation_id": id.run_id, "provider": id.provider.name()});
    match result {
        Ok(outcome) => body["outcome"] = json!(outcome),
        Err((failure, remaining)) => {
            body["outcome"] = json!("error");
            body["error"] = failure.to_json();
            if !remaining.is_empty() {
                body["error"]["remaining"] = json!(remaining);
            }
        }
    }
    body
}

/// The answer to a request that was refused before anything started.
pub(crate) fn refused(id: &RunIdentity, failure: &Failure) -> Value {
    finished(id, Err((failure.clone(), Vec::new())))
}

pub(crate) async fn run(
    id: RunIdentity,
    request: Option<Request>,
    stop: &Stop,
    start: Instant,
    local_only: LocalOnly,
) -> Value {
    let Some(request) = request else {
        return refused(&id, &Failure::invalid_frame());
    };
    let deadline = deadline_after(request.deadline_seconds, start);
    let mut remaining = Vec::new();
    let done = carry_out((id.provider, &request), &mut remaining, (local_only, stop, deadline)).await;
    finished(&id, done.map_err(|error| (error.into_failure(), remaining)))
}

async fn carry_out(
    (provider, request): (Provider, &Request),
    remaining: &mut Vec<String>,
    (local_only, stop, deadline): (LocalOnly, &Stop, Instant),
) -> Result<Outcome> {
    // Nothing but one full ID ever reaches a CLI, which also takes names.
    if !is_session_id(&request.session_id) {
        return Err(Failure::invalid_request(ONE_ID).into());
    }
    if provider == Provider::Claude {
        return Err(Failure::unsupported(NOT_CLAUDE).into());
    }
    let cwd = Path::new(&request.cwd);
    let workspace = cwd.is_absolute().then(|| platform::resolve(cwd).ok()).flatten();
    let workspace = workspace.filter(|path| path.is_dir()).ok_or_else(Failure::missing_directory)?;
    check_executable(request.executable.as_deref())?;
    let binding = crate::account::folder::environment(provider, stop, deadline).await?;
    let mut environment = binding.environment.clone();
    let operation = binding.keep(async {
        let store = crate::account::folder::store(provider, &environment, &workspace);
        let bound = store.clone();
        let bind = process::bounded_fs("chat-store", deadline, "The account folder lookup did not finish.", move || {
            bound.bind(true, false)
        });
        process::before_stop(bind, stop, deadline).await??;
        // Only a delete may take a chat whose delete was not finished.
        let store = match request.action {
            Action::Delete => store.taking_marked(),
            Action::Archive => store,
        };
        let claim = store.claim(&request.session_id, true, stop, deadline).await?;
        let marker = store.marker(&claim, &request.session_id, &workspace)?;
        let recorded = store.recorded_workspace(&claim, &workspace);
        if local_only.is_on() && recorded != Some(true) {
            let rule = "the mode did not start this chat with this account folder and workspace";
            return Err(local_refusal(FUNCTION, rule).into());
        }
        restrict_environment(&mut environment, provider, local_only);
        environment.retain(|(name, _)| !provider.is_store_variable(name));
        if let Some(home) = store.bound_path() {
            environment.push((provider.store_variable().into(), home.into()));
        }
        let mut target = Target {
            id: request.session_id.clone(),
            workspace: workspace.clone(),
            store,
            local_only,
            environment,
            held: vec![claim],
            marker,
            recorded,
            remaining: Vec::new(),
        };
        let done = on_codex(request, &mut target, stop, deadline).await;
        remaining.clone_from(&target.remaining);
        let outcome = done?;
        if matches!(outcome, Outcome::Deleted | Outcome::NotFound) {
            forget(&target)?;
        }
        remaining.clear();
        Ok(outcome)
    });
    operation.await
}

/// The entry of "local calls only" goes with the chat, then the records of the
/// delete, that of the named chat last.
fn forget(target: &Target) -> std::result::Result<(), Failure> {
    if let Some(root) = target.held.first() {
        target.store.forget(root)?;
    }
    if target.marker.is_some() {
        target.held.iter().rev().try_for_each(|claim| target.store.remove_marker(claim))?;
    }
    Ok(())
}

/// Find the CLI as sign-in does and make the change on its App Server.
async fn on_codex(request: &Request, target: &mut Target, stop: &Stop, deadline: Instant) -> Result<Outcome> {
    let directory = probe_directory(Provider::Codex)?;
    let cwd = directory.path();
    let private = config_path(cwd)?;
    let launch = match target.local_only {
        LocalOnly::Off => codex_auth_launch(private),
        _ => local_launch(private),
    };
    let mut detected = Default::default();
    let selected = select(
        Provider::Codex,
        request.executable.as_deref(),
        cwd,
        stop,
        deadline,
        (&mut detected, target.local_only),
        async |mut installation, _| {
            installation.check(&[&launch]).await?;
            if !installation.compatible() {
                return Err(Failure::unsupported("The Codex App Server command is incompatible.").into());
            }
            Ok(process::command(&installation.argv, launch.argv().cloned()))
        },
    );
    let argv = CHILD_ENVIRONMENT.scope(target.environment.clone(), selected).await?;
    let done = codex::change(request.action, target, (argv, cwd), (stop, deadline)).await;
    let cleanup = process::settle_orphans(deadline).await;
    let outcome = done?;
    cleanup?;
    Ok(outcome)
}
