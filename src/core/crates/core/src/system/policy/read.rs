//! The host's policy file. It is read through held descriptors from `/`
//! without following a link, and every component must be owned by root and
//! closed to writes of others. The file is looked at before it is opened.
//! Anything that cannot be verified is an error, with one exception: a host
//! that has no policy folder and an application that asks for nothing stay as
//! they were. The filesystem counts only where there is a file or the
//! application asks for the mode.

use crate::system::platform::schema_file::{
    look_entry, open_entry, open_search_root, policy_mount_accepted,
};
use serde::Deserialize;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The components below `/`. macOS keeps `/etc` as a link to `/private/etc`.
const COMPONENTS: &[&str] = if cfg!(target_os = "macos") {
    &["private", "etc", "agent-subprocess", "policy.toml"]
} else {
    &["etc", "agent-subprocess", "policy.toml"]
};
/// Far above any use of one boolean, comments included.
const LIMIT: u64 = 4096;
const ROOT_UID: u32 = 0;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    local_only: bool,
}

#[cfg(test)]
tokio::task_local! {
    /// A folder of this user that stands in for `/` while the real dispatcher runs.
    pub(crate) static TEST_ROOT: std::path::PathBuf;
}

/// What this host's file says. None: there is no file. `wished` says that the
/// application asks for the mode.
pub(super) fn host(wished: bool) -> io::Result<Option<bool>> {
    #[cfg(test)]
    if let Ok(root) = TEST_ROOT.try_with(Clone::clone) {
        // SAFETY: getuid takes no arguments.
        let owner = unsafe { libc::getuid() };
        return read_host(&root, COMPONENTS, Walk::new(owner, wished));
    }
    read_host(Path::new("/"), COMPONENTS, Walk::new(ROOT_UID, wished))
}

/// [`read_at`] below the folder `root`. A failed walk means "no policy" where
/// nothing asks for the mode and the policy folder verifiably does not exist,
/// whatever the folders above it look like.
fn read_host(root: &Path, components: &[&str], walk: Walk) -> io::Result<Option<bool>> {
    match open_search_root(root).and_then(|held| read_at(held, components, walk)) {
        Err(_) if !walk.wished && no_folder(root, components) => Ok(None),
        other => other,
    }
}

/// One plain look at the policy folder. Only "not found" says it is missing.
fn no_folder(root: &Path, components: &[&str]) -> bool {
    let folders = components.len().saturating_sub(1);
    let folder = root.join(components[..folders].iter().collect::<PathBuf>());
    matches!(std::fs::symlink_metadata(folder), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

/// Whether `error` says that the filesystem is why the policy cannot be used.
pub(super) fn filesystem_rejected(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<RejectedFilesystem>())
}

#[derive(Debug)]
struct RejectedFilesystem;

impl std::fmt::Display for RejectedFilesystem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The filesystem of the policy location is not accepted.")
    }
}

impl std::error::Error for RejectedFilesystem {}

fn rejected() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, RejectedFilesystem)
}

/// What one walk demands. Only tests pass anything but root and the real
/// filesystem rule.
#[derive(Clone, Copy)]
pub(super) struct Walk {
    pub(super) owner: u32,
    pub(super) wished: bool,
    pub(super) filesystem: fn(&File) -> io::Result<bool>,
}

impl Walk {
    pub(super) fn new(owner: u32, wished: bool) -> Self {
        Self { owner, wished, filesystem: policy_mount_accepted }
    }

    /// Check one component. False: only its filesystem is not accepted.
    fn verify(&self, file: &File, directory: bool) -> io::Result<bool> {
        let info = file.metadata()?;
        let kind = if directory { info.is_dir() } else { info.is_file() };
        // On Linux the group bits include the POSIX ACL mask, so they bound
        // every named grant. macOS ACLs are read separately.
        if !kind || info.uid() != self.owner || info.mode() & 0o022 != 0 {
            return Err(invalid());
        }
        #[cfg(target_os = "macos")]
        crate::system::claims::check_schema_acl(file)?;
        (self.filesystem)(file)
    }

    /// There is no file. That is "no policy", unless the application asks for
    /// the mode where the filesystem cannot vouch for the absence.
    fn absent(&self, accepted: bool) -> io::Result<Option<bool>> {
        if accepted || !self.wished { Ok(None) } else { Err(rejected()) }
    }
}

/// As [`host`], below a held `root`.
pub(super) fn read_at(root: File, components: &[&str], walk: Walk) -> io::Result<Option<bool>> {
    read_looked(root, components, walk, || {})
}

/// [`read_at`], with `looked` run between the look at the file and its opening.
fn read_looked(
    root: File,
    components: &[&str],
    walk: Walk,
    looked: impl FnOnce(),
) -> io::Result<Option<bool>> {
    let mut accepted = walk.verify(&root, true)?;
    let (name, folders) = components.split_last().ok_or_else(invalid)?;
    let mut folder = root;
    for component in folders {
        // Absent only inside a folder that was just verified.
        let Some(next) = present(open_entry(&folder, OsStr::new(component), true))? else {
            return walk.absent(accepted);
        };
        accepted &= walk.verify(&next, true)?;
        folder = next;
    }
    let name = OsStr::new(name);
    let Some(seen) = present(look_entry(&folder, name))? else {
        return walk.absent(accepted);
    };
    let identity = file_identity(&seen, walk.owner)?;
    looked();
    // Gone or different since the look: neither is "no policy".
    let file = open_entry(&folder, name, false)?;
    accepted &= walk.verify(&file, false)?;
    let opened = file.metadata()?;
    if (opened.dev(), opened.ino()) != identity {
        return Err(invalid());
    }
    if !accepted {
        return Err(rejected());
    }
    parse(file).map(Some)
}

/// The identity of an entry that is one plain file of `owner` with one name.
/// Anything else is refused before it is opened.
fn file_identity(seen: &libc::stat, owner: u32) -> io::Result<(u64, u64)> {
    let plain = seen.st_mode & libc::S_IFMT == libc::S_IFREG;
    if !plain || seen.st_nlink != 1 || seen.st_uid != owner {
        return Err(invalid());
    }
    // As `MetadataExt` widens them.
    Ok((seen.st_dev as u64, seen.st_ino as u64))
}

fn present<T>(opened: io::Result<T>) -> io::Result<Option<T>> {
    match opened {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}

fn parse(file: File) -> io::Result<bool> {
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(invalid());
    }
    let policy: Policy = toml::from_str(&text).map_err(|_| invalid())?;
    Ok(policy.local_only)
}

fn invalid() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

#[cfg(test)]
mod tests;
