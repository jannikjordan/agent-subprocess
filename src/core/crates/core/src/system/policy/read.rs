//! The host's policy file. It is read through held descriptors from `/`
//! without following a link, and every component must be owned by root,
//! closed to writes of others and on a local filesystem that private files
//! also accept. The file is looked at before it is opened. Anything that
//! cannot be verified is an error.

use crate::system::platform::schema_file::{
    look_entry, open_entry, open_search_root, verify_policy_mount,
};
use serde::Deserialize;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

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

/// What this host's file says. None: there is no file.
pub(super) fn host() -> io::Result<Option<bool>> {
    #[cfg(test)]
    if let Ok(root) = TEST_ROOT.try_with(Clone::clone) {
        // SAFETY: getuid takes no arguments.
        let owner = unsafe { libc::getuid() };
        return read_at(open_search_root(&root)?, COMPONENTS, owner);
    }
    read_at(open_search_root(Path::new("/"))?, COMPONENTS, ROOT_UID)
}

/// As [`host`], below a held `root` whose components `owner` must own. Only
/// tests pass anything but `/` and root.
pub(super) fn read_at(root: File, components: &[&str], owner: u32) -> io::Result<Option<bool>> {
    read_looked(root, components, owner, || {})
}

/// [`read_at`], with `looked` run between the look at the file and its opening.
fn read_looked(
    root: File,
    components: &[&str],
    owner: u32,
    looked: impl FnOnce(),
) -> io::Result<Option<bool>> {
    verify(&root, owner, true)?;
    let (name, folders) = components.split_last().ok_or_else(invalid)?;
    let mut folder = root;
    for component in folders {
        // Absent only inside a folder that was just verified.
        let Some(next) = present(open_entry(&folder, OsStr::new(component), true))? else {
            return Ok(None);
        };
        verify(&next, owner, true)?;
        folder = next;
    }
    let name = OsStr::new(name);
    let Some(seen) = present(look_entry(&folder, name))? else {
        return Ok(None);
    };
    let identity = file_identity(&seen, owner)?;
    looked();
    // Gone or different since the look: neither is "no policy".
    let file = open_entry(&folder, name, false)?;
    verify(&file, owner, false)?;
    let opened = file.metadata()?;
    if (opened.dev(), opened.ino()) != identity {
        return Err(invalid());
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

fn verify(file: &File, owner: u32, directory: bool) -> io::Result<()> {
    let info = file.metadata()?;
    let kind = if directory { info.is_dir() } else { info.is_file() };
    // On Linux the group bits include the POSIX ACL mask, so they bound every
    // named grant. macOS ACLs are read separately.
    if !kind || info.uid() != owner || info.mode() & 0o022 != 0 {
        return Err(invalid());
    }
    verify_policy_mount(file)?;
    #[cfg(target_os = "macos")]
    crate::system::claims::check_schema_acl(file)?;
    Ok(())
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
