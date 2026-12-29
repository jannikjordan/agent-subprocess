//! The frames that wait for the writer, their credit and what overflow drops.

use super::events::{Finished, RunEvent};
use super::protocol::{MAX_CORE_FRAME, WRITER_QUEUE};
use crate::system::process::StopHandle;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Instant;

/// A frame waiting for the writer.
pub(super) enum Pending {
    Hello,
    Barrier(Value),
    Session(Value, SessionCapacity),
    Auth(
        Value,
        crate::account::host_auth::Progress,
        crate::system::process::Stop,
        Instant,
    ),
    Event(RunEvent),
}

pub(crate) enum SessionCapacity {
    Event,
    Report,
    // The newest context reading. It waits in a place of its own and never fails a turn.
    Context,
    // The identity after a reset. Never merged; its turn bounds how many wait.
    Identity,
    // At saturation one reserved slot carries the latest provider title.
    TitleUpdate,
    DrainEvent,
    Command(Arc<OwnedSemaphorePermit>),
    // Confirmed titles have independent permits, released after their writes.
    ConfirmedTitle(Arc<OwnedSemaphorePermit>),
    // The turn's terminal permit also covers its one start frame.
    TurnStart,
    TurnEnd(OwnedSemaphorePermit),
    ApprovalEnd(OwnedSemaphorePermit),
    // The start or end of a compaction; its place is free once written.
    Compaction(OwnedSemaphorePermit),
}

pub(super) struct EventCredit {
    pub(super) session_ref: String,
    pub(super) frames: usize,
    pub(super) bytes: usize,
    pub(super) used: usize,
    pub(super) ledger: VecDeque<(u64, usize)>,
    pub(super) draining: bool,
    pub(super) blocked_since: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Queue {
    pub(super) credit: Option<EventCredit>,
    pub(super) ordinary_count: usize,
    pub(super) close_id: Option<String>,
    pub(super) sealed: bool,
    pub(super) frames: VecDeque<Pending>,
    pub(super) commands: VecDeque<Pending>,
    pub(super) discard_at: Option<Instant>,
    pub(super) counts: [u64; 2],
    pub(super) notice: Option<Value>,
    pub(super) session_events: usize,
    /// The newest snapshot that arrived while the queue was full.
    pub(super) snapshot: Option<Pending>,
    pub(super) finished: Option<Finished>,
    #[cfg(debug_assertions)]
    pub(super) session_cleanup_complete: Option<bool>,
    pub(super) truncated: bool,
    /// No `finished` will come; stop after the queued frames.
    pub(super) closed: bool,
    pub(super) auth_output: Option<StopHandle>,
    pub(super) output_closed: bool,
}

impl Queue {
    /// Frames the queue takes before it parks snapshots: one slot of the
    /// bound stays free for the parked snapshot.
    const OPEN: usize = WRITER_QUEUE - 1;

    /// Set the `finished` frame of an operation that is no run, under `key`.
    pub(super) fn finish(&mut self, key: &str, value: Value) {
        self.finished = Some(Finished::Other(json!({"type": "finished", key: value})));
    }

    pub(super) fn full(&self) -> bool {
        self.frames.len() >= Self::OPEN || self.snapshot.is_some()
    }

    pub(super) fn next(&mut self) -> Option<Pending> {
        if let Some(command) = self.commands.pop_front() {
            return Some(command);
        }
        if self.discard_at.is_some_and(|at| Instant::now() >= at) {
            self.discard_at = None;
            self.discard_after_grace();
        }
        let frame = self.frames.pop_front();
        if matches!(frame, Some(Pending::Session(_, SessionCapacity::Event))) {
            self.session_events -= 1;
        }
        if self.frames.len() < Self::OPEN
            && let Some(snapshot) = self.snapshot.take()
        {
            self.frames.push_back(snapshot);
        }
        frame.or_else(|| self.frames.pop_front()).or_else(|| {
            let index = self.counts.iter().position(|&count| count > 0)?;
            let mut frame = self.notice.as_ref()?.clone();
            let reason = ["events_discarded", "updates_dropped"][index];
            frame["data"] =
                json!({"reason": reason, "count": std::mem::take(&mut self.counts[index])});
            Some(Pending::Session(frame, SessionCapacity::Report))
        })
    }

