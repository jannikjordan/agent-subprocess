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

/// Whether a person's or an app's prompt is newer than `at`, in microseconds,
/// as the vendor's listing judges an archive mark.
pub(super) fn prompted_after(transcript: File, at: i64, due: &super::Due) -> Result<bool, Failure> {
    let unread = |_| Failure::new("provider_error", "The transcript could not be read.");
    for record in BufReader::new(transcript).split(b'\n') {
        due()?;
        let record = record.map_err(unread)?;
        // A record still being written is no record yet.
        let Ok(record) = serde_json::from_slice::<Value>(&record) else {
            continue;
        };
        let newer = from_iso_micros(&record["timestamp"]).is_some_and(|time| time > at);
        if newer && is_prompt(&record) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_prompt(record: &Value) -> bool {
    let (content, origin) = match record["type"].as_str() {
        Some("user") => (&record["message"]["content"], &record["origin"]),
        Some("attachment") if record["attachment"]["type"] == "queued_command" => {
            (&record["attachment"]["prompt"], &record["attachment"]["origin"])
        }
        _ => return false,
    };
    let marked = ["isMeta", "isSidechain", "isCompactSummary"].iter().any(|name| record[*name] == true);
    if marked || !(origin.is_null() || origin["kind"] == "human") {
        return false;
    }
    // Output of a local command is stored as a user record too.
    let typed = |text: &str| !text.trim().is_empty() && !text.starts_with("<local-command-");
    match content {
        Value::String(text) => typed(text),
        Value::Array(parts) => {
            parts.iter().all(|part| part["type"] != "tool_result")
                && parts.iter().any(|part| {
                    part["text"].as_str().is_some_and(typed)
                        || part["type"] == "image"
                        || part["type"] == "document"
                })
        }
        _ => false,
    }
}
