//! Which chats "local calls only" resumes: the ones it started itself. A
//! persistent run of the mode is bound to its account folder, workspace and
//! permissions here. Its outcome keeps it once it succeeded.

use crate::base::failure::{Error, Result};
use crate::providers::Session;
use crate::rules::local_only::refused;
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
/// is confirmed again before the process starts and before the prompt goes out.
pub(super) async fn bind_chat(
    run: Run<'_>,
    checked: &Checked<'_>,
    prepared: &Prepared<'_>,
    state: &mut RunState<'_>,
) -> Result<()> {
    if run.local_only == LocalOnly::Off || !run.request.persistent {
        return Ok(());
    }
    admit_chat(run, checked, prepared, state).await.map_err(refusal)
}

async fn admit_chat(
    run: Run<'_>,
    checked: &Checked<'_>,
    prepared: &Prepared<'_>,
    state: &mut RunState<'_>,
) -> Result<()> {
    let Run { request, stop, deadline, .. } = run;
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
    let checked = chat.clone();
    let confirmed = process::bounded_fs("session-entry", deadline, UNFINISHED, move || {
        checked.confirm()
    });
    process::before_stop(confirmed, stop, deadline).await??;
    state.chat = Some(chat);
    Ok(())
}

/// In the mode every failure of this check is a refusal. A busy chat, a stop
/// and a timeout stay what they are.
fn refusal(error: Error) -> Error {
    match error.code() {
        Some("local_only_refused" | "session_busy" | "cancelled" | "timeout") => error,
        _ => refused("This run", "its account folder or its claim cannot be used").into(),
    }
}
