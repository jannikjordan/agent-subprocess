//! `delete_chat` and `archive_chat` of Claude Code. No CLI is started: the core
//! changes the chat's files itself, as the vendor's SDK functions do, and
//! refuses anything it cannot vouch for before the first change. Its files
//! are checked before each step as the Codex chat files are, not held open.

mod files;
mod marks;
mod records;

use crate::base::failure::{Failure, Result};
use crate::chats::{Action, Outcome, Target};
use crate::system::claims::ChatFiles;
use crate::system::process::Stop;
use files::{Account, Found, Listed, Stamp};
use std::fs::File;
use records::Refused;
use tokio::time::Instant;

const FOREIGN: &str = "The transcript does not show that it is this chat, so it is not changed.";
const ELSEWHERE: &str = "The chat belongs to a different working directory.";
const CHANGED: &str = "The chat changed during the call. Close it everywhere and call again.";
const REPLACED: &str = "Files of this unfinished delete were replaced, so they are not touched.";
const CLOCK: &str = "A record of the chat is newer than the time now, so a clock is wrong. The chat is not marked.";
const UNDATED: &str = "The archive mark could not be written.";
const UNFINISHED: &str = "The chat is not completely deleted. Call delete_chat with the same ID again.";

/// Make the change off the runtime. The claims stay held until the work has
/// really ended, also after the deadline; it looks for a stop between files.
pub(crate) async fn change(
    action: Action,
    mut target: Target,
    (stop, deadline): (&Stop, Instant),
) -> Result<(Target, Result<Outcome>)> {
    let stop = stop.clone();
    let work = move || {
        let due = || crate::chats::due(&stop, deadline);
        let done = match action {
            Action::Delete => delete(&mut target, &due),
            Action::Archive => archive(&mut target, &due),
        };
        (target, done)
    };
    let ended = tokio::task::spawn_blocking(work).await;
    ended.map_err(|_| Failure::new("core_error", "The change of the chat did not finish.").into())
}

type Due<'a> = dyn Fn() -> std::result::Result<(), Failure> + 'a;

/// The chat as it is on disk, with its records checked against the call, and
/// the transcript as it was before they were read.
fn look(target: &Target, due: &Due) -> std::result::Result<(Account, Option<(Found, Option<Stamp>)>), Failure> {
    let home = target.store.bound_path().ok_or_else(files::untrusted)?;
    let account = Account::open(home)?;
    let folder = target.recorded_files().map(|files| files.folder.as_str());
    let found = account.find(&target.id, folder, due)?;
    // A test holds the core here, between the search and its proof.
    #[cfg(debug_assertions)]
    crate::base::hooks::exit_gate("chat-looked");
    // Also before the chat counts as absent.
    target.store.verify_launch_path()?;
    account.unchanged()?;
    let Some(found) = found else {
        return Ok((account, None));
    };
    let stamp = found.stamp(&target.id)?;
    match found.transcript(&target.id)? {
        Some(path) => records::belongs(open(&path)?, &target.id, &target.workspace, due).map_err(
            |refused| match refused {
                Refused::Stopped(failure) => failure,
                Refused::Elsewhere => Failure::new("permission_denied", ELSEWHERE),
                Refused::Foreign => Failure::unsupported(FOREIGN),
            },
        )?,
        // Without its transcript only a recorded delete knows the chat.
        None if target.recorded_files().is_none() => return Err(Failure::unsupported(FOREIGN)),
        None => {}
    }
    Ok((account, Some((found, stamp))))
}

fn open(transcript: &std::path::Path) -> std::result::Result<File, Failure> {
    File::open(transcript).map_err(files::refused)
}

/// The account folder, its folders of chats and the transcript are still as
/// they were checked.
fn unchanged(
    target: &Target,
    (account, found): (&Account, &Found),
    stamp: &Option<Stamp>,
) -> std::result::Result<(), Failure> {
    target.store.verify_launch_path()?;
    account.unchanged()?;
    match found.stamp(&target.id)? == *stamp {
        true => Ok(()),
        false => Err(Failure::new("session_busy", CHANGED)),
    }
}

