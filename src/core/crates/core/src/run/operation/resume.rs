//! Which chats "local calls only" resumes: the ones it started itself. A
//! persistent run of the mode is bound to its account folder, workspace and
//! permissions here, and kept once it succeeded.

use crate::base::failure::Result;
use crate::providers::Session;
use crate::system::claims::StartedChat;
use crate::system::policy::LocalOnly;
use crate::system::process::{self, restricted_environment};

use super::Run;
use super::execute::Prepared;
use super::record::RunState;
use super::request::Checked;

const UNFINISHED: &str = "The record of the chat could not be checked.";

/// Bind a persistent run of the mode before anything is started. A resume
/// takes the writer claim first, then has to find what the mode kept. The same
/// is confirmed again before the prompt goes out.
pub(super) async fn bind_chat(
    run: Run<'_>,
    checked: &Checked<'_>,
    prepared: &Prepared<'_>,
    state: &mut RunState<'_>,
) -> Result<()> {
    let Run { request, stop, deadline, local_only, .. } = run;
    if local_only == LocalOnly::Off || !request.persistent {
        return Ok(());
    }
    let cwd = checked.cwd().to_path_buf();
    let store = crate::account::folder::store(request.provider, &restricted_environment(), &cwd);
    let resumed = match prepared.session {
        Session::Resume(id) => Some(id),
        _ => None,
    };
    let (mode, id) = (request.permissions.clone(), resumed.map(str::to_owned));
    let bound = process::bounded_fs("session-entry", deadline, UNFINISHED, move || {
        StartedChat::bind(store, &cwd, &mode, id)
    });
    let chat = process::before_stop(bound, stop, deadline).await??;
    // The claim is taken on the account folder that was just pinned.
    if let Some(id) = resumed {
        state.claim = Some(chat.store().claim(id, true, stop, deadline).await?);
    }
    chat.confirm()?;
    state.chat = Some(chat);
    Ok(())
}

/// Keep the chat that this run started, once it has its proof and its ID. A
/// resume of a chat that could not be kept is refused, so a failure here does
/// not take the answer away from the run.
pub(super) async fn keep_chat(run: Run<'_>, state: &RunState<'_>) {
    let Run { stop, deadline, .. } = run;
    let new = state.chat.clone().filter(|chat| !chat.is_resume());
    let (Some(chat), Some(id)) = (new, state.decoder.native_session_id.as_deref()) else {
        return;
    };
    let Ok(claim) = chat.store().claim(id, false, stop, deadline).await else {
        return;
    };
    let kept = process::bounded_fs("session-entry", deadline, UNFINISHED, move || {
        Ok(chat.keep(&claim))
    });
    let _ = process::before_stop(kept, stop, deadline).await;
}
