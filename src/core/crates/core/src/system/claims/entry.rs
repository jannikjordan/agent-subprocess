//! What "local calls only" keeps about a chat it started, next to the writer
//! claims: the provider, the account folder, the workspace, the permissions
//! and the native ID, never any content. The mode resumes no other chat. This
//! keeps foreign sessions out. It is no protection against code that runs as
//! the same user. An entry lasts as long as the claims do, one per chat.

use super::{Claim, Store, claim_directory_in, namespace_paths, session_key, sha256};
use crate::base::failure::Failure;
use crate::rules::local_only::{Operation, Profile, Route, check, refused};
use crate::system::platform::{self, Identity};
use crate::providers::Provider;
use crate::system::policy::{LocalOnly, Source};
use crate::system::process::{Stop, check_deadline};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use tokio::time::Instant;

#[cfg(test)]
tokio::task_local! {
    /// Set where a test lets the removal of an entry fail, and with `true`
    /// the writing of its marker too.
    pub(crate) static TEST_REMOVAL_FAILS: bool;
}
/// What is left in an entry that was taken back and could not be removed.
const RETRACTED: &[u8] = b"retracted";
/// A damaged or grown file is not read further.
const MAX_ENTRY_BYTES: u64 = 1024;
#[cfg(unix)]
const UNREMOVED: &str = "The record that lets local calls only resume this chat could not be removed.";
const UNTAKEN: &str = "The record that lets local calls only resume this chat could not be taken back.";
const UNWRITTEN: &str = "The record that lets local calls only resume this chat could not be written again.";

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Entry {
    provider: String,
    store: (u64, u64),
    workspace: (u64, u64),
    /// The hash of the workspace path.
    path: String,
    mode: String,
    id: String,
}

/// The persistent chat of one run in the mode, as it was found at admission.
#[derive(Clone)]
pub(crate) struct StartedChat {
    store: Store,
    workspace: PathBuf,
    identity: (u64, u64),
    mode: String,
    /// The chat this run resumes.
    resumed: Option<String>,
    /// Its entry is taken away while something rewrites the chat.
    suspended: bool,
    /// A suspended chat whose proof was contradicted gets no entry back.
    unvouched: bool,
}

impl StartedChat {
    /// Pin the account folder and the resolved `workspace` of a run.
    pub(crate) fn bind(
        store: Store,
        workspace: &Path,
        mode: &str,
        resumed: Option<String>,
    ) -> Result<Self, Failure> {
        // No plan sign-in works without its folder, so none is awaited or
        // created: the identity pinned here counts until the run ends.
        store.bind(true, false).map_err(|failure| match failure.code {
            "session_not_found" => refused("This run", "the account folder does not exist; sign in first"),
            _ => refused("This run", "the account folder cannot be used"),
        })?;
        let identity = Identity::of(workspace).map_err(|_| moved())?;
        Ok(Self {
            store,
            workspace: workspace.to_path_buf(),
            identity: (identity.0, identity.1),
            mode: mode.to_owned(),
            resumed,
            suspended: false,
            unvouched: false,
        })
    }

    pub(crate) fn store(&self) -> Store {
        self.store.clone()
    }

    /// The folders still are what admission saw, the claim folder can be used,
    /// and a resume still finds its entry with these values.
    pub(crate) fn confirm(&self) -> Result<(), Failure> {
        self.unchanged()?;
        self.store
            .claim_directory()
            .map_err(|_| refused("This run", "the claim folder cannot be used"))?;
        let Some(id) = &self.resumed else {
            return Ok(());
        };
        let (path, expected) = self.entry(id)?;
        let found = read(&path).map_err(|_| not_started_here())?;
        if found == RETRACTED {
            let _ = std::fs::remove_file(&path);
        }
        let found: Entry = serde_json::from_slice(&found).map_err(|_| not_started_here())?;
        if found == expected { Ok(()) } else { Err(not_started_here()) }
    }

    /// Keep the chat that a succeeded run started. A stop or the deadline that
    /// came first keeps nothing. The write is synchronous and no stop can
    /// arrive during it, so nothing is published after the caller gave up. A
    /// resume of a chat that could not be kept is refused, so a failure here
    /// does not take the answer away.
    pub(crate) fn keep_new(&self, id: Option<&str>, stop: &Stop, deadline: Instant) {
        let (None, Some(id)) = (&self.resumed, id) else {
            return;
        };
        let Ok(claim) = self.store.acquire(id, false, || Ok(())) else {
            return;
        };
        stop.with_reason(|reason| {
            if reason.is_none() && check_deadline(deadline).is_ok() {
                let _ = self.keep(&claim);
            }
        });
    }

