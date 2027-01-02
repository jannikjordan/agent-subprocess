//! Where Codex keeps chats below one account folder, checked before each change
//! and searched to prove that a chat is gone. Only `sessions` and
//! `archived_sessions` themselves may be links, as shared accounts have them.

use super::server::open_outcome;
use crate::base::failure::{Failure, Result as Outcome};
use crate::system::platform::{self, Identity, schema_file};
use crate::system::process::{Stop, check_deadline};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use tokio::time::Instant;

const NAMES: [&str; 2] = ["sessions", "archived_sessions"];
/// Deeper than Codex's year, month and day folders.
const DEPTH: usize = 8;
const UNTRUSTED: &str = "The session folders, chat files or databases of the Codex account folder are not ones the library can vouch for: each must be a plain file or folder of this account that no other account can write, and a link is taken only at sessions and archived_sessions themselves. Where group write is the cause, take it away from these folders.";

/// One folder of chats as it was found.
#[derive(PartialEq)]
struct Root {
    /// Where the name points, where it is a link.
    link: Option<PathBuf>,
    resolved: PathBuf,
    identity: (u64, u64),
}

pub(super) struct Folders<'a> {
    home: PathBuf,
    /// The database folder as configured, and where it pointed.
    databases: (PathBuf, PathBuf),
    /// None where the folder does not exist.
    roots: [Option<Root>; 2],
    until: (&'a Stop, Instant),
}

pub(super) fn untrusted() -> Failure {
    Failure::unsupported(UNTRUSTED)
}

impl<'a> Folders<'a> {
    /// Check the chat folders of the resolved account folder and the databases.
    pub(super) fn check(home: &Path, databases: Option<PathBuf>, until: (&'a Stop, Instant)) -> Outcome<Self> {
        let databases = databases.unwrap_or_else(|| home.to_owned());
        let resolved = platform::resolve(&databases).map_err(|_| untrusted())?;
        let databases = (databases, resolved);
        let roots = [look(home, NAMES[0])?, look(home, NAMES[1])?];
        let folders = Self { home: home.to_owned(), databases, roots, until };
        folders.check_databases()?;
        // A link further down would hide files from the proof.
        folders.matching(&[], false)?;
        Ok(folders)
    }

    /// Whether the call was stopped or its time is over.
    pub(super) fn due(&self) -> Result<(), Failure> {
        if self.until.0.is_set() {
            return Err(Failure::cancelled());
        }
        check_deadline(self.until.1)
    }

    /// The folders and their links are still the checked ones. Codex may have
    /// created a missing folder since, as a plain one.
    pub(super) fn recheck(&mut self) -> Result<(), Failure> {
        for (name, known) in NAMES.iter().zip(&mut self.roots) {
            let now = look(&self.home, name)?;
            match (&*known, now) {
                (None, Some(now)) if now.link.is_none() => *known = Some(now),
                (known, now) if *known == now => {}
                _ => return Err(untrusted()),
            }
        }
        self.check_databases()
    }

    /// The account folder, the database folder and every database in it are own
    /// and unshared, and the configured path still points to that folder.
    fn check_databases(&self) -> Result<(), Failure> {
        let (configured, folder) = &self.databases;
        let same = platform::resolve(configured).is_ok_and(|now| now == *folder);
        // A database folder lies in the account folder.
        let mut inside = folder.ancestors().take_while(|above| above.starts_with(&self.home) && *above != self.home);
        let own = inside.all(|below| schema_file::verify_owned(below, Path::new(""), true).is_ok());
        if !same || !own || own_folder(&self.home).is_err() {
            return Err(untrusted());
        }
        let entries = std::fs::read_dir(folder).map_err(|_| open_outcome())?;
        for entry in entries {
            self.due()?;
            let name = entry.map_err(|_| open_outcome())?.file_name();
            if name.to_string_lossy().contains(".sqlite") {
                schema_file::verify_owned(folder, Path::new(&name), true).map_err(|_| untrusted())?;
            }
        }
        Ok(())
    }

    /// Whether the chat `id` lies at `path`, as Codex reports it, in the archive
    /// (`true`) or among the active chats: its own file there, and nothing else.
    /// `None` where that file verifiably no longer exists, as Codex's database
    /// can still name it.
    pub(super) fn archived(&self, path: &Path, id: &str) -> Result<Option<bool>, Failure> {
        let path = platform::simplify(path.to_owned());
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        let name = name.strip_suffix(".zst").unwrap_or(name);
        let chat = name.strip_prefix("rollout-").and_then(|name| name.strip_suffix(".jsonl"));
        if chat.is_none_or(|chat| !chat.ends_with(&format!("-{id}"))) {
            return Err(untrusted());
        }
        for ((name, root), archived) in NAMES.iter().zip(&self.roots).zip([false, true]) {
            let named = self.home.join(name);
            let resolved = root.as_ref().map_or(named.as_path(), |root| &root.resolved);
            let Ok(below) = path.strip_prefix(&named).or_else(|_| path.strip_prefix(resolved)) else {
                continue;
            };
            return match schema_file::verify_owned(resolved, below, true) {
                Ok(()) => Ok(root.is_some().then_some(archived)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(_) => Err(untrusted()),
            };
        }
        Err(untrusted())
    }

    /// The IDs of `ids` that a file name still carries, in either folder or only
    /// among the active chats.
    pub(super) fn matching(&self, ids: &[String], active_only: bool) -> Result<Vec<String>, Failure> {
        let mut found = HashSet::new();
        let searched = if active_only { 1 } else { 2 };
        for (name, known) in NAMES.iter().zip(&self.roots).take(searched) {
            let now = look(&self.home, name)?;
            if known.is_some() && *known != now {
                return Err(untrusted());
            }
            if let Some(root) = now {
                self.search(&root.resolved, ids, &mut found, DEPTH)?;
            }
        }
        Ok(ids.iter().filter(|id| found.contains(*id)).cloned().collect())
    }

    fn search(&self, folder: &Path, ids: &[String], found: &mut HashSet<String>, depth: usize) -> Result<(), Failure> {
        if depth == 0 {
            return Err(untrusted());
        }
        for entry in std::fs::read_dir(folder).map_err(|_| open_outcome())? {
            self.due()?;
            let entry = entry.map_err(|_| open_outcome())?;
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            found.extend(ids.iter().filter(|id| name.contains(id.as_str())).cloned());
            let kind = entry.file_type().map_err(|_| open_outcome())?;
            let path = entry.path();
            if kind.is_dir() {
                self.search(&path, ids, found, depth - 1)?;
            } else if kind.is_symlink() && std::fs::metadata(&path).is_ok_and(|target| target.is_dir()) {
                return Err(untrusted());
            }
        }
        Ok(())
    }
}

/// An account folder, by the rule of the chat files, and the folders above it
/// as for a private file.
fn own_folder(folder: &Path) -> io::Result<()> {
    schema_file::verify_owned(folder, Path::new(""), true)?;
    folder.parent().map_or(Ok(()), schema_file::verify_trusted_folder)
}

/// The folder `name` of `home`: none only where it verifiably does not exist.
fn look(home: &Path, name: &str) -> Result<Option<Root>, Failure> {
    let named = home.join(name);
    let info = match std::fs::symlink_metadata(&named) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        info => info.map_err(|_| open_outcome())?,
    };
    let link = match info.is_symlink() {
        true => Some(std::fs::read_link(&named).map_err(|_| open_outcome())?),
        false => None,
    };
    let checked = || -> io::Result<Root> {
        let resolved = platform::resolve(&named)?;
        if let Some(account) = resolved.parent() {
            own_folder(account)?;
        }
        schema_file::verify_owned(&resolved, Path::new(""), true)?;
        let identity = Identity::of(&resolved)?;
        Ok(Root { link, identity: (identity.0, identity.1), resolved })
    };
    checked().map(Some).map_err(|_| untrusted())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::platform::TemporaryDirectory;
    use crate::system::process::stop_channel;
    use std::time::Duration;

    const ID: &str = "00000000-0000-4000-8000-0000000000a1";

    #[cfg(unix)]
    #[test]
    fn an_account_folder_below_a_folder_others_write_is_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = TemporaryDirectory::for_test();
        let base = platform::resolve(root.path()).unwrap();
        let (outer, shared) = (base.join("outer"), base.join("shared"));
        let home = outer.join("home");
        for folder in [&home, &shared.join("sessions"), &shared.join("archived_sessions")] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let mode = |folder: &Path, mode| std::fs::set_permissions(folder, PermissionsExt::from_mode(mode)).unwrap();
        for folder in [&outer, &home, &shared, &shared.join("sessions"), &shared.join("archived_sessions")] {
            mode(folder, 0o700);
        }
        for name in NAMES {
            symlink(shared.join(name), home.join(name)).unwrap();
        }
        let (_cancel, stop) = stop_channel();
        let until = (&stop, Instant::now() + Duration::from_secs(30));
        let mut folders = Folders::check(&home, None, until).unwrap();
        mode(&outer, 0o775);
        assert!(Folders::check(&home, None, until).is_err());
        assert!(folders.recheck().is_err());
    }

