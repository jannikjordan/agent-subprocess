//! One explicit native trust operation under a host-enforced maintenance window.

mod native;
mod paths;
#[cfg(test)]
mod tests;

use crate::user_cli::screen::Screen;
use crate::{
    claims::{LockedFile, sha256},
    operation::{check_executable, deadline_after},
    platform::{self, Platform},
    process::{Stop, StopReason, check_deadline},
    protocol::RunIdentity,
    providers::Provider,
};
use paths::{FileSnapshot, Paths};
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
            crate::compat::meets_ephemeral_minimum(provider, version, minimum_version(provider))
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
    ($($name:ident => ($code:literal, $reason:literal, $message:literal)),+ $(,)?) => {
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
}

#[cfg(windows)]
const STAGE_CLEANUP_SKIPPED: Problem = Problem::new(
    VERIFY.0,
    VERIFY.1,
    Cow::Borrowed("Staging cleanup was skipped because the file could be the live trust store."),
    None,
);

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
        || (request.action == Action::Inspect && request.dry_run)
    {
        return Err(INVALID);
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
        let Some(hash) = request
            .preview_token
            .as_deref()
            .and_then(|s| s.strip_prefix("v1:"))
        else {
            return Err(TOKEN);
        };
        if hash.len() != 64
            || !hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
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
            native::run(&request, id.provider, platform, stop, start, &mut progress).await
        }
        (Err(problem), _) => Err(problem),
        (_, None) => Err(UNQUALIFIED),
    };
    progress.finish(id, result)
}

struct Transaction<'a> {
    request: &'a Request,
    provider: Provider,
    deadline: Instant,
    stop: &'a Stop,
}

