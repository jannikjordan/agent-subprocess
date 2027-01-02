//! Where Claude Code keeps what carries a chat's ID: the one table of these
//! names, and what is there of one chat, checked by the rules of the Codex chats.

use crate::base::failure::Failure;
use crate::chats::roots::{self, Root, Unread};
use crate::system::platform::{Identity, schema_file};
use std::fs::FileType;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The folders of the account folder; each may be a link.
const ROOTS: [&str; 3] = ["projects", "file-history", "session-env"];
/// Below a project folder: `<id>.jsonl` is the transcript, `<id>/` what belongs
/// to it, and a CLI that rewrote a chat leaves copies under the other names.
pub(super) const TRANSCRIPT: &str = ".jsonl";
const SUPERSEDED_FILE: &str = ".jsonl.superseded-";
const SUPERSEDED_FOLDER: &str = ".superseded-";
/// Deeper than anything Claude Code keeps for a chat.
const DEPTH: usize = 16;

const UNTRUSTED: &str = "The folders or files of this chat in the Claude Code account folder are not ones the library can vouch for: each must be a plain file or folder of this account that no other account can write, and a link is taken only at projects, file-history and session-env themselves. Where group write is the cause, take it away from these folders.";
const TWICE: &str = "More than one project folder holds this chat, so it is not changed.";

pub(super) fn untrusted() -> Failure {
    Failure::unsupported(UNTRUSTED)
}

pub(super) fn refused<E>(_: E) -> Failure {
    untrusted()
}

/// What `path` is, its last link not followed; `None` where nothing is there.
pub(super) fn kind(path: &Path) -> Result<Option<FileType>, Failure> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        found => found.map(|found| Some(found.file_type())).map_err(refused),
    }
}

/// One file or folder of the chat, below one of the folders of chats.
pub(super) struct Entry {
    root: PathBuf,
    relative: PathBuf,
    directory: bool,
}

impl Entry {
    fn path(&self) -> PathBuf {
        self.root.join(&self.relative)
    }

    /// A plain file or folder of this account that no other account can write.
    fn verify(&self) -> Result<(), Failure> {
        let verified = match self.directory {
            true => schema_file::verify_owned(&self.path(), Path::new(""), true),
            false => schema_file::verify_owned(&self.root, &self.relative, true),
        };
        verified.map_err(refused)
    }

    /// Remove it, a folder only when it is empty; it is checked once more.
    pub(super) fn remove(&self) -> Result<(), Failure> {
        self.verify()?;
        let removed = match self.directory {
            true => std::fs::remove_dir(self.path()),
            false => std::fs::remove_file(self.path()),
        };
        removed.map_err(refused)
    }
}

/// The bound account folder and its folders of chats.
pub(super) struct Account {
    pub(super) home: PathBuf,
    roots: [Option<Root>; 3],
}

fn look_root(home: &Path, name: &str) -> Result<Option<Root>, Failure> {
    roots::look(home, name).map_err(|unread| match unread {
        Unread::Unknown => Failure::new("provider_error", "The account folder could not be read."),
        Unread::Untrusted => untrusted(),
    })
}

impl Account {
    pub(super) fn open(home: &Path) -> Result<Self, Failure> {
        roots::own_folder(home).map_err(refused)?;
        let mut found = [None, None, None];
        for (name, root) in ROOTS.iter().zip(&mut found) {
            *root = look_root(home, name)?;
        }
        Ok(Self { home: home.to_owned(), roots: found })
    }

    /// The folders and their links are still the checked ones.
    pub(super) fn unchanged(&self) -> Result<(), Failure> {
        for (name, known) in ROOTS.iter().zip(&self.roots) {
            if look_root(&self.home, name)? != *known {
                return Err(untrusted());
            }
        }
        Ok(())
    }

    /// The one project folder that holds anything of the chat `id`. `recorded`
    /// is the folder of an unfinished delete, also when nothing is left in it.
    pub(super) fn find(
        &self,
        id: &str,
        recorded: Option<&str>,
        due: &super::Due,
    ) -> Result<Option<Found>, Failure> {
        let Some(projects) = &self.roots[0] else {
            return Ok(None);
        };
        let mut holding = Vec::new();
        for entry in std::fs::read_dir(&projects.resolved).map_err(refused)? {
            due()?;
            let entry = entry.map_err(refused)?;
            if holds(&entry.path(), id)? {
                holding.push(entry.file_name().into_string().map_err(refused)?);
            }
        }
        let folder = match (holding.as_slice(), recorded) {
            ([], None) => return Ok(None),
            ([], Some(recorded)) => recorded.to_owned(),
            ([one], recorded) if recorded.is_none_or(|recorded| recorded == one.as_str()) => one.clone(),
            _ => return Err(Failure::unsupported(TWICE)),
        };
        Ok(Some(Found { project: projects.resolved.join(&folder), folder }))
    }
}

/// Whether `name` is one of the names of the chat `id` in a project folder.
fn is_of(name: &str, id: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.strip_prefix(&id.to_ascii_lowercase()).is_some_and(|rest| {
        rest.is_empty()
            || rest == TRANSCRIPT
            || rest.starts_with(SUPERSEDED_FILE)
            || rest.starts_with(SUPERSEDED_FOLDER)
    })
}

