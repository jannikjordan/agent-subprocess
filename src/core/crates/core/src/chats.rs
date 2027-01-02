//! `delete_chat` and `archive_chat`: one operation that changes one saved chat,
//! named by its full ID. No prompt is sent. The provider's part does the change
//! and proves it; the claim, the record of an unfinished delete and the entry
//! of "local calls only" are handled here.

#[cfg(all(test, unix, debug_assertions))]
mod own_tests;
pub(crate) mod roots;

use crate::account::host_auth::select;
use crate::base::failure::{Failure, Result};
use crate::providers::codex_app_server::{chats as codex, local_only::launch as local_launch};
use crate::providers::claude_session::chats as claude;
use crate::providers::{Provider, codex_auth_launch, config_path, is_session_id, restrict_environment};
use crate::rules::local_only::{Operation, refused as local_refusal};
use crate::run::operation::{check_executable, deadline_after, probe_directory};
use crate::system::claims::{ChatFiles, Claim, Marker, Store};
use crate::system::platform;
use crate::system::policy::LocalOnly;
use crate::system::process::{self, CHILD_ENVIRONMENT, Stop, check_deadline, stop_channel};
use crate::wire::fields::{deadline_field, executable_field};
use crate::wire::protocol::RunIdentity;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

/// The `hello` feature of the operation.
pub(crate) const FEATURE: &str = "chat_change";
const PLAIN_EXECUTABLE: &str = "delete_chat and archive_chat need an executable without argument prefixes.";
const ONE_ID: &str = "Give the full ID of one chat, as the library reported it.";
const FUNCTION: &str = "Changing a saved chat";
const NO_SESSION: &str = "The CLI found no session with this ID.";
/// The longest a self test spends on removing its own chat.
const OWN_CLEANUP: Duration = Duration::from_secs(20);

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
    #[serde(deserialize_with = "deadline_field")]
    deadline_seconds: f64,
    #[serde(default, deserialize_with = "executable_field")]
    executable: Option<Vec<String>>,
}

impl Request {
    /// What "local only" judges.
    pub(crate) fn operation(&self) -> Operation {
        let extra_arguments = self.executable.as_ref().is_some_and(|words| words.len() > 1);
        Operation::SavedChat { extra_arguments }
    }
}

/// Stop a change between two steps where the call was stopped or its time is over.
pub(crate) fn due(stop: &Stop, deadline: Instant) -> std::result::Result<(), Failure> {
    if stop.is_set() {
        return Err(Failure::cancelled());
    }
    check_deadline(deadline)
}

pub(crate) fn no_session() -> Failure {
    Failure::new("session_not_found", NO_SESSION)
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
    held: Vec<Claim>,
    /// The record of an unfinished delete of this chat.
    marker: Option<Marker>,
    /// What each held chat had recorded before this call wrote to it.
    before: Vec<Option<Marker>>,
    /// Whether "local calls only" started this chat in this workspace; `None`
    /// where the mode records nothing about it.
    pub(crate) recorded: Option<bool>,
    /// The mode of a valid entry of that.
    mode: Option<String>,
    /// The chats of this call that a failure leaves unchanged or stored.
    pub(crate) remaining: Vec<String>,
    /// A private folder that is a working directory of the chat too.
    pub(crate) private: Option<PathBuf>,
}

impl Target {
    /// Keep the claim of a sub-agent; one that another unfinished delete holds is refused.
    pub(crate) fn hold(&mut self, claim: Claim) -> std::result::Result<(), Failure> {
        self.store.agreeing(&claim, &self.id, &self.workspace, self.marker.as_ref())?;
        self.held.push(claim);
        Ok(())
    }

    /// The chats of an unfinished delete of this chat.
    pub(crate) fn recorded_chats(&self) -> Option<&[String]> {
        self.marker.as_ref().map(|marker| marker.chats.as_slice())
    }

    /// The files of an unfinished delete of this chat.
    pub(crate) fn recorded_files(&self) -> Option<&ChatFiles> {
        self.marker.as_ref().and_then(|marker| marker.files.as_ref())
    }

