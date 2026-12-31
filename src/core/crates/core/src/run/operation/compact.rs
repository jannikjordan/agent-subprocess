//! What `compact()` adds to a held run: the chat's entry of "local calls only"
//! is away while the chat is rewritten, and only a proven compaction succeeds.

use super::Run;
use super::outcome::{FailureOrder, settle_provider};
use super::record::RunState;
use crate::base::failure::{Failure, Result};
use crate::providers::claude_session::guarded::Verdict;
use crate::rules::compact::not_compacted;
use crate::system::process::{Exit, check_deadline};

/// Take the entry away before the process that rewrites the chat starts.
pub(super) fn suspend(state: &mut RunState<'_>) -> Result<()> {
    if let (Some(chat), Some(claim)) = (&mut state.chat, &state.claim) {
        chat.suspend(claim)?;
    }
    Ok(())
}

/// Note that the CLI got the command: from here a contradiction counts.
pub(super) fn sent(state: &mut RunState<'_>) {
    if let Some(chat) = &mut state.chat {
        chat.command_sent();
    }
}

/// Success is the manual boundary of the resumed chat, a clean end and no stop.
pub(super) fn settle(
    run: Run<'_>,
    verdict: Option<&Verdict>,
    state: &mut RunState<'_>,
    exit: Exit,
) -> Result<()> {
    if run.stop.is_set() {
        return Err(Failure::cancelled().into());
    }
    check_deadline(run.deadline)?;
    let decoder = &mut state.decoder;
    let proven = decoder.terminal
        && verdict.is_some_and(Verdict::compacted)
        && decoder.native_session_id == run.request.resume_session_id;
    let answer = if proven { Ok(()) } else { Err(not_compacted(verdict.is_some_and(Verdict::taken_as_text))) };
    let settled = settle_provider(decoder, &exit, None, answer, FailureOrder::Plain);
    // There is no answer to hand out; a success carries the empty one.
    decoder.text = settled.is_ok().then(String::new);
    decoder.usage = None;
    decoder.compact_message = verdict
        .filter(|_| settled.is_err())
        .and_then(Verdict::message)
        .map(str::to_owned);
    settled.map_err(Into::into)
}