/// Whether the project entry at `path` holds something of the chat.
fn holds(path: &Path, id: &str) -> Result<bool, Failure> {
    let Some(found) = kind(path)? else {
        return Ok(false);
    };
    if found.is_file() {
        return Ok(false);
    }
    if found.is_dir()
        && let Ok(names) = names(path)
    {
        return Ok(names.iter().any(|name| is_of(name, id)));
    }
    // A link or a folder of others is never entered; it only must not hold the chat.
    let absent = |name: String| match std::fs::symlink_metadata(path.join(name)) {
        Err(error) => matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory),
        Ok(_) => false,
    };
    match absent(format!("{id}{TRANSCRIPT}")) && absent(id.to_owned()) {
        true => Ok(false),
        false => Err(untrusted()),
    }
}

/// The names in a folder; one that is no Unicode is none of a chat.
fn names(folder: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        names.extend(entry?.file_name().into_string().ok());
    }
    names.sort();
    Ok(names)
}

/// A chat's project folder, which an unfinished delete may have emptied.
pub(super) struct Found {
    pub(super) folder: String,
    pub(super) project: PathBuf,
}

/// What tells that a transcript is unchanged.
#[derive(PartialEq)]
pub(super) struct Stamp {
    identity: (u64, u64),
    bytes: u64,
    changed: SystemTime,
}

/// What a delete removes, in its order, and what its record names.
pub(super) struct Listed {
    pub(super) entries: Vec<Entry>,
    /// Each place of the chat with the identity of what is there.
    pub(super) places: Vec<(String, String)>,
}

impl Found {
    /// The checked transcript, where it is still there.
    pub(super) fn transcript(&self, id: &str) -> Result<Option<PathBuf>, Failure> {
        let path = self.project.join(format!("{id}{TRANSCRIPT}"));
        if kind(&path)?.is_none() {
            return Ok(None);
        }
        let root = self.project.clone();
        Entry { root, relative: format!("{id}{TRANSCRIPT}").into(), directory: false }.verify()?;
        Ok(Some(path))
    }

    pub(super) fn stamp(&self, id: &str) -> Result<Option<Stamp>, Failure> {
        let Some(path) = self.transcript(id)? else {
            return Ok(None);
        };
        let info = std::fs::metadata(&path).map_err(refused)?;
        let identity = Identity::of_file(&path).map_err(refused)?;
        let changed = info.modified().map_err(refused)?;
        Ok(Some(Stamp { identity: (identity.0, identity.1), bytes: info.len(), changed }))
    }

    /// Where something of the chat is, by the folder of chats it is below. The
    /// transcript comes last, so that a stopped delete can be repeated.
    fn places(&self, account: &Account, id: &str) -> Result<Vec<(usize, PathBuf, PathBuf)>, Failure> {
        let mut places = Vec::new();
        let mut last = None;
        if let (Some(projects), Some(_)) = (&account.roots[0], kind(&self.project)?) {
            let project = schema_file::verify_owned(&self.project, Path::new(""), true);
            project.map_err(refused)?;
            for name in names(&self.project).map_err(refused)?.into_iter().filter(|name| is_of(name, id)) {
                let relative = Path::new(&self.folder).join(&name);
                let place = (0, projects.resolved.clone(), relative);
                match name.eq_ignore_ascii_case(&format!("{id}{TRANSCRIPT}")) {
                    true => last = Some(place),
                    false => places.push(place),
                }
            }
        }
        for (index, root) in account.roots.iter().enumerate().skip(1) {
            if let Some(root) = root
                && kind(&root.resolved.join(id))?.is_some()
            {
                places.push((index, root.resolved.clone(), id.into()));
            }
        }
        places.extend(last);
        Ok(places)
    }

    /// Check all of the chat, each file and folder below it included.
    pub(super) fn list(&self, account: &Account, id: &str, due: &super::Due) -> Result<Listed, Failure> {
        let mut listed = Listed { entries: Vec::new(), places: Vec::new() };
        for (index, root, relative) in self.places(account, id)? {
            let path = root.join(&relative);
            walk(&root, &relative, DEPTH, due, &mut listed.entries)?;
            let identity = match listed.entries.last() {
                Some(entry) if entry.directory => Identity::of(&path),
                _ => Identity::of_file(&path),
            }
            .map_err(refused)?;
            let name = relative.file_name().unwrap_or_default().to_string_lossy();
            let place = format!("{}/{name}", ROOTS[index]);
            listed.places.push((place, format!("{:x}-{:x}", identity.0, identity.1)));
        }
        Ok(listed)
    }
}

/// Check `relative` and everything below it, and list what a folder holds
/// before the folder.
fn walk(
    root: &Path,
    relative: &Path,
    depth: usize,
    due: &super::Due,
    entries: &mut Vec<Entry>,
) -> Result<(), Failure> {
    due()?;
    let path = root.join(relative);
    let directory = kind(&path)?.ok_or_else(untrusted)?.is_dir();
    let entry = Entry { root: root.to_owned(), relative: relative.to_owned(), directory };
    // A link is neither a plain folder nor a plain file.
    entry.verify()?;
    if directory {
        if depth == 0 {
            return Err(untrusted());
        }
        for child in std::fs::read_dir(&path).map_err(refused)? {
            let child = relative.join(child.map_err(refused)?.file_name());
            walk(root, &child, depth - 1, due, entries)?;
        }
    }
    entries.push(entry);
    Ok(())
}
