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

/// Keep what speaks against the chat, once the CLI got the command: before
/// that it was sent nothing to contradict.
pub(super) fn heard(state: &mut RunState<'_>, sent: bool, failure: Option<&Failure>) {
    if let Some(chat) = state.chat.as_mut().filter(|_| sent) {
        failure.into_iter().chain(&state.decoder.error).for_each(|failure| chat.heard(failure));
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

// Entries exist only where the mode does.
#[cfg(all(test, unix))]
mod tests {
    use super::super::RunOutcome;
    use super::*;
    use crate::providers::{Decoder, Permission, Provider};
    use crate::system::claims::{StartedChat, Store};
    use crate::wire::protocol::Writer;
    use std::fs;
    use std::time::Duration;
    use tokio::time::Instant;

    const ID: &str = "00000000-0000-4000-8000-0000000000aa";

    /// A compaction has no path that reports a result before `finish`; should
    /// one ever do, the chat still gets its entry back.
    #[tokio::test]
    async fn a_result_sent_early_still_writes_the_entry_back() {
        let root = std::env::temp_dir().join(format!("compact-early-{}", std::process::id()));
        for folder in ["workspace", "store", "claims"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        let root = fs::canonicalize(root).unwrap();
        let store = Store::new(Provider::Claude, Some(root.join("store")))
            .with_fixture_namespace(root.join("claims"));
        let chat = StartedChat::bind(store.clone(), &root.join("workspace"), "mode", Some(ID.to_owned()));
        let (mut chat, (_handle, stop)) = (chat.ok().unwrap(), crate::system::process::stop_channel());
        let deadline = Instant::now() + Duration::from_secs(10);
        let claim = store.claim(ID, true, &stop, deadline).await.ok().unwrap();
        // Taken before the removal, this one still asks for the entry.
        let resume = chat.clone();
        chat.suspend(&claim).ok().unwrap();
        assert!(resume.confirm().is_err());
        let outcome = RunOutcome {
            run_id: "early".to_owned(),
            resolved_model: None,
            provider: Provider::Claude,
            error: None,
            decoder: Decoder::new(Provider::Claude, Permission::PromptOnly),
            claim: Some(claim),
            chat: Some(chat),
            private_file: None,
            claude_profile_directory: None,
            app_tools: false,
            inventory_events: false,
            structured_output: None,
            partial_text: None,
            image_run: false,
            early_reported: true,
            usage_readings: Vec::new(),
            auth_source: None,
            staging: None,
        };
        outcome.finish(&Writer::new(), &stop, None, deadline);
        // The resume of this chat finds its entry, and its claim is free.
        assert!(resume.confirm().is_ok());
        assert!(store.claim(ID, true, &stop, deadline).await.is_ok());
        fs::remove_dir_all(root).unwrap();
    }
}
