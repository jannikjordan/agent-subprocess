//! What "local calls only" keeps about a chat it started, next to the writer
//! claims: the provider, the account folder, the workspace, the permissions
//! and the native ID, never any content. The mode resumes no other chat. This
//! keeps foreign sessions out. It is no protection against code that runs as
//! the same user. An entry lasts as long as the claims do, one per chat.

use super::{Claim, Store, claim_directory_in, namespace_paths, session_key, sha256};
use crate::base::failure::Failure;
use crate::rules::local_only::refused;
use crate::system::platform::{self, Identity};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// A damaged or grown file is not read further.
const MAX_ENTRY_BYTES: u64 = 1024;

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
}

impl StartedChat {
    /// Pin the account folder and the resolved `workspace` of a run.
    pub(crate) fn bind(
        store: Store,
        workspace: &Path,
        mode: &str,
        resumed: Option<String>,
    ) -> Result<Self, Failure> {
        // A first run can precede its account folder. A resume cannot.
        store.bind(resumed.is_some(), resumed.is_none())?;
        let identity = Identity::of(workspace).map_err(|_| moved())?;
        Ok(Self {
            store,
            workspace: workspace.to_path_buf(),
            identity: (identity.0, identity.1),
            mode: mode.to_owned(),
            resumed,
        })
    }

    pub(crate) fn is_resume(&self) -> bool {
        self.resumed.is_some()
    }

    pub(crate) fn store(&self) -> Store {
        self.store.clone()
    }

    /// The folders still are what admission saw, and a resume still finds its
    /// entry with these values.
    pub(crate) fn confirm(&self) -> Result<(), Failure> {
        self.unchanged()?;
        let Some(id) = &self.resumed else {
            return Ok(());
        };
        let (path, expected) = self.entry(id)?;
        let found = read(&path).map_err(|_| not_started_here())?;
        let found: Entry = serde_json::from_slice(&found).map_err(|_| not_started_here())?;
        if found == expected { Ok(()) } else { Err(not_started_here()) }
    }

    /// Write the entry of the chat whose writer claim is held.
    pub(crate) fn keep(&self, claim: &Claim) -> Result<(), Failure> {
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
        self.store.bind(false, false)?;
        let store = self.store.binding.get().ok_or_else(not_started_here)?;
        let provider = self.store.provider;
        let name = format!("{}.entry", session_key(provider, &store.identity, id));
        let directory = self.store.claim_directory().map_err(|_| not_started_here())?;
        let entry = Entry {
            provider: provider.name().to_owned(),
            store: (store.identity.0, store.identity.1),
            workspace: self.identity,
            path: sha256::hex(self.workspace.as_os_str().as_encoded_bytes().to_vec()),
            mode: self.mode.clone(),
            id: id.to_owned(),
        };
        Ok((directory.join(name), entry))
    }
}

impl Store {
    /// The verified directory of the claims of this store's account.
    fn claim_directory(&self) -> io::Result<PathBuf> {
        #[cfg(test)]
        if let Some(base) = &self.test_namespace {
            return claim_directory_in(base.clone(), base);
        }
        let (anchor, base) = namespace_paths().ok_or(io::ErrorKind::PermissionDenied)?;
        claim_directory_in(anchor, &base)
    }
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
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let temporary = path.with_extension("entry-new");
    match std::fs::remove_file(&temporary) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)
}

/// Read an entry that only this account can have written.
#[cfg(unix)]
fn read(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let info = file.metadata()?;
    let private = info.uid() == super::Namespace::new()?.0 && info.mode() & 0o777 == 0o600;
    if !info.is_file() || !private || info.len() > MAX_ENTRY_BYTES {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(target_os = "macos")]
    super::unix::darwin_acl::check_file(&file)?;
    let mut bytes = Vec::new();
    file.take(MAX_ENTRY_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes)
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