    /// Take the entry of the resumed chat away before something rewrites it,
    /// as `compact()` does. It stays away if the core does not live to see the
    /// end. Nothing may run if the removal fails.
    pub(crate) fn suspend(&mut self, claim: &Claim) -> Result<(), Failure> {
        self.store.forget(claim)?;
        self.resumed = None;
        self.suspended = true;
        Ok(())
    }

    pub(crate) fn suspended(&self) -> bool {
        self.suspended
    }

    /// Write the entry of a suspended chat again, once every process of the run
    /// has ended. It says only that the chat began in the mode, and every
    /// resume proves itself again, so a stop, a timeout or a failed rewrite
    /// keeps the chat. A contradiction does not. A failed write is logged.
    pub(crate) fn restore(&self, claim: &Claim) -> Result<(), Failure> {
        if self.unvouched {
            return Ok(());
        }
        self.keep(claim).map_err(|_| left(UNWRITTEN))
    }

    /// A run that resumed this chat saw its proof contradicted: the mode vouches
    /// for it no longer. The run keeps its refusal if the entry stays.
    pub(crate) fn forget_contradicted(&mut self, claim: &Claim) -> Result<(), Failure> {
        // A suspended chat has no entry to remove. This keeps it from coming back.
        self.unvouched |= self.suspended;
        match self.resumed {
            Some(_) => self.store.forget(claim),
            None => Ok(()),
        }
    }

    /// Write the entry of the chat whose writer claim is held.
    fn keep(&self, claim: &Claim) -> Result<(), Failure> {
        self.unchanged()?;
        let (path, entry) = self.entry(&claim.id)?;
        let bytes = serde_json::to_vec(&entry).map_err(|_| not_started_here())?;
        replace(&path, &bytes).map_err(|_| not_started_here())
    }

    fn unchanged(&self) -> Result<(), Failure> {
        self.store.verify_launch_path().map_err(|_| moved())?;
        let same = platform::resolve(&self.workspace).is_ok_and(|path| path == self.workspace)
            && Identity::of(&self.workspace).is_ok_and(|now| (now.0, now.1) == self.identity);
        if same { Ok(()) } else { Err(moved()) }
    }

    /// Where the entry of `id` lies and what it has to say.
    fn entry(&self, id: &str) -> Result<(PathBuf, Entry), Failure> {
        let store = self.store.binding.get().ok_or_else(not_started_here)?;
        let provider = self.store.provider;
        let name = name(provider, &store.identity, id);
        let directory = self.store.claim_directory().map_err(|_| not_started_here())?;
        let entry = Entry {
            provider: provider.name().to_owned(),
            store: (store.identity.0, store.identity.1),
            workspace: self.identity,
            path: path_hash(&self.workspace),
            mode: self.mode.clone(),
            id: id.to_owned(),
        };
        Ok((directory.join(name), entry))
    }
}