    /// Record the delete of `chats` before anything is asked, and take the
    /// entry of "local calls only" away so that nothing resumes the chat.
    pub(crate) fn record(
        &mut self,
        chats: &[String],
        files: Option<ChatFiles>,
        due: impl Fn() -> std::result::Result<(), Failure>,
    ) -> std::result::Result<(), Failure> {
        let fresh = self.marker.is_none();
        let mode = match &self.marker {
            Some(marker) => marker.mode.clone(),
            None => self.mode.clone(),
        };
        let files = files.or_else(|| self.recorded_files().cloned());
        let marker = self.store.marker_of(&self.id, &self.workspace, chats, mode, files)?;
        self.marker = Some(marker.clone());
        let written = self
            .held
            .iter()
            .try_for_each(|claim| {
                due()?;
                let before = self.store.record_on(claim)?;
                let agrees = before.as_ref() == Some(&marker);
                self.before.push(before);
                // A record that already agrees is not written again.
                if agrees { Ok(()) } else { self.store.write_marker(claim, &marker) }
            })
            .and_then(|()| self.held.first().map_or(Ok(()), |root| self.store.forget(root)));
        if written.is_err() && fresh {
            self.withdraw()?;
        }
        written
    }

    /// Nothing was changed: put the entry back, and on each chat written to
    /// the record it had, such as that of a former root, or none.
    pub(crate) fn withdraw(&self) -> std::result::Result<(), Failure> {
        let mode = self.marker.as_ref().and_then(|marker| marker.mode.as_deref());
        if let (Some(root), Some(mode)) = (self.held.first(), mode) {
            self.store.keep_entry(root, &self.workspace, mode)?;
        }
        let written = self.held.iter().zip(&self.before);
        written.rev().try_for_each(|(claim, before)| match before {
            Some(record) => self.store.write_marker(claim, record),
            None => self.store.remove_marker(claim),
        })
    }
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

/// What one call changes.
struct Change<'a> {
    provider: Provider,
    action: Action,
    session_id: &'a str,
    cwd: &'a str,
    executable: Option<&'a [String]>,
    /// The chat was started by this operation itself, so that its claim is all
    /// it takes: a failed run of "local calls only" has no entry.
    own: bool,
    /// The private folder of the run that stored such a chat.
    private: Option<&'a Path>,
}

async fn carry_out(
    (provider, request): (Provider, &Request),
    remaining: &mut Vec<String>,
    until: (LocalOnly, &Stop, Instant),
) -> Result<Outcome> {
    let change = Change {
        provider,
        action: request.action,
        session_id: &request.session_id,
        cwd: &request.cwd,
        executable: request.executable.as_deref(),
        own: false,
        private: None,
    };
    apply(change, remaining, until).await
}

/// Delete a chat that this operation started and no one else knows of. It has
/// its own stop, so that it also runs after the caller gave up.
pub(crate) async fn delete_own(
    (provider, session_id): (Provider, &str),
    (cwd, executable, private): (&str, &[String], Option<&Path>),
    (local_only, stop, deadline): (LocalOnly, &Stop, Instant),
) -> std::result::Result<(), Failure> {
    let (_alive, fresh) = stop_channel();
    let stop = if stop.is_set() { &fresh } else { stop };
    let (action, executable) = (Action::Delete, Some(executable));
    let change = Change { provider, action, session_id, cwd, executable, own: true, private };
    let deadline = deadline.min(Instant::now() + OWN_CLEANUP);
    let done = apply(change, &mut Vec::new(), (local_only, stop, deadline)).await;
    done.map(drop).map_err(crate::base::failure::Error::into_failure)
}

