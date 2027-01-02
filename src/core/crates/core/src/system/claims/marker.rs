//! The record of a delete that was begun and not finished, next to the writer
//! claims: one file per chat of the set, each with the same content. As long as
//! a chat has one, no route writes to it; only a repeated delete finishes it.

use super::entry::{admitted, path_hash};
use super::{Claim, Namespace, Store};
use crate::base::failure::Failure;
use crate::providers::{Provider, is_session_id};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// A record names one chat tree; a larger file is none.
const MAX_MARKER_BYTES: u64 = 256 * 1024;
const MARKED: &str = "A delete of this chat was not finished. Call delete_chat with the same ID to finish it.";
const PART_OF: &str = "This chat is a sub-agent in an unfinished delete. Call delete_chat with the ID of the chat it belongs to.";
const UNWRITTEN: &str = "The record of the delete could not be written, so nothing was deleted.";
const UNREMOVED: &str = "The record of the delete could not be removed. Call delete_chat with the same ID again.";

/// What an unfinished delete is allowed to finish.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Marker {
    provider: String,
    store: (u64, u64),
    /// The chat the call named.
    root: String,
    /// The hash of its workspace path.
    workspace: String,
    /// The root and its sub-agents.
    pub(crate) chats: Vec<String>,
    /// The mode of the entry of "local calls only" that the delete took away.
    pub(crate) mode: Option<String>,
    /// The files a delete that the core does itself may remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) files: Option<ChatFiles>,
}

/// What one chat had on disk when its delete was recorded.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChatFiles {
    /// The project folder that held it.
    pub(crate) folder: String,
    /// Each place with the identity of what was there.
    pub(crate) found: Vec<(String, String)>,
}

impl Store {
    /// A store that takes the claim of a chat with an unfinished delete too.
    pub(crate) fn taking_marked(&self) -> Self {
        Self { takes_marked: true, ..self.clone() }
    }

    /// The one place where a chat with an unfinished delete is refused.
    pub(super) fn refuse_marked(&self, claim: &Claim) -> Result<(), Failure> {
        if self.takes_marked {
            return Ok(());
        }
        match std::fs::symlink_metadata(self.marker_path(claim)?) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(Failure::new("session_busy", MARKED)),
        }
    }

    /// A record of the delete of `root` and its sub-agents.
    pub(crate) fn marker_of(
        &self,
        root: &str,
        workspace: &Path,
        chats: &[String],
        mode: Option<String>,
        files: Option<ChatFiles>,
    ) -> Result<Marker, Failure> {
        let binding = self.binding.get().ok_or_else(unwritten)?;
        Ok(Marker {
            provider: self.provider.name().to_owned(),
            store: (binding.identity.0, binding.identity.1),
            root: root.to_owned(),
            workspace: path_hash(workspace),
            chats: chats.to_vec(),
            mode,
            files,
        })
    }

    /// The record on the chat whose claim is held, whoever's it is.
    pub(crate) fn record_on(&self, claim: &Claim) -> Result<Option<Marker>, Failure> {
        let path = self.marker_path(claim)?;
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            _ => {}
        }
        let read = || -> io::Result<Marker> {
            let mut bytes = Vec::new();
            Namespace::new()?.open_record(&path)?.take(MAX_MARKER_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_MARKER_BYTES {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(serde_json::from_slice(&bytes)?)
        };
        let found = read().map_err(|_| unusable(&path))?;
        // A broken record is none of a former root either.
        let own = self.marker_of(&found.root, Path::new(""), &found.chats, None, None)?;
        let chats: BTreeSet<&str> = found.chats.iter().map(String::as_str).filter(|id| is_session_id(id)).collect();
        let whole = chats.len() == found.chats.len() && chats.contains(found.root.as_str()) && chats.contains(claim.id.as_str());
        let mode = found.mode.as_deref();
        let kept = mode.is_none_or(|mode| admitted(self.provider, mode));
        let bound = found.provider == own.provider && found.store == own.store;
        // A delete the core does itself is one chat in one project folder.
        let filed = self.provider != Provider::Claude
            || found.chats.len() == 1
                && found.files.as_ref().is_some_and(|files| {
                    Path::new(&files.folder).file_name() == Some(files.folder.as_ref())
                });
        if whole && kept && bound && filed { Ok(Some(found)) } else { Err(unusable(&path)) }
    }

    /// The record on the chat whose claim is held, for a delete of `root`. A
    /// record that cannot be read or is of something else stops the call and is
    /// never passed over. The one of a former root that lists `root` does not
    /// stand in the way of its own delete and counts as none.
    pub(crate) fn marker(&self, claim: &Claim, root: &str, workspace: &Path) -> Result<Option<Marker>, Failure> {
        let path = self.marker_path(claim)?;
        let Some(found) = self.record_on(claim)? else {
            return Ok(None);
        };
        if found.root != root {
            let former = found.chats.iter().any(|chat| chat == root);
            return if former { Ok(None) } else { Err(Failure::new("session_busy", PART_OF)) };
        }
        if found.workspace == path_hash(workspace) { Ok(Some(found)) } else { Err(unusable(&path)) }
    }

    /// A sub-agent's record has to be the named chat's, or none.
    pub(crate) fn agreeing(
        &self,
        claim: &Claim,
        root: &str,
        workspace: &Path,
        known: Option<&Marker>,
    ) -> Result<(), Failure> {
        match self.marker(claim, root, workspace)? {
            Some(found) if Some(&found) != known => Err(unusable(&self.marker_path(claim)?)),
            _ => Ok(()),
        }
    }

    /// Publish the record whole or not at all: written beside it and renamed.
    /// The claim keeps one writer per record.
    pub(crate) fn write_marker(&self, claim: &Claim, marker: &Marker) -> Result<(), Failure> {
        let path = self.marker_path(claim)?;
        let beside = path.with_extension("deleting-new");
        let write = || -> io::Result<()> {
            let bytes = serde_json::to_vec(marker)?;
            if bytes.len() as u64 > MAX_MARKER_BYTES {
                return Err(io::ErrorKind::InvalidData.into());
            }
            match std::fs::remove_file(&beside) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            let mut file = Namespace::new()?.open_record(&beside)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&beside, &path)
        };
        write().map_err(|_| unwritten())
    }

    pub(crate) fn remove_marker(&self, claim: &Claim) -> Result<(), Failure> {
        match std::fs::remove_file(self.marker_path(claim)?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(Failure::new("core_error", UNREMOVED)),
        }
    }

    fn marker_path(&self, claim: &Claim) -> Result<PathBuf, Failure> {
        let directory = self.claim_directory().map_err(|_| unwritten())?;
        Ok(directory.join(marker_name(claim)))
    }
}

