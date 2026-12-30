//! One poll of a reply's write, under the gate that withdrawal also takes.

use super::*;
use tokio::time::Sleep;

/// Write the reply of a dispatch, or the refusal that replaces it, as far as it
/// goes. `closing` says that the session takes no more answers.
pub(super) fn attempt_reply(
    state: &mut ProviderState,
    dispatch: &approval::Dispatch,
    closing: bool,
    cx: &mut std::task::Context<'_>,
    refusal_timer: &mut Option<Pin<Box<Sleep>>>,
    write: &mut impl FnMut(&mut std::task::Context<'_>, ApprovalWrite<'_>) -> Poll<Result<()>>,
) -> Poll<(approval::Outcome, Result<()>)> {
    use approval::Outcome;
    let reply = &dispatch.reply;
    let outcome = match state
        .live
        .iter()
        .position(|live| live.key.same_native(&reply.key))
    {
        None => Outcome::Gone,
        Some(index) if state.live[index].key != reply.key => Outcome::Replaced,
        Some(index) => {
            let expired = dispatch.deadline.is_some_and(|at| Instant::now() >= at);
            let reason = reply_reason(state, index, dispatch, closing, expired);
            let refusal;
            let reply = if reason == "answered" {
                reply
            } else {
                refusal = approval::Reply {
                    key: reply.key.clone(),
                    decision: state.live[index].refusal().to_owned(),
                    fields: Map::new(),
                    credit: None,
                };
                &refusal
            };
            // Denial must settle even when legacy chat has no timer.
            let refusing = reason != "answered"
                || matches!(reply.decision.as_str(), "deny" | "decline" | "cancel");
            let refusal_expired = refusing && refusal_overdue(cx, refusal_timer, reason);
            let attempt = if refusal_expired {
                Poll::Ready(Err(Failure::timeout()))
            } else {
                write(cx, ApprovalWrite::Reply(reply))
            };
            let written = match attempt {
                Poll::Pending if expired && !refusing => Err(Failure::timeout()),
                Poll::Pending => return Poll::Pending,
                Poll::Ready(result) => result,
            };
            if let Err(failure) = written {
                drop_unwritable(state, index, &reply.key);
                return Poll::Ready((Outcome::Unwritable(reason), Err(failure)));
            }
            record_written(state, dispatch.reply.key.instance, reply, reason)
        }
    };
    Poll::Ready((outcome, Ok(())))
}

/// Why the reply goes out as it does: "answered" keeps the caller's decision.
fn reply_reason(
    state: &ProviderState,
    index: usize,
    dispatch: &approval::Dispatch,
    closing: bool,
    expired: bool,
) -> &'static str {
    let reply = &dispatch.reply;
    if state.draining || closing {
        "draining"
    } else if expired {
        "timed_out"
    } else if dispatch.reason == "answered"
        && (state.closed(&reply.key) || !state.live[index].accepts(reply))
    {
        "turn_ended"
    } else {
        dispatch.reason
    }
}

/// Whether the budget for writing a refusal is used up. It starts at the first attempt.
fn refusal_overdue(
    cx: &mut std::task::Context<'_>,
    refusal_timer: &mut Option<Pin<Box<Sleep>>>,
    reason: &str,
) -> bool {
    let timer = refusal_timer.get_or_insert_with(|| {
        Box::pin(sleep(if reason == "timed_out" {
            APPROVAL_REFUSAL_WRITE_TIMEOUT
        } else {
            CONTROL_TIMEOUT
        }))
    });
    if reason == "timed_out" {
        let cutoff = Instant::now() + APPROVAL_REFUSAL_WRITE_TIMEOUT;
        if cutoff < timer.deadline() {
            timer.as_mut().reset(cutoff);
        }
    }
    Instant::now() >= timer.deadline() || timer.as_mut().poll(cx).is_ready()
}

/// The provider never got the reply: the request and its turn's grants are gone.
fn drop_unwritable(state: &mut ProviderState, index: usize, key: &approval::Key) {
    state.live.swap_remove(index);
    if let Some(ticket) = key.ticket {
        state.ledger.answered(ticket, false);
    }
    state.stop_turn_grants(key);
    state.approvals_changed.send_replace(());
}

/// What a written reply changes before the CLI can act on it.
fn record_written(
    state: &mut ProviderState,
    instance: u64,
    reply: &approval::Reply,
    reason: &'static str,
) -> approval::Outcome {
    state.writing = Some(WritingApproval {
        instance,
        replacement: None,
    });
    let next_mode = reply.plan_exit_mode();
    let ends = reply.decision == "cancel" || next_mode.is_some();
    if let Some(ticket) = reply.key.ticket {
        // Before the CLI can use the ID again.
        state.ledger.answered(ticket, ends);
    }
    if ends {
        // Freeze the old turn before another reply can reach stdin.
        // The reopen still requires the completed write receipt.
        state.end_authority(&reply.key);
    }
    if next_mode.is_some() {
        // An accepted plan replaces the CLI process.
        state.ledger.process_ended();
    }
    if let Some(mode) = next_mode {
        approval::Outcome::PlanAccepted(mode)
    } else {
        approval::Outcome::Applied(reason, reply.decision.clone())
    }
}
