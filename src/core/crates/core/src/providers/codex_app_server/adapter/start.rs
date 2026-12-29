//! How a turn starts: the store is checked first, then one request goes out.

use super::*;
use crate::base::time::at;
use tokio::sync::watch;

impl<'a> Connection<'a> {
    /// Start a message, or a compaction when there is none. Returns the turn,
    /// unless it was stopped before its request went out, and whether the
    /// session was closed meanwhile.
    pub(super) async fn start_turn(
        &mut self,
        id: u64,
        text: Option<String>,
        controls: &mut mpsc::Receiver<Control>,
        store: &Store,
        approval_changes: &mut watch::Receiver<()>,
    ) -> Result<(Option<Turn>, bool)> {
        let home = self.home.clone();
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        let checked = Self::verify_store(&home, store, hook_label!("store-send"), deadline);
        tokio::pin!(checked);
        let mut closing = false;
        let mut title = None;
        let send = loop {
            process::check_deadline(deadline)?;
            let place_by = self.events.ledger(|ledger| ledger.deadline());
            tokio::select! {
                biased;
                Ok(()) = approval_changes.changed() => {}
                // A request that waits for its record is decided now.
                () = at(place_by) => {
                    self.events.send(ProviderEvent::AgentsChanged).await?;
                }
                control = controls.recv() => match control {
                    Some(Control::Close) | None => {
                        self.refuse_asked();
                        closing = true;
                        break false;
                    }
                    Some(Control::Interrupt(turn)) if turn == id => {
                        self.events.send(ProviderEvent::Interrupted(id)).await?;
                        break false;
                    }
                    Some(Control::SetTitle(name)) => title = Some(name),
                    // A sub-agent can still ask and be stopped.
                    Some(Control::Approval(dispatch)) => self.reply(dispatch)?,
                    Some(Control::Interrupt(_)) => {}
                    _ => return Err(unexpected_control().into()),
                },
                incoming = self.receive("before turn/start") => {
                    self.handle(incoming?, None).await?;
                    if self.drifted() { break false; }
                },
                result = &mut checked => {
                    result?;
                    break true;
                }
            }
            self.sweep(None).await?;
        };
        // Asked at dispatch: the history can run out while the store is checked.
        let forgotten = self.known.refusal().filter(|_| send && text.is_none());
        let turn = match forgotten {
            Some(refusal) => {
                self.events.send(ProviderEvent::TurnFailure(id, refusal)).await?;
                self.events.send(ProviderEvent::Finished(id, "failed")).await?;
                None
            }
            None if send => Some(self.request_turn(id, text)?),
            None => None,
        };
        if let Some(title) = title.filter(|_| !closing && !self.drifted()) {
            self.rename(title)?;
        }
        Ok((turn, closing))
    }

    fn request_turn(&mut self, id: u64, text: Option<String>) -> Result<Turn> {
        let events = Arc::clone(self.events);
        let (requested, sent) = match text {
            Some(text) => {
                let params = json!({
                    "threadId": self.thread,
                    "input": [{"type":"text", "text":text}],
                });
                (None, self.writer.turn_start(params, events, id))
            }
            None => {
                let params = json!({"threadId": self.thread});
                (Some(Requested::default()), self.writer.compaction_start(params, events, id))
            }
        };
        let (start, revoked) = sent.map_err(write_failure)?;
        let message = requested.is_none();
        let usage = (message && self.events.collect_usage).then(|| {
            let baseline = self.resume_usage.take()
                .map_or(self.empty_baseline, |resume| resume.totals.final_totals());
            ThreadUsage::new(baseline)
        });
        if message {
            self.interactive_usage.start();
        }
        Ok(Turn {
            id, start: Some(start), start_by: Some(control_deadline(hook_label!("codex-turn-start"))),
            revoked: Some(revoked),
            usage,
            requested,
            ..Turn::default()
        })
    }
}
