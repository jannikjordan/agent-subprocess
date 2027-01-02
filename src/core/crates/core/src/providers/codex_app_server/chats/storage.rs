//! Where Codex keeps chats below one account folder, checked before a chat is
//! changed and searched to prove that one is gone. Only `sessions` and
//! `archived_sessions` themselves may be links, as shared accounts have them.

use crate::base::failure::Failure;
use crate::system::platform::{self, Identity, schema_file::verify_trusted_folder};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

const ACTIVE: &str = "sessions";
const ARCHIVED: &str = "archived_sessions";
/// Deeper than Codex's year, month and day folders.
const DEPTH: usize = 8;
const UNTRUSTED: &str = "The session folders or databases of the Codex account folder are not ones the library can vouch for: each must be a plain file or folder that no other account can write, and a link is taken only at sessions and archived_sessions themselves. Nothing was changed.";

/// One folder of chats: its name in the account folder and where it resolves.
struct Root {
    named: PathBuf,
    resolved: PathBuf,
    /// None where the folder did not exist yet.
    identity: Option<(u64, u64)>,
}

pub(super) struct Folders {
    active: Root,
    archived: Root,
}

pub(super) fn untrusted() -> Failure {
    Failure::unsupported(UNTRUSTED)
}

impl Folders {
    /// Check the chat folders and databases of the resolved account folder.
    pub(super) fn check(home: &Path, databases: Option<&Path>) -> Result<Self, Failure> {
        let folders = Self {
            active: root(home, ACTIVE).map_err(|_| untrusted())?,
            archived: root(home, ARCHIVED).map_err(|_| untrusted())?,
        };
        for folder in std::iter::once(home).chain(databases) {
            databases_inside(folder, home).map_err(|_| untrusted())?;
        }
        // A link further down would hide files from the proof.
        folders.matching(&[])?;
        Ok(folders)
    }

    /// Whether `path`, as Codex reports it, is a file of the archive (`true`)
    /// or of the active chats; anything else is refused.
    pub(super) fn archived(&self, path: &Path) -> Result<bool, Failure> {
        for (root, archived) in [(&self.active, false), (&self.archived, true)] {
            let below = path.strip_prefix(&root.named).or_else(|_| path.strip_prefix(&root.resolved));
            let plain = below.ok().filter(|below| {
                below.components().all(|part| matches!(part, std::path::Component::Normal(_)))
            });
            if let Some(below) = plain {
                let expected = root.resolved.join(below);
                let found = platform::canonical_lenient(path);
                return if found == platform::canonical_lenient(&expected) && found.starts_with(&root.resolved) {
                    Ok(archived)
                } else {
                    Err(untrusted())
                };
            }
        }
        Err(untrusted())
    }

    /// The IDs of `ids` that a file name in either folder still carries.
    pub(super) fn matching(&self, ids: &[String]) -> Result<Vec<String>, Failure> {
        let mut found = HashSet::new();
        for root in [&self.active, &self.archived] {
            let now = Identity::of(&root.resolved).ok().map(|identity| (identity.0, identity.1));
            if root.identity.is_some() && now != root.identity {
                return Err(untrusted());
            }
            if now.is_some() {
                search(&root.resolved, ids, &mut found, DEPTH).map_err(|_| untrusted())?;
            }
        }
        Ok(ids.iter().filter(|id| found.contains(*id)).cloned().collect())
    }
}

fn root(home: &Path, name: &str) -> io::Result<Root> {
    let named = home.join(name);
    match std::fs::symlink_metadata(&named) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(Root { resolved: named.clone(), named, identity: None })
        }
        Err(error) => Err(error),
        Ok(_) => {
            let resolved = platform::resolve(&named)?;
            verify_trusted_folder(&resolved)?;
            let identity = Identity::of(&resolved)?;
            Ok(Root { named, resolved, identity: Some((identity.0, identity.1)) })
        }
    }
}

/// A database that is a link has to stay inside the account folder.
fn databases_inside(folder: &Path, home: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let database = entry.file_name().to_string_lossy().contains(".sqlite");
        if database && entry.file_type()?.is_symlink() && !platform::resolve(&entry.path())?.starts_with(home) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

fn search(folder: &Path, ids: &[String], found: &mut HashSet<String>, depth: usize) -> io::Result<()> {
    if depth == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        found.extend(ids.iter().filter(|id| name.contains(id.as_str())).cloned());
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            search(&path, ids, found, depth - 1)?;
        } else if kind.is_symlink() && std::fs::metadata(&path).is_ok_and(|target| target.is_dir()) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}
