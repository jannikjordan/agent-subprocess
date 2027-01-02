//! What the vendor's own SDK functions write about a chat: the archive mark
//! beside its files, and the note of a deleted chat that keeps a running CLI
//! from saving it again.

use super::files::{Account, Found, TRANSCRIPT, kind, refused, untrusted};
use crate::base::failure::Failure;
use crate::system::claims::sha256;
use crate::system::platform::schema_file;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Two empty files in the account folder, each named by the SHA-256 of a key
/// in lower case.
const NOTES: [&str; 2] = ["state", "deleted-transcripts"];
const MARK: &str = "archived.json";
const MARK_BESIDE: &str = "archived.json.new";
const MARK_BYTES: u64 = 4096;
const UNMARKED: &str = "The archive mark could not be written.";
const UNTAKEN: &str = "A note in state/deleted-transcripts of the account folder could not be taken back. A running session may not save this chat.";

/// The two names of the notes for the transcript of `id` in `folder`.
fn note_names(folder: &str, id: &str) -> [String; 2] {
    let file = format!("{id}{TRANSCRIPT}");
    [format!("{folder}/{file}"), file].map(|key| sha256::hex(key.to_lowercase().into_bytes()))
}

/// A folder that is ours to use, made for this account alone where `create` asks.
fn own_folder(path: PathBuf, create: bool) -> Result<Option<PathBuf>, Failure> {
    if kind(&path)?.is_none() {
        if !create {
            return Ok(None);
        }
        #[cfg_attr(windows, allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path).map_err(refused)?;
    }
    schema_file::verify_owned(&path, Path::new(""), true).map_err(refused)?;
    Ok(Some(path))
}

/// A new file that only this account can use.
fn new_file(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn set_time(path: &Path, time: SystemTime) -> io::Result<()> {
    File::options().write(true).open(path)?.set_modified(time)
}

/// A note this call wrote or renewed, with the time one that was there had.
pub(super) type Note = (PathBuf, Option<SystemTime>);

/// Undo the notes of a call that deleted nothing: one it wrote goes, one that
/// was there gets its time back. A note that stays would keep a later session
/// from saving the chat.
pub(super) fn take_back(notes: &[Note]) -> Result<(), Failure> {
    for (note, before) in notes {
        let undone = match before {
            Some(time) => set_time(note, *time),
            None => std::fs::remove_file(note),
        };
        if undone.is_err_and(|error| error.kind() != io::ErrorKind::NotFound) {
            return Err(Failure::new("core_error", UNTAKEN));
        }
    }
    Ok(())
}

impl Account {
    fn notes(&self, create: bool) -> Result<Option<PathBuf>, Failure> {
        let mut folder = self.home.clone();
        for name in NOTES {
            match own_folder(folder.join(name), create)? {
                Some(found) => folder = found,
                None => return Ok(None),
            }
        }
        Ok(Some(folder))
    }

    /// Where notes exist already, their folders can be used.
    pub(super) fn check_notes(&self) -> Result<(), Failure> {
        self.notes(false).map(drop)
    }

    /// Write the notes as the vendor's delete does, and remember what was there.
    pub(super) fn leave_notes(
        &self,
        folder: &str,
        id: &str,
        left: &mut Vec<Note>,
        due: &super::Due,
    ) -> Result<(), Failure> {
        let notes = self.notes(true)?.ok_or_else(untrusted)?;
        for name in note_names(folder, id) {
            due()?;
            let path = notes.join(&name);
            let before = match kind(&path)? {
                None => {
                    new_file(&path).map_err(refused)?;
                    None
                }
                Some(_) => {
                    schema_file::verify_owned(&notes, Path::new(&name), true).map_err(refused)?;
                    Some(std::fs::metadata(&path).and_then(|found| found.modified()).map_err(refused)?)
                }
            };
            left.push((path.clone(), before));
            // A CLI compares the note's time with its own start.
            set_time(&path, SystemTime::now()).map_err(refused)?;
        }
        Ok(())
    }
}

impl Found {
    /// When the chat was marked as archived, in microseconds, where its mark
    /// says that it is.
    pub(super) fn archived_at(&self, id: &str) -> Result<Option<i64>, Failure> {
        let Some(folder) = own_folder(self.project.join(id), false)? else {
            return Ok(None);
        };
        // The mark is read and written in no folder of another spelling.
        if !self.holds_exactly(id)? {
            return Err(untrusted());
        }
        if kind(&folder.join(MARK))?.is_none() {
            return Ok(None);
        }
        schema_file::verify_owned(&folder, Path::new(MARK), true).map_err(refused)?;
        let mut bytes = Vec::new();
        let file = File::open(folder.join(MARK)).map_err(refused)?;
        file.take(MARK_BYTES + 1).read_to_end(&mut bytes).map_err(refused)?;
        // A mark the vendor would not read is written anew.
        let found: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let read = bytes.len() as u64 <= MARK_BYTES && found["archived"] == true;
        Ok(read.then(|| crate::base::time::from_iso_micros(&found["at"])).flatten())
    }

    /// Write the mark beside and rename it over, then read it back.
    pub(super) fn mark_archived(&self, id: &str, at: &str, due: &super::Due) -> Result<(), Failure> {
        let unmarked = || Failure::new("provider_error", UNMARKED);
        let folder = own_folder(self.project.join(id), true)?.ok_or_else(unmarked)?;
        for name in [MARK, MARK_BESIDE] {
            if kind(&folder.join(name))?.is_some() {
                schema_file::verify_owned(&folder, Path::new(name), true).map_err(refused)?;
            }
        }
        let (mark, beside) = (folder.join(MARK), folder.join(MARK_BESIDE));
        let text = serde_json::json!({"archived": true, "at": at, "by": "sdk"}).to_string();
        let written = || -> Result<(), Failure> {
            if beside.exists() {
                std::fs::remove_file(&beside).map_err(|_| unmarked())?;
            }
            let file = new_file(&beside).and_then(|mut file| {
                file.write_all(text.as_bytes())?;
                file.sync_all()
            });
            file.map_err(|_| unmarked())?;
            // Nor is it published in a folder of another spelling.
            if !self.holds_exactly(id)? {
                return Err(untrusted());
            }
            due()?;
            std::fs::rename(&beside, &mark).map_err(|_| unmarked())?;
            let read = std::fs::read_to_string(&mark).ok().filter(|read| *read == text);
            read.map(drop).ok_or_else(unmarked)
        };
        written().inspect_err(|_| drop(std::fs::remove_file(&beside)))
    }
}

#[cfg(test)]
mod tests {
    use super::note_names;

    /// The names the vendor's `deleteSession` wrote for this chat.
    #[test]
    fn the_notes_are_named_as_the_vendor_names_them() {
        let names = note_names("-Users-agent-scratch-orch-delclaude-w", "11111111-2222-4333-8444-555555555555");
        assert_eq!(names, [
            "bc459b3e5bb2fc867579e0ba5cc9bf57271beb4eadd7a3c87a117e0ac6c5891e",
            "a81a06e164af77d92263accdb5694e1d5f1b1d33ef7cfe7945e7582c61533b9f",
        ]);
    }
}
