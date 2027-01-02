//! What a transcript says about its chat: whose it is, and whether a prompt
//! came after a time.

use crate::base::failure::Failure;
use crate::base::time::from_iso_micros;
use crate::system::platform;
use serde::Deserialize;
use serde_json::Value;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

/// The first record with a working directory comes within the first few.
const MOST_RECORDS: usize = 512;
const MOST_BYTES: u64 = 32 * 1024 * 1024;

pub(super) enum Refused {
    /// The chat of another working directory.
    Elsewhere,
    /// Records that are not, or not readably, of this chat.
    Foreign,
    Stopped(Failure),
}

#[derive(Deserialize)]
struct Head {
    #[serde(rename = "sessionId")]
    session: Option<String>,
    cwd: Option<String>,
}

/// Every record up to the first with a working directory names the chat `id`,
/// and that one names `workspace`.
pub(super) fn belongs(
    transcript: File,
    id: &str,
    workspace: &Path,
    due: &super::Due,
) -> Result<(), Refused> {
    let records = BufReader::new(transcript.take(MOST_BYTES)).split(b'\n');
    for record in records.take(MOST_RECORDS) {
        due().map_err(Refused::Stopped)?;
        let record = record.map_err(|_| Refused::Foreign)?;
        let head: Head = serde_json::from_slice(&record).map_err(|_| Refused::Foreign)?;
        if head.session.as_deref().is_some_and(|session| session != id) {
            return Err(Refused::Foreign);
        }
        let Some(cwd) = head.cwd else {
            continue;
        };
        if head.session.is_none() {
            return Err(Refused::Foreign);
        }
        let same = platform::canonical_lenient(Path::new(&cwd)) == platform::canonical_lenient(workspace);
        return if same { Ok(()) } else { Err(Refused::Elsewhere) };
    }
    Err(Refused::Foreign)
}

/// Whether a record that can be a prompt is newer than `at`, in microseconds,
/// so that the vendor's listing may no longer take an archive mark as valid.
/// That is more than it counts: a mark written again needs no judgement of ours.
pub(super) fn prompted_after(transcript: File, at: i64, due: &super::Due) -> Result<bool, Failure> {
    let unread = |_| Failure::new("provider_error", "The transcript could not be read.");
    for record in BufReader::new(transcript).split(b'\n') {
        due()?;
        let record = record.map_err(unread)?;
        // A record still being written is no record yet.
        let Ok(record) = serde_json::from_slice::<Value>(&record) else {
            continue;
        };
        let queued = record["type"] == "attachment" && record["attachment"]["type"] == "queued_command";
        if (record["type"] == "user" || queued)
            && from_iso_micros(&record["timestamp"]).is_some_and(|time| time > at)
        {
            return Ok(true);
        }
    }
    Ok(false)
}
