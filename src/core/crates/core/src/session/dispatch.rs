//! Writing an approval reply to the provider, and withdrawing requests.

use super::*;
use tokio::time::Sleep;

pub(crate) enum ApprovalWrite<'a> {
    Reply(&'a approval::Reply),
    Complete { cancel: bool },
    Abandon,
}

pub(super) struct WritingApproval {
    pub(super) instance: u64,
    pub(super) replacement: Option<tokio::sync::oneshot::Sender<Result<()>>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Replacement {
    Vacant,
    Retired,
    Delivered,
}

#[cfg_attr(not(debug_assertions), allow(dead_code))]
impl ProviderEvents {
    // The closure applies the reply to this instance at the provider's input
    // boundary. A writer must never reinterpret the reply using a reused ID.
    pub(crate) async fn dispatch(
        &self,
        dispatch: approval::Dispatch,
        apply: impl FnOnce(&approval::Reply) -> Result<()>,
    ) -> Result<()> {
        let mut apply = Some(apply);
        self.dispatch_when_written(dispatch, |_, step| {
            Poll::Ready(match step {
                ApprovalWrite::Reply(reply) => apply.take().expect("dispatch applies once")(reply),
                _ => Ok(()),
            })
        })
        .await
    }

    /// Validate again on each write poll, while holding the same gate as withdrawal.
    pub(crate) async fn dispatch_when_written(
        &self,
        dispatch: approval::Dispatch,
        mut write: impl FnMut(&mut std::task::Context<'_>, ApprovalWrite<'_>) -> Poll<Result<()>>,
    ) -> Result<()> {
        use approval::Outcome;
        let permit = self.events.reserve().await.map_err(|_| provider_exit())?;
        let instance = dispatch.reply.key.instance;
        let mut changes = self.approval_changes();
        let mut close_signal = self.close.clone();
        let mut stop_seen = false;
        let mut deadline = dispatch.deadline;
        let mut refusal_timer = None;
        let (outcome, result) = {
            let writing = std::future::poll_fn(|cx| {
                let mut state = self.gate.lock().unwrap();
                let close = self.close.borrow();
                self.stop.with_reason(|stop| {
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
                            let reason = if state.draining || stop.is_some() || close.is_some() {
                                "draining"
                            } else if expired {
                                "timed_out"
                            } else if dispatch.reason == "answered"
                                && (state.closed(&reply.key)
                                    || !state.live[index].accepts(reply))
                            {
                                "turn_ended"
                            } else {
                                dispatch.reason
                            };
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
                            let refusal_expired = refusing && {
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
                                Instant::now() >= timer.deadline()
                                    || timer.as_mut().poll(cx).is_ready()
                            };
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
                                state.live.swap_remove(index);
                                if let Some(ticket) = reply.key.ticket {
                                    state.ledger.answered(ticket, false);
                                }
                                state.stop_turn_grants(&reply.key);
                                state.approvals_changed.send_replace(());
                                return Poll::Ready((Outcome::Unwritable(reason), Err(failure)));
                            }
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
                                Outcome::PlanAccepted(mode)
                            } else {
                                Outcome::Applied(reason, reply.decision.clone())
                            }
                        }
                    };
                    Poll::Ready((outcome, Ok(())))
                })
            });
            tokio::pin!(writing);
            loop {
                tokio::select! {
                    result = &mut writing => break result,
                    Ok(()) = changes.changed() => {},
                    Ok(()) = close_signal.changed() => {},
                    () = self.stop.wait(), if !stop_seen => stop_seen = true,
                    () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => deadline = None,
                }
            }
        };
        self.settle_write(permit, instance, &dispatch, outcome, result, refusal_timer, changes, write)
            .await
    }

    /// Wait for the receipt of a submitted reply, or abandon it, and report the
    /// outcome to the driver once.
    #[allow(clippy::too_many_arguments)]
    async fn settle_write(
        &self,
        permit: mpsc::Permit<'_, ProviderEvent>,
        instance: u64,
        dispatch: &approval::Dispatch,
        mut outcome: approval::Outcome,
        mut result: Result<()>,
        refusal_timer: Option<Pin<Box<Sleep>>>,
        mut changes: watch::Receiver<()>,
        mut write: impl FnMut(&mut std::task::Context<'_>, ApprovalWrite<'_>) -> Poll<Result<()>>,
    ) -> Result<()> {
        use approval::Outcome;
        let applied = match outcome {
            Outcome::Applied(reason, _) => Some(reason),
            Outcome::PlanAccepted(_) => Some("answered"),
            _ => None,
        };
        if let Some(reason) = applied {
            let completion_deadline = refusal_timer
                .as_ref()
                .map(|timer| timer.deadline())
                .or(dispatch.deadline);
            // The complete frame has reached the native write call. On Windows,
            // the pipe may still be completing that write in the kernel.
            let reuse = async {
                loop {
                    if self
                        .gate
                        .lock()
                        .unwrap()
                        .writing
                        .as_ref()
                        .is_some_and(|write| {
                            write.instance == instance && write.replacement.is_some()
                        })
                    {
                        return;
                    }
                    let _ = changes.changed().await;
                }
            };
            let completed = tokio::select! {
                biased;
                result = std::future::poll_fn(|cx| write(cx, ApprovalWrite::Complete { cancel: false })) => Some(result),
                () = reuse => None,
                () = sleep_until(completion_deadline.unwrap_or_else(Instant::now)), if completion_deadline.is_some() => None,
            };
            result = match completed {
                Some(result) => result,
                // CancelIoEx can lose to completion. The native write result
                // still decides which receipt the SDK sees.
                None => tokio::time::timeout(
                    CLOSE_GRACE / 2,
                    std::future::poll_fn(|cx| write(cx, ApprovalWrite::Complete { cancel: true })),
                )
                .await
                .unwrap_or_else(|_| Err(Failure::timeout())),
            };
            if result.is_err() {
                let _ = tokio::time::timeout(
                    CLOSE_GRACE / 2,
                    std::future::poll_fn(|cx| write(cx, ApprovalWrite::Abandon)),
                )
                .await;
            }
            let mut state = self.gate.lock().unwrap();
            let replacement = state.writing.take().and_then(|write| write.replacement);
            if result.is_err() {
                state.stop_turn_grants(&dispatch.reply.key);
                outcome = if replacement.is_some() {
                    Outcome::Replaced
                } else {
                    Outcome::Unwritable(reason)
                };
            }
            state.live.retain(|live| live.key.instance != instance);
            permit.send(ProviderEvent::ApprovalDispatched(instance, outcome));
            if let Some(replacement) = replacement {
                let _ = replacement.send(result.clone());
            }
            state.approvals_changed.send_replace(());
        } else {
            let closed = tokio::time::timeout(
                CLOSE_GRACE / 2,
                std::future::poll_fn(|cx| write(cx, ApprovalWrite::Abandon)),
            )
            .await
            .unwrap_or_else(|_| Err(Failure::timeout()));
            result = result.and(closed);
            permit.send(ProviderEvent::ApprovalDispatched(instance, outcome));
        }
        result
    }

    /// Withdraw matching requests before waiting to publish their events.
    pub(crate) async fn withdraw_requests(
        &self,
        generation: u64,
        matches: impl Fn(&str) -> bool,
    ) -> Result<Vec<String>> {
        let (withdrawn, _) = self
            .withdraw_matching(generation, matches, false)
            .await?;
        Ok(withdrawn)
    }

    /// Retire an earlier native ID and wait for any submitted write's receipt.
    pub(crate) async fn replace_request(&self, generation: u64, id: &str) -> Result<Replacement> {
        let (withdrawn, delivered) = self
            .withdraw_matching(generation, |request| request == id, true)
            .await?;
        Ok(if delivered {
            Replacement::Delivered
        } else if withdrawn.is_empty() {
            Replacement::Vacant
        } else {
            Replacement::Retired
        })
    }

    async fn withdraw_matching(
        &self,
        generation: u64,
        matches: impl Fn(&str) -> bool,
        replacing: bool,
    ) -> Result<(Vec<String>, bool)> {
        let (withdrawn, replacement) = {
            let mut state = self.gate.lock().unwrap();
            let writing = state.writing.as_ref().map(|write| write.instance);
            let matched =
                |key: &approval::Key| key.generation == generation && matches(&key.request);
            let in_flight = replacing
                && state
                    .live
                    .iter()
                    .any(|key| Some(key.key.instance) == writing && matched(&key.key));
            let replacement = if in_flight {
                let write = state.writing.as_mut().expect("matching submitted write");
                if write.replacement.is_some() {
                    return Err(Failure::protocol(
                        "The provider repeated a pending replacement.",
                    ));
                }
                let (done, wait) = tokio::sync::oneshot::channel();
                write.replacement = Some(done);
                Some(wait)
            } else {
                None
            };
            let withdrawn: Vec<_> = state
                .live
                .extract_if(.., |key| {
                    Some(key.key.instance) != writing && matched(&key.key)
                })
                .collect();
            if !withdrawn.is_empty() || replacement.is_some() {
                state.approvals_changed.send_replace(());
            }
            (withdrawn, replacement)
        };
        let mut requests = Vec::with_capacity(withdrawn.len());
        for key in withdrawn {
            requests.push(key.key.request.clone());
            self.events
                .send(ProviderEvent::Withdraw(key.key))
                .await
                .map_err(|_| provider_exit())?;
        }
        let delivered = if let Some(done) = replacement {
            done.await.map_err(|_| provider_exit())??;
            true
        } else {
            false
        };
        Ok((requests, delivered))
    }
}