async fn apply(
    change: Change<'_>,
    remaining: &mut Vec<String>,
    (local_only, stop, deadline): (LocalOnly, &Stop, Instant),
) -> Result<Outcome> {
    // Nothing but one full ID ever reaches a CLI, which also takes names.
    if !is_session_id(change.session_id) {
        return Err(Failure::invalid_request(ONE_ID).into());
    }
    let cwd = Path::new(change.cwd);
    let workspace = cwd.is_absolute().then(|| platform::resolve(cwd).ok()).flatten();
    let workspace = workspace.filter(|path| path.is_dir()).ok_or_else(Failure::missing_directory)?;
    check_executable(change.executable)?;
    // Only Codex is started for this; the core changes Claude's files itself.
    let prefixed = change.executable.is_some_and(|words| words.len() != 1);
    if change.provider == Provider::Codex && prefixed {
        return Err(Failure::unsupported(PLAIN_EXECUTABLE).into());
    }
    let binding = crate::account::folder::environment(change.provider, stop, deadline).await?;
    let environment = binding.environment.clone();
    let operation = binding.keep(async {
        let until = (local_only, stop, deadline);
        let target = claim(&change, workspace, environment, until).await?;
        let (mut target, mut done) = match change.provider {
            Provider::Codex => {
                let mut target = target;
                let done = on_codex(&change, &mut target, stop, deadline).await;
                (target, done)
            }
            Provider::Claude => claude::change(change.action, target, (stop, deadline)).await?,
        };
        remaining.clone_from(&target.remaining);
        if matches!(done, Ok(Outcome::Deleted | Outcome::NotFound)) {
            done = forget(&target).map(|()| done).unwrap_or_else(|failure| Err(failure.into()));
        }
        // The CLI has ended; a claim that stays held is reported.
        let released = target.held.drain(..).rev().try_for_each(|claim| Claim::release(Some(claim)));
        let outcome = done?;
        remaining.clear();
        released?;
        Ok(outcome)
    });
    operation.await
}

/// Bind the account folder, claim the chat and read what is known about it,
/// before anything is started.
async fn claim(
    change: &Change<'_>,
    workspace: PathBuf,
    mut environment: Vec<(OsString, OsString)>,
    (local_only, stop, deadline): (LocalOnly, &Stop, Instant),
) -> Result<Target> {
    let provider = change.provider;
    let store = crate::account::folder::store(provider, &environment, &workspace);
    let bound = store.clone();
    let lookup = "The account folder lookup did not finish.";
    let bind = process::bounded_fs("chat-store", deadline, lookup, move || bound.bind(true, false));
    process::before_stop(bind, stop, deadline).await??;
    // Only a delete may take a chat whose delete was not finished.
    let store = match change.action {
        Action::Delete => store.taking_marked(),
        Action::Archive => store,
    };
    let claim = store.claim(change.session_id, true, stop, deadline).await?;
    let marker = store.marker(&claim, change.session_id, &workspace)?;
    let entry = store.recorded_mode(&claim, &workspace);
    let taken = marker.as_ref().and_then(|marker| marker.mode.as_ref());
    // A delete that took the entry away keeps what it authorized.
    let recorded = entry.as_ref().map(Option::is_some).or(taken.map(|_| true));
    // A chat this operation started is judged by its folder: an entry of that
    // ID says nothing where a CLI reported the ID of an older chat.
    let recorded = recorded.filter(|_| !change.own);
    // A failed run of the mode recorded nothing about the chat it had started.
    if local_only.is_on() && recorded != Some(true) && !change.own {
        let rule = "the mode did not start this chat with this account folder and workspace";
        return Err(local_refusal(FUNCTION, rule).into());
    }
    restrict_environment(&mut environment, provider, local_only);
    environment.retain(|(name, _)| !provider.is_store_variable(name));
    if let Some(home) = store.bound_path() {
        environment.push((provider.store_variable().into(), home.into()));
    }
    Ok(Target {
        id: change.session_id.to_owned(),
        workspace,
        store,
        local_only,
        environment,
        held: vec![claim],
        marker,
        before: Vec::new(),
        recorded,
        mode: entry.flatten(),
        remaining: Vec::new(),
        private: change.private.map(Path::to_owned),
    })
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
async fn on_codex(change: &Change<'_>, target: &mut Target, stop: &Stop, deadline: Instant) -> Result<Outcome> {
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
        change.executable,
        cwd,
        stop,
        deadline,
        (&mut detected, target.local_only, "deleting or archiving a chat"),
        async |mut installation, _| {
            installation.check(&[&launch]).await?;
            if !installation.compatible() {
                return Err(Failure::unsupported("The Codex App Server command is incompatible.").into());
            }
            Ok(process::command(&installation.argv, launch.argv().cloned()))
        },
    );
    let argv = CHILD_ENVIRONMENT.scope(target.environment.clone(), selected).await?;
    let done = codex::change(change.action, target, (argv, cwd), (stop, deadline)).await;
    let cleanup = process::settle_orphans(deadline).await;
    let outcome = done?;
    cleanup?;
    Ok(outcome)
}