impl Transaction<'_> {
    async fn run(
        &self,
        adapter: &mut impl Adapter,
        mut paths: Paths,
        progress: &mut Progress,
    ) -> Result<Value> {
        adapter.protect(&paths.workspace, &paths.store)?;
        if adapter.writer_detected() {
            return Err(BUSY);
        }
        stopped(self.stop, self.deadline)?;
        let mut lock = None;
        stopped(self.stop, self.deadline)?;
        let scope = paths.scope(self.provider, self.request.action, self.deadline)?;
        // A read can start a helper even if it fails or the token later proves stale.
        let mut expected = paths.read_store()?;
        paths.recheck(&scope, &expected, self.deadline)?;
        let result = self
            .apply(
                adapter,
                &mut paths,
                &scope,
                &mut expected,
                progress,
                &mut lock,
            )
            .await;
        let cleanup_end = Instant::now() + Duration::from_secs(5);
        progress.helper_stopped = adapter.cleanup(cleanup_end).await;
        #[cfg(windows)]
        if matches!(&result, Err(error) if error.2.ends_with(STAGE_CLEANUP_SKIPPED.2.as_ref())) {
            if !progress.helper_stopped || paths.recheck_store(&expected, cleanup_end).is_err() {
                progress.mutation = "unknown";
            }
            return result;
        }
        let dispatch_blocked_by_lock = progress.mutation == "not_started"
            && matches!(&result, Err(error) if error.1 == LOCKED.1);
        if progress.helper_stopped {
            let scope_drift = scope.recheck_namespace(cleanup_end).is_err();
            if paths.recheck_store(&expected, cleanup_end).is_err()
                || (progress.mutation == "verified_changed"
                    && adapter.verify_replacement(&paths, &expected).is_err())
            {
                if dispatch_blocked_by_lock {
                    return result;
                }
                progress.mutation = "unknown";
                return Err(VERIFY);
            }
            if scope_drift {
                // A changed workspace does not undo proof that the original store stayed intact.
                if progress.mutation == "not_started" && result.is_err() {
                    return Err(DRIFT);
                }
                progress.mutation = "unknown";
                return Err(VERIFY);
            }
        } else if progress.mutation != "verified_changed" && !dispatch_blocked_by_lock {
            progress.mutation = "unknown";
        }
        if matches!(&result, Err(error) if error.1 == VERIFY.1) {
            return result;
        }
        stopped(self.stop, self.deadline)?;
        if !progress.helper_stopped {
            return result.and(Err(TEARDOWN));
        }
        result
    }

    async fn apply(
        &self,
        adapter: &mut impl Adapter,
        paths: &mut Paths,
        scope: &Screen,
        expected: &mut FileSnapshot,
        progress: &mut Progress,
        lock: &mut Option<LockedFile>,
    ) -> Result<Value> {
        let before = adapter.read(paths, &expected.bytes, self.deadline).await?;
        if before.inputs.managed.is_null() {
            return Err(MANAGED);
        }
        if let Some(path) = &before.state.inherited_from {
            paths::canonical_directory(path)?;
        }
        let action = self.request.action;
        let mut report = json!({
            "workspace": paths.workspace, "profile": paths.profile,
            "prior": before.state, "current": before.state,
            "disposition": "inspected",
        });
        if action != Action::Inspect {
            let edit = adapter.edit(paths, &before, &expected.bytes, action)?;
            let preview_note = if self.request.dry_run && before.semantic != edit.semantic {
                adapter.qualify_preview(paths)?
            } else {
                None
            };
            if let Some(path) = &edit.state.inherited_from {
                paths::canonical_directory(path)?;
            }
            let revoked_outside_scope = before
                .outside_scope_after_revoke
                .as_ref()
                .filter(|expected| action == Action::Revoke && **expected != before.outside_scope);
            let expected_outside_scope = revoked_outside_scope.unwrap_or(&before.outside_scope);
            let mut digest = json!([
                1,
                self.provider.name(),
                before.inputs.installation,
                action,
                paths.workspace,
                paths.profile_input,
                paths.store,
                paths.selection_revision(),
                scope.namespace_revision(),
                expected.id,
                expected.links,
                sha256::hex(expected.bytes.clone()),
                before.revision,
                before.inputs.managed,
                before.outside_scope,
                before.state,
                edit.semantic,
                edit.state,
                edit.future_linked_checkouts
            ]);
            digest.as_array_mut().expect("preview digest array").extend(
                edit.alternate_semantic
                    .iter()
                    .chain(revoked_outside_scope)
                    .cloned(),
            );
            #[cfg(unix)]
            digest
                .as_array_mut()
                .expect("preview digest array")
                .push(json!(expected.metadata));
            let token = format!(
                "v1:{}",
                sha256::hex(serde_json::to_vec(&digest).map_err(|_| VERIFY)?)
            );
            paths.recheck(scope, expected, self.deadline)?;
            revalidate_inputs(adapter, paths, &before.inputs)?;
            stopped(self.stop, self.deadline)?;
            if self.request.dry_run {
                report["disposition"] = json!("previewed");
                report["current"] = json!(edit.state);
                report["preview_token"] = json!(token);
                report["future_linked_checkouts"] = json!(edit.future_linked_checkouts);
                if expected.links > 1
                    && (before.semantic != edit.semantic || before.state != edit.state)
                {
                    report["splits_hard_links"] = json!(true);
                }
                if let Some(note) = preview_note {
                    report["preview_note"] = json!(note);
                }
                progress.mutation = "verified_unchanged";
                return Ok(report);
            }
            if self.request.preview_token.as_deref() != Some(&token) {
                return Err(TOKEN);
            }
            if before.semantic == edit.semantic && before.state == edit.state {
                report["disposition"] = json!("no_change");
            } else {
                paths.prepare_directories()?;
                *lock = Some(paths.lock()?);
                paths.recheck(scope, expected, self.deadline)?;
                // Commit has been authorized. Readback and cleanup run even on a failed
                // write response or when the caller cancels during dispatch.
                let end = Instant::now() + Duration::from_secs(5);
                let committed = adapter
                    .commit(paths, &before, &edit, end, &mut |adapter, final_check| {
                        paths.recheck(scope, expected, self.deadline)?;
                        revalidate_inputs(adapter, paths, &before.inputs)?;
                        final_check()?;
                        stopped(self.stop, self.deadline)?;
                        if progress.mutation != "not_started" {
                            return Err(VERIFY);
                        }
                        progress.mutation = "unknown";
                        Ok(())
                    })
                    .await;
                if progress.mutation == "not_started" {
                    return committed.and(Err(VERIFY));
                }
                if matches!(&committed, Err(error) if error.1 == TEARDOWN.1) {
                    return Err(VERIFY);
                }
                let after_file = paths.read_store().map_err(|_| VERIFY)?;
                let after = adapter
                    .read(paths, &after_file.bytes, end)
                    .await
                    .map_err(|_| VERIFY)?;
                paths.recheck(scope, &after_file, end).map_err(|_| VERIFY)?;
                if after_file.id.is_some()
                    && (after.semantic == edit.semantic
                        || edit.alternate_semantic.as_ref() == Some(&after.semantic))
                    && after.state == edit.state
                    && after.inputs == before.inputs
                    && &after.outside_scope == expected_outside_scope
                    && adapter.preserves_bytes(&expected.bytes, &after_file.bytes)
                {
                    adapter.verify_replacement(paths, &after_file)?;
                    progress.mutation = "verified_changed";
                    report["disposition"] = json!("changed");
                    report["current"] = json!(after.state);
                    if expected.links > 1 && after_file.id != expected.id {
                        report["splits_hard_links"] = json!(true);
                    }
                    *expected = after_file;
                } else {
                    if before.semantic == after.semantic
                        && before.state == after.state
                        && before.inputs == after.inputs
                        && before.outside_scope == after.outside_scope
                        && *expected == after_file
                    {
                        progress.mutation = "verified_unchanged";
                        *expected = after_file;
                        return committed.and(Err(VERIFY));
                    }
                    return Err(VERIFY);
                }
                committed?;
                stopped(self.stop, self.deadline)?;
                return Ok(report);
            }
        } else {
            paths.recheck(scope, expected, self.deadline)?;
            revalidate_inputs(adapter, paths, &before.inputs)?;
        }
        stopped(self.stop, self.deadline)?;
        progress.mutation = "verified_unchanged";
        Ok(report)
    }
}

fn revalidate_inputs(adapter: &impl Adapter, paths: &Paths, expected: &Inputs) -> Result<()> {
    let current = adapter.inputs(paths)?;
    if current.managed != expected.managed {
        return Err(MANAGED);
    }
    if current.installation != expected.installation {
        return Err(DRIFT);
    }
    if adapter.writer_detected() {
        return Err(BUSY);
    }
    Ok(())
}
