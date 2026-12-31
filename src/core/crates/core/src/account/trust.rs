//! One explicit native trust operation under a host-enforced maintenance window.

mod native;
pub(crate) use native::{
    Budget, LocalSources, harmless_setting, local_sources, managed_documents,
    managed_fixture, managed_sources, registry_documents,
    read_document,
};
#[cfg(test)]
pub(crate) use native::registry_text;
mod paths;
mod preview;
#[cfg(test)]
mod tests;
mod transaction;

use crate::system::policy::LocalOnly;
use crate::rules::run_rules::TRUST_MESSAGE_MALFORMED_TOKEN;
use crate::screening::user_cli::screen::Screen;
use crate::{
    system::claims::{LockedFile, sha256},
    run::operation::{check_executable, deadline_after},
    system::platform::{self, Platform},
    system::process::{Stop, StopReason, check_deadline},
    wire::protocol::RunIdentity,
    providers::Provider,
};
use paths::{FileSnapshot, Paths};
use transaction::Transaction;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};
use tokio::time::{Duration, Instant};

// Activation is independent of the CLI version and requires A3 through A6 evidence.
const ACTIVATED: &[(Provider, Platform)] = &[
    (Provider::Codex, Platform::Linux),
    (Provider::Codex, Platform::Darwin),
    (Provider::Codex, Platform::Win32),
    (Provider::Claude, Platform::Linux),
    (Provider::Claude, Platform::Darwin),
    (Provider::Claude, Platform::Win32),
];

fn minimum_version(provider: Provider) -> [u32; 3] {
    match provider {
        Provider::Codex => [0, 178, 0],
        Provider::Claude => [2, 1, 351],
    }
}

