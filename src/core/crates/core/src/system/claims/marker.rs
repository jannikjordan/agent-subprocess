//! The record of a delete that was begun and not finished, next to the writer
//! claims: one file per chat of the set, each with the same content. As long as
//! a chat has one, no route writes to it; only a repeated delete finishes it.

use super::{Claim, Store, open_claim, sha256};
use crate::base::failure::Failure;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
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
}

impl Store {
    /// A store that takes the claim of a chat with an unfinished delete too.
    pub(crate) fn taking_marked(&self) -> Self {
        Self { takes_marked: true, ..self.clone() }
    }

    pub(super) fn refuse_marked(&self, claim: &Claim) -> Result<(), Failure> {
        match std::fs::symlink_metadata(self.marker_path(claim)?) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(Failure::new("session_busy", MARKED)),
        }
    }

    /// A record of the delete of `root` and its sub-agents.
    pub(crate) fn marker_of(&self, root: &str, workspace: &Path, chats: &[String]) -> Result<Marker, Failure> {
        let binding = self.binding.get().ok_or_else(unwritten)?;
        Ok(Marker {
            provider: self.provider.name().to_owned(),
            store: (binding.identity.0, binding.identity.1),
            root: root.to_owned(),
            workspace: sha256::hex(workspace.as_os_str().as_encoded_bytes().to_vec()),
            chats: chats.to_vec(),
        })
    }

    /// The record on the chat whose claim is held, for a delete of `root`. A
    /// record that cannot be read or is of something else stops the call and is
    /// never passed over.
    pub(crate) fn marker(&self, claim: &Claim, root: &str, workspace: &Path) -> Result<Option<Marker>, Failure> {
        let path = self.marker_path(claim)?;
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            _ => {}
        }
        let read = || -> io::Result<Marker> {
            let mut bytes = Vec::new();
            self.marker_file(claim)?.take(MAX_MARKER_BYTES).read_to_end(&mut bytes)?;
            Ok(serde_json::from_slice(&bytes)?)
        };
        let found = read().map_err(|_| unusable(&path))?;
        if found.root != root {
            return Err(Failure::new("session_busy", PART_OF));
        }
        let expected = self.marker_of(root, workspace, &found.chats)?;
        if found == expected { Ok(Some(found)) } else { Err(unusable(&path)) }
    }

    pub(crate) fn write_marker(&self, claim: &Claim, marker: &Marker) -> Result<(), Failure> {
        let write = || -> io::Result<()> {
            let bytes = serde_json::to_vec(marker)?;
            let mut file = self.marker_file(claim)?;
            file.set_len(0)?;
            file.rewind()?;
            file.write_all(&bytes)?;
            file.sync_all()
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

    /// Opened and checked as a claim file is.
    fn marker_file(&self, claim: &Claim) -> io::Result<File> {
        let name = marker_name(claim);
        #[cfg(test)]
        if let Some(base) = &self.test_namespace {
            return super::open_claim_in(base.clone(), base, &name);
        }
        open_claim(&name)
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