    #[test]
    fn a_chat_file_is_taken_as_codex_reports_it_and_nothing_else_is() {
        let root = TemporaryDirectory::for_test();
        let home = platform::resolve(root.path()).unwrap().join("home");
        let day = home.join("sessions").join("2027");
        std::fs::create_dir_all(&day).unwrap();
        // Group write is tolerated only on Linux; the test keeps to the owner.
        #[cfg(unix)]
        std::fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let file = day.join(format!("rollout-2027-01-02T00-00-00-{ID}.jsonl"));
        std::fs::write(&file, "{}").unwrap();
        let (_cancel, stop) = stop_channel();
        let until = (&stop, Instant::now() + Duration::from_secs(30));
        let mut folders = Folders::check(&home, None, until).unwrap();

        // Windows reports canonical paths with a verbatim prefix.
        for path in [file.clone(), std::fs::canonicalize(&file).unwrap()] {
            assert_eq!(folders.archived(&path, ID), Ok(Some(false)));
        }
        let gone = day.join(format!("rollout-2027-01-03T00-00-00-{ID}.jsonl"));
        assert_eq!(folders.archived(&gone, ID), Ok(None));
        assert!(folders.archived(&file, "00000000-0000-4000-8000-0000000000b1").is_err());
        assert!(folders.archived(&day.join("missing-rollout.jsonl"), ID).is_err());
        assert_eq!(folders.matching(&[ID.to_owned()], false), Ok(vec![ID.to_owned()]));
        std::fs::hard_link(&file, root.path().join("second")).unwrap();
        assert!(folders.archived(&file, ID).is_err(), "a shared file");
        folders.until.1 = Instant::now();
        assert!(folders.matching(&[], false).is_err(), "the time is checked between two files");
        assert!(folders.check_databases().is_err(), "also between two databases");
        folders.until.1 = Instant::now() + Duration::from_secs(30);

        folders.recheck().unwrap();
        std::fs::rename(home.join("sessions"), home.join("moved")).unwrap();
        std::fs::create_dir(home.join("sessions")).unwrap();
        assert!(folders.recheck().is_err(), "another folder under the same name");
        assert!(folders.matching(&[ID.to_owned()], false).is_err());
    }
}