fn qualify(provider: Provider, activated: bool, banner: Option<&[u8]>) -> Result<()> {
    if activated
        && banner.is_some_and(|version| {
            crate::install::compat::meets_ephemeral_minimum(provider, version, minimum_version(provider))
        })
    {
        Ok(())
    } else {
        Err(UNQUALIFIED)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Inspect,
    Grant,
    Revoke,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    #[serde(rename = "type")]
    _kind: String,
    operation_id: String,
    provider: String,
    folder: String,
    action: Action,
    deadline_seconds: f64,
    maintenance_window: bool,
    /// Read by the stdin reader.
    #[serde(default, rename = "local_only")]
    _local_only: bool,
    #[serde(default, rename = "require_local_only")]
    _require_local_only: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    consent: bool,
    #[serde(default, deserialize_with = "present")]
    preview_token: Option<String>,
    #[serde(default, deserialize_with = "present")]
    executable: Option<Vec<String>>,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    value: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

impl std::fmt::Debug for Request {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("WorkspaceTrustRequest(..)")
    }
}

type Result<T> = std::result::Result<T, Problem>;

#[derive(Debug)]
struct Problem(
    &'static str,
    &'static str,
    Cow<'static, str>,
    Option<PathBuf>,
);

impl Problem {
    const fn new(
        code: &'static str,
        reason: &'static str,
        message: Cow<'static, str>,
        root: Option<PathBuf>,
    ) -> Self {
        Self(code, reason, message, root)
    }
}

macro_rules! problems {
    ($($name:ident => ($code:literal, $reason:literal, $message:expr)),+ $(,)?) => {
        $(const $name: Problem = Problem($code, concat!("workspace_trust_", $reason), Cow::Borrowed($message), None);)+
    };
}
problems! {
    INVALID => ("invalid_request", "invalid", "Invalid workspace trust request."),
    UNSAFE => ("invalid_request", "path", "Use an unambiguous absolute workspace path."),
    UNQUALIFIED => ("unsupported_setting", "unqualified", "Workspace trust is unavailable for this provider, build, operating system or store."),
    MANAGED => ("unsupported_setting", "managed", "Trust policy could not be attested or controls this workspace."),
    DRIFT => ("provider_error", "drift", "Workspace trust inputs changed during the operation."),
    VERIFY => ("provider_error", "verification_failed", "The workspace trust change could not be verified."),
    TOKEN => ("invalid_request", "preview", "A current preview token for this change is required."),
    CANCELLED => ("cancelled", "cancelled", "Workspace trust operation cancelled."),
    TIMEOUT => ("timeout", "timeout", "Workspace trust operation timed out."),
    WINDOW => ("invalid_request", "window", "A host-enforced maintenance window is required."),
    CONSENT => ("invalid_request", "consent", "Explicit user consent is required."),
    MISSING => ("cli_missing", "executable", "Install the requested official provider CLI."),
    BUSY => ("unsupported_setting", "profile_busy", "The provider profile is in use."),
    TEARDOWN => ("core_error", "teardown", "Provider helper shutdown could not be confirmed."),
    LOCKED => ("unsupported_setting", "lock_busy", "Another workspace trust transaction holds the store lock."),
    SCOPE => ("unsupported_setting", "scope", "The requested directory cannot be changed at exact scope."),
    CONFIG => ("provider_error", "config", "The provider config is malformed or ambiguous."),
    DENIED => ("unsupported_setting", "denied", "The provider has an explicit workspace denial."),
    SIZE => ("provider_error", "config", "The provider config exceeds the workspace trust size limit."),
    // The argument refusals an app reads, in the order `validate` answers them.
    RELATIVE => ("invalid_request", "path", "Use an absolute workspace path without control characters."),
    INSPECT_DRY_RUN => ("invalid_request", "invalid", "Workspace trust inspection cannot be a dry run."),
    MALFORMED_TOKEN => ("invalid_request", "preview", TRUST_MESSAGE_MALFORMED_TOKEN),
}

#[cfg(any(unix, test))]
const DURABILITY: Problem = Problem::new(
    VERIFY.0,
    VERIFY.1,
    Cow::Borrowed("The workspace trust change was verified, but directory sync failed."),
    None,
);

fn stopped(stop: &Stop, deadline: Instant) -> Result<()> {
    match stop.reason() {
        Some(StopReason::Invalid) => Err(INVALID),
        Some(_) => Err(CANCELLED),
        None if check_deadline(deadline).is_err() => Err(TIMEOUT),
        None => Ok(()),
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
struct State {
    stored: &'static str,
    effective: &'static str,
    inherited_from: Option<PathBuf>,
}

#[derive(PartialEq, Eq)]
struct Inputs {
    managed: Value,
    /// Identity of the executable and launcher that produced the observed version.
    installation: Value,
}

struct Snapshot {
    revision: String,
    inputs: Inputs,
    semantic: Value,
    outside_scope: Value,
    outside_scope_after_revoke: Option<Value>,
    state: State,
}

struct Edit {
    semantic: Value,
    alternate_semantic: Option<Value>,
    state: State,
    future_linked_checkouts: Option<&'static str>,
}

// The final check runs after shared revalidation and before marking mutation dispatched.
type Begin<'a, A> = dyn FnMut(&A, &mut dyn FnMut() -> Result<()>) -> Result<()> + 'a;

/// An adapter owns the qualified namespace and admission protection through cleanup.
/// Reads attest native state independently. Commit dispatches at most one exact edit.
trait Adapter {
    /// Establish namespace and admission protection before any helper can start.
    fn protect(&mut self, workspace: &Path, store: &Path) -> Result<()>;
    fn writer_detected(&self) -> bool;
    // Reattest the protected policy sources and executable at dispatch without starting helpers.
    fn inputs(&self, paths: &Paths) -> Result<Inputs>;
    // After commit, read opens fresh native state independently of the write response.
    // The adapter attests effective trust for the target and required neighboring paths.
    async fn read(&mut self, paths: &Paths, raw: &[u8], deadline: Instant) -> Result<Snapshot>;
    fn edit(&self, paths: &Paths, before: &Snapshot, raw: &[u8], action: Action) -> Result<Edit>;
    fn qualify_preview(&self, _paths: &Paths) -> Result<Option<&'static str>> {
        Ok(None)
    }
    async fn commit(
        &mut self,
        paths: &Paths,
        before: &Snapshot,
        edit: &Edit,
        deadline: Instant,
        begin: &mut Begin<'_, Self>,
    ) -> Result<()>;
    fn verify_replacement(&self, _paths: &Paths, _current: &FileSnapshot) -> Result<()> {
        Ok(())
    }
    fn preserves_bytes(&self, _prior: &[u8], _current: &[u8]) -> bool {
        true
    }
    async fn cleanup(&mut self, deadline: Instant) -> bool;
}

struct Progress {
    mutation: &'static str,
    helper_stopped: bool,
}

impl Progress {
    fn new() -> Self {
        Self {
            mutation: "not_started",
            helper_stopped: true,
        }
    }

    fn finish(self, id: RunIdentity, result: Result<Value>) -> Value {
        let mut frame = json!({
            "operation_id": id.run_id, "provider": id.provider.name(),
            "mutation_state": self.mutation,
            "helper_state": if self.helper_stopped { "stopped" } else { "unconfirmed" },
        });
        match result {
            Ok(report) => {
                frame["outcome"] = json!("success");
                frame["report"] = report;
            }
            Err(Problem(code, reason, mut message, root)) => {
                if let Some((end, _)) = message.char_indices().nth(256) {
                    message.to_mut().truncate(end);
                }
                frame["outcome"] = json!("error");
                frame["error"] = json!({"code": code, "reason": reason, "message": message});
                if let Some(root) = root {
                    frame["error"]["effective_root"] = json!(root);
                }
            }
        }
        frame
    }
}

fn validate(id: &RunIdentity, request: Option<Request>) -> Result<Request> {
    let request = request.ok_or(INVALID)?;
    if request.operation_id != id.run_id
        || request.provider != id.provider.name()
        || !request.deadline_seconds.is_finite()
        || request.deadline_seconds <= 0.0
        || request.executable.as_ref().is_some_and(Vec::is_empty)
        || check_executable(request.executable.as_deref()).is_err()
    {
        return Err(INVALID);
    }
    if !paths::shown(Path::new(&request.folder)) {
        return Err(RELATIVE);
    }
    if request.action == Action::Inspect && request.dry_run {
        return Err(INSPECT_DRY_RUN);
    }
    if request.preview_token.as_deref().is_some_and(|token| !preview::well_formed(token)) {
        return Err(MALFORMED_TOKEN);
    }
    if !request.maintenance_window {
        return Err(WINDOW);
    }
    if request.action == Action::Inspect || request.dry_run {
        if request.consent || request.preview_token.is_some() {
            return Err(INVALID);
        }
    } else {
        if !request.consent {
            return Err(CONSENT);
        }
        if request.preview_token.is_none() {
            return Err(TOKEN);
        }
    }
    paths::spelling(Path::new(&request.folder))?;
    Ok(request)
}

/// Disabled cells are rejected before a provider or profile is opened.
pub(crate) async fn run(
    id: RunIdentity,
    request: Option<Request>,
    stop: &Stop,
    start: Instant,
    local_only: LocalOnly,
) -> Value {
    #[cfg(test)]
    if let Ok(Some(mut fixture)) = tests::ROUTE.try_with(|route| route.borrow_mut().take()) {
        let mut progress = Progress::new();
        let result = match validate(&id, request) {
            Ok(request) => {
                fixture
                    .transact(&request, id.provider, stop, start, &mut progress)
                    .await
            }
            Err(error) => Err(error),
        };
        return progress.finish(id, result);
    }
    let mut progress = Progress::new();
    let result = match (validate(&id, request), platform::current()) {
        (Ok(request), Some(platform)) => {
            native::run(&request, id.provider, platform, (stop, local_only), start, &mut progress).await
        }
        (Err(problem), _) => Err(problem),
        (_, None) => Err(UNQUALIFIED),
    };
    progress.finish(id, result)
}