fn marker_name(claim: &Claim) -> String {
    Path::new(&claim.entry).with_extension("deleting").to_string_lossy().into_owned()
}

fn unwritten() -> Failure {
    Failure::new("core_error", UNWRITTEN)
}

/// The remedy names the file, never the account folder.
fn unusable(path: &Path) -> Failure {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    Failure::new(
        "core_error",
        format!("The record of an unfinished delete of this chat cannot be used. Remove the file {name} from the library's claims folder, then call delete_chat again."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::platform::TemporaryDirectory;
    use crate::system::process::stop_channel;
    use std::time::Duration;
    use tokio::time::Instant;

    const ID: &str = "00000000-0000-4000-8000-0000000000a1";

    #[tokio::test]
    async fn every_route_that_writes_refuses_a_chat_with_an_unfinished_delete() {
        let root = TemporaryDirectory::for_test();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let base = crate::system::platform::resolve(root.path()).unwrap();
        let store = Store::new(Provider::Codex, Some(home.clone())).with_fixture_namespace(base);
        store.bind(false, false).unwrap();
        let (_cancel, stop) = stop_channel();
        let due = Instant::now() + Duration::from_secs(30);

        let claim = store.claim(ID, true, &stop, due).await.unwrap();
        let marker = store.marker_of(ID, &home, &[ID.to_owned()], None, None).unwrap();
        store.write_marker(&claim, &marker).unwrap();
        assert!(store.marker(&claim, ID, &home).unwrap() == Some(marker.clone()));
        drop(claim);

        let refused = |failure: Failure| {
            assert_eq!((failure.code, failure.message.as_str()), ("session_busy", MARKED));
        };
        refused(store.claim(ID, true, &stop, due).await.err().unwrap().into_failure());
        refused(store.claim_without_mode(ID, &stop, due).await.err().unwrap().into_failure());
        refused(store.claim_into(ID, &stop, due, |_| {}).await.err().unwrap().into_failure());

        let claim = store.taking_marked().claim(ID, true, &stop, due).await.unwrap();
        store.remove_marker(&claim).unwrap();
        drop(claim);
        store.claim(ID, true, &stop, due).await.unwrap();
    }

    #[tokio::test]
    async fn a_record_that_cannot_be_written_or_is_foreign_is_an_error() {
        let root = TemporaryDirectory::for_test();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let base = crate::system::platform::resolve(root.path()).unwrap();
        let store = Store::new(Provider::Codex, Some(home.clone())).with_fixture_namespace(base);
        store.bind(false, false).unwrap();
        let (_cancel, stop) = stop_channel();
        let due = Instant::now() + Duration::from_secs(30);
        let claim = store.claim(ID, true, &stop, due).await.unwrap();

        let foreign = store.marker_of(ID, root.path(), &[ID.to_owned()], None, None).unwrap();
        store.write_marker(&claim, &foreign).unwrap();
        assert!(store.marker(&claim, ID, &home).is_err(), "another workspace");
        let large = vec![ID.to_owned(); MAX_MARKER_BYTES as usize / ID.len()];
        let large = store.marker_of(ID, root.path(), &large, None, None).unwrap();
        assert_eq!(store.write_marker(&claim, &large).unwrap_err().message, UNWRITTEN);
        let kept = store.marker(&claim, ID, root.path()).unwrap();
        assert!(kept == Some(foreign.clone()), "the record before stays whole");
        store.remove_marker(&claim).unwrap();
        std::fs::create_dir(store.marker_path(&claim).unwrap()).unwrap();
        assert_eq!(store.write_marker(&claim, &foreign).unwrap_err().message, UNWRITTEN);
        assert!(store.marker(&claim, ID, &home).is_err(), "a folder is no record");
    }
}