    pub(super) fn next_write(&mut self, sequence: u64) -> Option<Pending> {
        if self.commands.is_empty()
            && self.finished.is_some()
            && self.credit.as_ref().is_some_and(|credit| !credit.draining)
        {
            self.credit.as_mut().unwrap().draining = true;
            let result = match self.finished.as_ref().unwrap() {
                Finished::Other(finished) => finished["session"].clone(),
                Finished::Run { result, .. } => {
                    json!({"session_ref":result.run_id,"provider":result.provider,"status":if result.status == "succeeded" { "closed" } else { result.status },"error":result.error})
                }
            };
            return Some(Pending::Barrier(json!({
                "type":"commands_done", "session_ref":result["session_ref"],
                "provider":result["provider"], "last_sequence":sequence,
                "ordinary_count":self.ordinary_count, "close_id":self.close_id,
                "status":result["status"], "error_code":result["error"]["code"],
            })));
        }
        let pending = self.next()?;
        if let Pending::Session(frame, capacity) = &pending
            && frame["kind"] != "command_result"
            && !droppable(frame)
            && let Some(credit) = &mut self.credit
            && !credit.draining
        {
            let mut encoded = frame.clone();
            let Some(next_sequence) = sequence.checked_add(1) else {
                self.closed = true;
                return None;
            };
            encoded["sequence"] = json!(next_sequence);
            let size = serde_json::to_vec(&encoded).ok()?.len() + 1;
            if size > MAX_CORE_FRAME {
                self.closed = true;
                return None;
            }
            if credit.ledger.len() >= credit.frames || size > credit.bytes - credit.used {
                // A context reading is optional: it starts no deadline and
                // waits behind everything else.
                if matches!(capacity, SessionCapacity::Context) {
                    let behind = !self.frames.is_empty();
                    self.frames.push_back(pending);
                    return behind.then(|| self.next_write(sequence)).flatten();
                }
                credit.blocked_since.get_or_insert_with(Instant::now);
                if matches!(capacity, SessionCapacity::Event) {
                    self.session_events += 1;
                }
                self.frames.push_front(pending);
                return None;
            }
            credit.used += size;
            credit.ledger.push_back((sequence + 1, size));
            credit.blocked_since = None;
        }
        Some(pending)
    }

    fn discard_after_grace(&mut self) {
        // A newer provider title may be in an ordinary slot behind the reserved one.
        // Keep its position relative to confirmed renames and other protected frames.
        let latest_title = self.frames.iter().rposition(|pending| {
            matches!(pending, Pending::Session(frame,
                SessionCapacity::Event | SessionCapacity::DrainEvent | SessionCapacity::TitleUpdate)
                if frame["kind"] == "title")
        });
        for (index, pending) in std::mem::take(&mut self.frames).into_iter().enumerate() {
            match pending {
                Pending::Session(frame, _) if Some(index) == latest_title => {
                    self.frames
                        .push_back(Pending::Session(frame, SessionCapacity::TitleUpdate));
                }
                Pending::Session(
                    frame,
                    SessionCapacity::Event
                    | SessionCapacity::Report
                    | SessionCapacity::Context
                    | SessionCapacity::DrainEvent
                    | SessionCapacity::TitleUpdate,
                ) => self.count(&frame, false),
                pending => self.frames.push_back(pending),
            }
        }
        self.session_events = 0;
    }

    pub(super) fn count(&mut self, frame: &Value, updates: bool) {
        let index = usize::from(updates);
        self.counts[index] = self.counts[index].saturating_add(1);
        self.notice.get_or_insert_with(|| {
            json!({
                "type": "session_event", "kind": "notice", "turn_id": null,
                "session_ref": frame.get("session_ref").or_else(|| frame.get("run_id")), "provider": frame["provider"]
            })
        });
    }
}

pub(super) fn droppable(frame: &Value) -> bool {
    frame["type"] != "event"
        && droppable_kind(frame["kind"].as_str().unwrap_or_default(), &frame["data"])
}

pub(crate) fn droppable_kind(kind: &str, data: &Value) -> bool {
    matches!(kind, "answer_delta" | "approval_review_started")
        || (kind == "tool_call" && data["status"] == "updated")
}