impl Store {
    /// The entry of the chat whose writer claim is held: `None` without one,
    /// `Some(None)` where it is not a valid one of this workspace, and else the
    /// mode it records.
    pub(crate) fn recorded_mode(&self, claim: &Claim, workspace: &Path) -> Option<Option<String>> {
        let directory = self.claim_directory().ok()?;
        let bytes = match read(&directory.join(&claim.entry)) {
            // One that a removal emptied is none.
            Ok(bytes) if bytes == RETRACTED => return None,
            Ok(bytes) => bytes,
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::Unsupported) => {
                return None;
            }
            Err(_) => return Some(None),
        };
        let valid = || {
            let found: Entry = serde_json::from_slice(&bytes).ok()?;
            let identity = Identity::of(workspace).ok()?;
            let chat = self.chat((identity.0, identity.1), workspace, found.mode.clone());
            let (_, expected) = chat.entry(&claim.id).ok()?;
            (admitted(self.provider, &found.mode) && found == expected).then_some(found.mode)
        };
        Some(valid())
    }

    /// Write the entry again, as a delete that changed nothing does.
    pub(crate) fn keep_entry(&self, claim: &Claim, workspace: &Path, mode: &str) -> Result<(), Failure> {
        let identity = Identity::of(workspace).map_err(|_| moved())?;
        self.chat((identity.0, identity.1), workspace, mode.to_owned()).keep(claim)
    }

    fn chat(&self, identity: (u64, u64), workspace: &Path, mode: String) -> StartedChat {
        StartedChat {
            store: self.clone(),
            workspace: workspace.to_path_buf(),
            identity,
            mode,
            resumed: None,
            suspended: false,
            unvouched: false,
        }
    }

    /// Remove the entry of the chat whose writer claim is held. Where there is
    /// none, nothing is written.
    #[cfg(unix)]
    pub(crate) fn forget(&self, claim: &Claim) -> Result<(), Failure> {
        // Without the folder the entry can be neither removed nor emptied.
        let directory = self.claim_directory().map_err(|_| left(UNTAKEN))?;
        let path = directory.join(&claim.entry);
        match remove(&path) {
            Ok(()) => Ok(()),
            // Only a verifiably missing entry is as good as a removed one.
            Err(_) => match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                _ => {
                    // An emptied entry resumes nothing, and the next start of
                    // the chat tries the removal again.
                    Err(left(if retract(&path).is_ok() { UNREMOVED } else { UNTAKEN }))
                }
            },
        }
    }

    // Windows keeps no entries.
    #[cfg(not(unix))]
    pub(crate) fn forget(&self, _: &Claim) -> Result<(), Failure> {
        Ok(())
    }

    /// The verified directory of the claims of this store's account.
    pub(super) fn claim_directory(&self) -> io::Result<PathBuf> {
        #[cfg(test)]
        if let Some(base) = &self.test_namespace {
            return claim_directory_in(base.clone(), base);
        }
        let (anchor, base) = namespace_paths().ok_or(io::ErrorKind::PermissionDenied)?;
        claim_directory_in(anchor, &base)
    }
}

/// What went wrong with an entry, told in the log and where it fails a run.
fn left(text: &'static str) -> Failure {
    eprintln!("{text}");
    Failure::new("core_error", text)
}

/// How a record names a workspace path.
/// Whether a run of the mode can have kept a chat under the permissions `mode`.
pub(super) fn admitted(provider: Provider, mode: &str) -> bool {
    let route = Route { profile: Profile::parse(mode), ..Route::default() };
    check(LocalOnly::On(Source::Client), provider, Operation::Run(route)).is_ok()
}

pub(super) fn path_hash(path: &Path) -> String {
    sha256::hex(path.as_os_str().as_encoded_bytes().to_vec())
}

pub(super) fn name(provider: Provider, store: &Identity, id: &str) -> String {
    format!("{}.entry", session_key(provider, store, id))
}

fn not_started_here() -> Failure {
    refused(
        "Resuming this chat",
        "the mode did not start it with this account folder, workspace and permissions",
    )
}

fn moved() -> Failure {
    refused("This run", "its account folder or workspace changed after it was checked")
}

/// Put `bytes` at `path` whole or not at all. The writer claim keeps one writer
/// per entry, so a leftover of a stopped writer is removed.
#[cfg(unix)]
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("entry-new");
    match std::fs::remove_file(&temporary) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let written = write_private(&temporary, bytes).and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Create `path` and check it as its reader will, so that a mask or an
/// inherited access list publishes nothing.
#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    verify_private(&file)
}

/// A file that only this account can have written.
#[cfg(unix)]
fn verify_private(file: &std::fs::File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    let private = info.uid() == super::Namespace::new()?.0 && info.mode() & 0o777 == 0o600;
    if !info.is_file() || !private {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(target_os = "macos")]
    super::unix::darwin_acl::check_file(file)?;
    Ok(())
}

/// Read an entry that only this account can have written.
#[cfg(unix)]
fn read(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    verify_private(&file)?;
    let mut bytes = Vec::new();
    file.take(MAX_ENTRY_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ENTRY_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

#[cfg(unix)]
fn remove(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if TEST_REMOVAL_FAILS.try_with(|_| ()).is_ok() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    std::fs::remove_file(path)
}

/// Overwrite an entry that could not be removed, without following a link.
#[cfg(unix)]
fn retract(path: &Path) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(test)]
    if TEST_REMOVAL_FAILS.try_with(|marker_too| *marker_too).unwrap_or(false) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    file.write_all(RETRACTED)?;
    file.sync_all()
}

// Windows has no "local calls only" yet.
#[cfg(not(unix))]
fn replace(_: &Path, _: &[u8]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(unix))]
fn read(_: &Path) -> io::Result<Vec<u8>> {
    let _ = MAX_ENTRY_BYTES;
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, unix))]
mod tests;