fn delete(target: &mut Target, due: &Due) -> Result<Outcome> {
    let id = target.id.clone();
    let fresh = target.recorded_files().is_none();
    if !fresh {
        target.remaining = vec![id.clone()];
    }
    let (account, found) = look(target, due)?;
    let Some((found, stamp)) = found else {
        // A recorded delete with nothing left only needs its records removed.
        return Ok(if fresh { Outcome::NotFound } else { Outcome::Deleted });
    };
    // Everything is checked before the first change.
    let listed = found.list(&account, &id, due)?;
    if let Some(recorded) = target.recorded_files()
        && (!listed.places.iter().all(|place| recorded.found.contains(place))
            || recorded.found.iter().any(|place| account.replaced(place)))
    {
        return Err(Failure::new("session_busy", REPLACED).into());
    }
    account.check_notes()?;
    let chats = [id.clone()];
    // A repeat keeps what the first call recorded, also what is gone since.
    let files = fresh.then(|| ChatFiles { folder: found.folder.clone(), found: listed.places.clone() });
    target.remaining = chats.to_vec();
    target.record(&chats, files, due)?;
    // A test holds the core here, between the checks and the first change.
    #[cfg(debug_assertions)]
    crate::base::hooks::exit_gate("chat-checked");
    let (mut notes, mut removed) = (Vec::new(), false);
    let chat = (&account, &found, &listed);
    match remove(target, chat, &stamp, due, (&mut notes, &mut removed)) {
        Ok(()) => Ok(Outcome::Deleted),
        Err(failure) => {
            if !removed {
                marks::take_back(&notes)?;
                if fresh {
                    target.withdraw()?;
                }
            }
            Err(failure.into())
        }
    }
}

/// Leave the notes for the CLI, then remove the chat, its transcript last.
fn remove(
    target: &Target,
    (account, found, listed): (&Account, &Found, &Listed),
    stamp: &Option<Stamp>,
    due: &Due,
    (notes, removed): (&mut Vec<marks::Note>, &mut bool),
) -> std::result::Result<(), Failure> {
    due()?;
    unchanged(target, (account, found), stamp)?;
    account.leave_notes(&found.folder, &target.id, notes, due)?;
    for entry in &listed.entries {
        // A test holds the core here, between two files.
        #[cfg(debug_assertions)]
        if *removed {
            crate::base::hooks::exit_gate("chat-removing");
        }
        due()?;
        entry.remove().map_err(|_| Failure::new("provider_error", UNFINISHED))?;
        *removed = true;
    }
    // A CLI that still has the chat open could have written it again.
    match account.find(&target.id, None, due) {
        // Absent only where the folders that were looked at are the bound ones.
        Ok(None) => target.store.verify_launch_path().and_then(|()| account.unchanged()),
        Err(failure) if failure.code != "unsupported_setting" => Err(failure),
        _ => Err(Failure::new("provider_error", UNFINISHED)),
    }
}

fn archive(target: &mut Target, due: &Due) -> Result<Outcome> {
    let (account, found) = look(target, due)?;
    let Some((found, stamp)) = found else {
        return Err(crate::chats::no_session().into());
    };
    let transcript = found.transcript(&target.id)?.ok_or_else(crate::chats::no_session)?;
    let archived = match found.archived_at(&target.id)? {
        Some(at) => !records::prompted_after(open(&transcript)?, at, due)?,
        None => false,
    };
    // A test holds the core here, between the reading and the answer.
    #[cfg(debug_assertions)]
    crate::base::hooks::exit_gate("chat-checked");
    // The answer and the mark both hold for the chat as it was read.
    due()?;
    unchanged(target, (&account, &found), &stamp)?;
    if archived {
        return Ok(Outcome::AlreadyArchived);
    }
    // A mark older than a record of the chat would be none.
    let undated = || Failure::new("provider_error", UNDATED);
    let at = crate::base::time::now_utc().ok_or_else(undated)?;
    let time = crate::base::time::from_iso_micros(&at.as_str().into()).ok_or_else(undated)?;
    if records::prompted_after(open(&transcript)?, time, due)? {
        return Err(Failure::new("provider_error", CLOCK).into());
    }
    // A test holds the core here, between the second reading and the mark.
    #[cfg(debug_assertions)]
    crate::base::hooks::exit_gate("chat-marking");
    due()?;
    unchanged(target, (&account, &found), &stamp)?;
    target.remaining = vec![target.id.clone()];
    found.mark_archived(&target.id, &at, due)?;
    Ok(Outcome::Archived)
}
