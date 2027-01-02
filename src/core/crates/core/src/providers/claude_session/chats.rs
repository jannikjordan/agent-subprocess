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

pub(crate) use marks::take_back;

const FOREIGN: &str = "The transcript does not show that it is this chat, so it is not changed.";
const ELSEWHERE: &str = "The chat belongs to a different working directory.";
const CHANGED: &str = "The chat changed during the call. Close it everywhere and call again.";
const REPLACED: &str = "Files of this unfinished delete were replaced, so they are not touched.";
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

/// The chat as it is on disk, with its records checked against the call.
fn look(target: &Target, due: &Due) -> std::result::Result<(Account, Option<Found>), Failure> {
    let home = target.store.bound_path().ok_or_else(files::untrusted)?;
    let account = Account::open(home)?;
    let folder = target.recorded_files().map(|files| files.folder.as_str());
    let Some(found) = account.find(&target.id, folder, due)? else {
        return Ok((account, None));
    };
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
    Ok((account, Some(found)))
}

fn open(transcript: &std::path::Path) -> std::result::Result<File, Failure> {
    File::open(transcript).map_err(files::refused)
}

fn delete(target: &mut Target, due: &Due) -> Result<Outcome> {
    let (account, found) = look(target, due)?;
    let fresh = target.recorded_files().is_none();
    let Some(found) = found else {
        // A recorded delete with nothing left only needs its records removed.
        return Ok(if fresh { Outcome::NotFound } else { Outcome::Deleted });
    };
    let id = target.id.clone();
    // Everything is checked before the first change.
    let listed = found.list(&account, &id, due)?;
    let stamp = found.stamp(&id)?;
    if let Some(recorded) = target.recorded_files()
        && !listed.places.iter().all(|place| recorded.found.contains(place))
    {
        return Err(Failure::new("session_busy", REPLACED).into());
    }
    account.check_notes()?;
    let chats = [id.clone()];
    let files = ChatFiles { folder: found.folder.clone(), found: listed.places.clone() };
    target.remaining = chats.to_vec();
    target.record(&chats, Some(files), due)?;
    // A test holds the core here, between the checks and the first change.
    #[cfg(debug_assertions)]
    crate::base::hooks::exit_gate("chat-checked");
    let mut removed = false;
    let done = remove(target, (&account, &found), (&listed, stamp), due, &mut removed);
    match done {
        Ok(()) => Ok(Outcome::Deleted),
        Err(failure) => {
            if !removed && fresh {
                target.withdraw()?;
            }
            Err(failure.into())
        }
    }
}

/// Leave the notes for the CLI, then remove the chat, its transcript last.
fn remove(
    target: &mut Target,
    (account, found): (&Account, &Found),
    (listed, stamp): (&Listed, Option<Stamp>),
    due: &Due,
    removed: &mut bool,
) -> std::result::Result<(), Failure> {
    due()?;
    account.unchanged()?;
    if found.stamp(&target.id)? != stamp {
        return Err(Failure::new("session_busy", CHANGED));
    }
    account.leave_notes(&found.folder, &target.id, &mut target.notes)?;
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
    match account.find(&target.id, None, due)? {
        None => Ok(()),
        Some(_) => Err(Failure::new("provider_error", UNFINISHED)),
    }
}

fn archive(target: &mut Target, due: &Due) -> Result<Outcome> {
    let (account, found) = look(target, due)?;
    let Some(found) = found else {
        return Err(crate::chats::no_session().into());
    };
    let transcript = found.transcript(&target.id)?.ok_or_else(crate::chats::no_session)?;
    if let Some(at) = found.archived_at(&target.id)?
        && !records::prompted_after(open(&transcript)?, at, due)?
    {
        return Ok(Outcome::AlreadyArchived);
    }
    due()?;
    account.unchanged()?;
    target.remaining = vec![target.id.clone()];
    found.mark_archived(&target.id)?;
    Ok(Outcome::Archived)
}
