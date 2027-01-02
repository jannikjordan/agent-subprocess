//! The bounded stdout writer: what callers queue on it.

use crate::rules::sub_agents;
use super::events::{Finished, RunEvent, RunResult};
use super::frames::RunIdentity;
use super::output::write_frames;
use super::protocol::{MAX_CORE_FRAME, WRITER_QUEUE};
use super::queue::{EventCredit, Pending, Queue, SessionCapacity, droppable};
use crate::providers::EventKind;
use crate::rules::run_rules::{COMPACTION_PLACES, EVENT_WINDOW_BYTES, EVENT_WINDOW_FRAMES, TITLE_PERMITS};
use crate::system::process::{StopHandle, StopReason};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// Validate the same negotiated bounds for activation and request admission.
pub(crate) fn validate_event_window(window: &Value) -> Result<(usize, usize), ()> {
    let frames = window
        .get("frames")
        .and_then(Value::as_u64)
        .filter(|n| (1..=EVENT_WINDOW_FRAMES as u64).contains(n))
        .ok_or(())?;
    let bytes = window
        .get("bytes")
        .and_then(Value::as_u64)
        .filter(|n| (MAX_CORE_FRAME as u64..=EVENT_WINDOW_BYTES as u64).contains(n))
        .ok_or(())?;
    Ok((frames as usize, bytes as usize))
}

/// The bounded stdout writer.
///
/// It holds at most [`WRITER_QUEUE`] live frames. When full it drops further
/// `activity`, `report` and `answer_delta` frames, keeps the newest `answer_snapshot`
/// and always has room for `finished`, which then carries `truncated: true`.
/// Ends of turns the CLI started that may wait to be written.
const CLI_TURN_PLACES: usize = 16;

/// Sequence numbers are assigned when a frame is written, so they stay
/// contiguous among the frames the SDK receives.
#[derive(Clone)]
pub struct Writer {
    pub(super) shared: Arc<(Mutex<Queue>, Condvar)>,
    pub(super) command_slots: Arc<Semaphore>,
    pub(super) turn_slots: Arc<Semaphore>,
    cli_slots: Arc<Semaphore>,
    approval_slots: Arc<Semaphore>,
    agent_slots: Arc<Semaphore>,
    compaction_slots: Arc<Semaphore>,
    tree_slots: Arc<Semaphore>,
    close_slot: Arc<Semaphore>,
    pub(super) title_slots: Arc<Semaphore>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new((Mutex::new(Queue::default()), Condvar::new())),
            command_slots: Arc::new(Semaphore::new(WRITER_QUEUE)),
            turn_slots: Arc::new(Semaphore::new(1)),
            cli_slots: Arc::new(Semaphore::new(CLI_TURN_PLACES)),
            approval_slots: Arc::new(Semaphore::new(WRITER_QUEUE)),
            agent_slots: Arc::new(Semaphore::new(sub_agents::EXECUTION_PLACES)),
            compaction_slots: Arc::new(Semaphore::new(COMPACTION_PLACES)),
            tree_slots: Arc::new(Semaphore::new(sub_agents::TREE_PLACES)),
            close_slot: Arc::new(Semaphore::new(1)),
            title_slots: Arc::new(Semaphore::new(TITLE_PERMITS)),
        }
    }

    /// Activate credit before publishing any session output.
    pub(crate) fn configure_event_window(
        &self,
        id: &str,
        request: &Map<String, Value>,
    ) -> Result<(), ()> {
        let Some(window) = request.get("event_window") else {
            return Ok(());
        };
        let (frames, bytes) = validate_event_window(window)?;
        self.with_queue(|queue| {
            if queue.credit.is_none() {
                queue.credit = Some(EventCredit {
                    session_ref: id.to_owned(),
                    frames,
                    bytes,
                    used: 0,
                    ledger: VecDeque::new(),
                    draining: false,
                    blocked_since: None,
                });
            }
        });
        Ok(())
    }

    /// Retire exactly the acknowledged FIFO prefix, independently of command admission.
    pub(super) fn acknowledge(&self, id: &str, through: u64) -> Result<(), ()> {
        let mut result = Err(());
        self.with_queue(|queue| {
            let Some(credit) = &mut queue.credit else {
                return;
            };
            if credit.session_ref != id {
                return;
            }
            let Some(index) = credit.ledger.iter().position(|(seq, _)| *seq == through) else {
                return;
            };
            for _ in 0..=index {
                credit.used -= credit.ledger.pop_front().unwrap().1;
            }
            credit.blocked_since = None;
            result = Ok(());
        });
        result
    }

    #[cfg(test)]
    pub(crate) fn select_credit_for_test(&self, sequence: u64) -> bool {
        self.next_credit_frame_for_test(sequence).is_some()
    }

    #[cfg(test)]
    pub(crate) fn next_credit_frame_for_test(&self, sequence: u64) -> Option<Value> {
        match self.shared.0.lock().unwrap().next_write(sequence)? {
            Pending::Session(mut frame, _) => {
                frame["sequence"] = json!(sequence + 1);
                Some(frame)
            }
            Pending::Barrier(frame) => Some(frame),
            _ => panic!("expected a session frame"),
        }
    }

    pub(crate) fn credit_deadline(&self) -> Option<Instant> {
        self.shared
            .0
            .lock()
            .unwrap()
            .credit
            .as_ref()?
            .blocked_since
            .map(|at| at + std::time::Duration::from_secs(30))
    }

    pub(crate) fn admit_command(&self, id: &str, priority: bool) {
        self.with_queue(|queue| {
            if priority {
                queue.close_id = Some(id.to_owned());
            } else {
                queue.ordinary_count += 1;
            }
        });
    }

    pub(crate) fn event_credit_enabled(&self) -> bool {
        self.shared.0.lock().unwrap().credit.is_some()
    }

    pub(crate) fn title_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.title_slots).try_acquire_owned().ok()
    }

    /// Reserve capacity for the internal one-turn prompt.
    pub(crate) fn reserve_command_slot(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.command_slots).try_acquire_owned().unwrap()
    }

    #[cfg(test)]
    pub(crate) fn command_slots_for_test(&self) -> OwnedSemaphorePermit {
        self.reserve_command_slot()
    }

    #[cfg(test)]
    pub(crate) fn take_session_event(&self) -> Option<Value> {
        match self.shared.0.lock().unwrap().next()? {
            Pending::Session(frame, _) => Some(frame),
            _ => panic!("expected session event"),
        }
    }

    #[cfg(test)]
    pub(crate) fn take_event_for_one_turn_test(&self) -> Option<Value> {
        match self.shared.0.lock().unwrap().next()? {
            Pending::Event(RunEvent::Plain(kind, text)) => {
                Some(json!({"kind":kind.name(),"text":text}))
            }
            Pending::Event(RunEvent::Usage(summary)) => {
                Some(json!({"kind":"usage","usage_summary":summary}))
            }
            Pending::Event(RunEvent::ToolInventory(inventory)) => {
                Some(json!({"kind":"tool_inventory","tool_inventory":inventory}))
            }
            Pending::Event(RunEvent::AppTool(tool)) => {
                Some(json!({"kind":"app_tool","app_tool":tool}))
            }
            Pending::Session(frame, _) => Some(frame),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn take_finished_for_test(&self) -> Option<Value> {
        let frame = self.shared.0.lock().unwrap().finished.take()?;
        // Only the queue-inspection tests use this view. The wire can carry
        // exact numbers that this Value representation would round.
        Some(serde_json::from_slice(&serde_json::to_vec(&frame).unwrap()).unwrap())
    }

    /// Start the writer thread. The returned handle finishes when
    /// `finished` was written or stdout failed.
    pub fn start(
        identity: Arc<Mutex<Option<RunIdentity>>>,
    ) -> io::Result<(Self, std::thread::JoinHandle<()>)> {
        Self::start_sink(identity, || io::stdout().lock())
    }

    /// Run the real writer against a sink created on its output thread.
    pub(crate) fn start_sink<W: Write>(
        identity: Arc<Mutex<Option<RunIdentity>>>,
        sink: impl FnOnce() -> W + Send + 'static,
    ) -> io::Result<(Self, std::thread::JoinHandle<()>)> {
        let writer = Self::new();
        let shared = Arc::clone(&writer.shared);
        let command_slots = Arc::clone(&writer.command_slots);
        let thread = std::thread::Builder::new()
            .name("stdout".to_owned())
            .spawn(move || {
                write_frames(&mut sink(), &shared, &identity);
                let auth = {
                    let mut queue = shared
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    queue.output_closed = true;
                    queue.auth_output.take()
                };
                if let Some(stop) = auth {
                    stop.request(StopReason::Cancel);
                }
                command_slots.close();
            })?;
        writer.push_hello();
        Ok((writer, thread))
    }

    fn with_queue(&self, change: impl FnOnce(&mut Queue)) {
        let (lock, ready) = &*self.shared;
        change(
            &mut lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        ready.notify_one();
    }

    fn push_hello(&self) {
        self.with_queue(|queue| queue.frames.push_back(Pending::Hello));
    }

    /// Queue the answer to a `check` or `feature_status` frame.
    pub(crate) fn answer(&self, frame: Value) {
        self.with_queue(|queue| queue.frames.push_back(Pending::Barrier(frame)));
    }

    /// Queue a live event, dropping it under the overflow policy.
    pub(crate) fn event(&self, event: RunEvent) {
        self.with_queue(|queue| {
            if !queue.full() || matches!(event, RunEvent::Plain(EventKind::Started, _)) {
                queue.frames.push_back(Pending::Event(event));
            } else if matches!(event, RunEvent::Plain(EventKind::AnswerSnapshot, _)) {
                if queue.snapshot.replace(Pending::Event(event)).is_some() {
                    queue.truncated = true;
                }
            } else {
                queue.truncated = true;
            }
        });
    }

    /// What a run left on a writer that nothing reads: its result, and whether
    /// it reported a tool at work.
    pub(crate) fn take_run(&self) -> (Option<Box<RunResult>>, bool) {
        let mut left = (None, false);
        self.with_queue(|queue| {
            left.1 = queue.frames.iter().any(|frame| {
                matches!(frame, Pending::Event(RunEvent::Plain(EventKind::Activity, Some(activity)))
                    if activity == "tool_started")
            });
            if let Some(Finished::Run { result, .. }) = queue.finished.take() {
                left.0 = Some(result);
            }
        });
        left
    }

    /// Queue the run's `finished` frame. `truncated` is added on write.
    pub fn finish_run(&self, result: RunResult) {
        #[cfg(test)]
        let _ = crate::run_test_hooks::BEFORE_FINISHED.try_with(|check| check());
        self.with_queue(|queue| {
            queue.finished = Some(Finished::Run {
                result: Box::new(result),
                truncated: false,
            });
        });
    }

    /// Reserve a result slot before reading a command.
    pub(crate) async fn command_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.command_slots).acquire_owned().await.ok()
    }

    pub(crate) fn turn_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.turn_slots).try_acquire_owned().ok()
    }

    /// The places for the start and the end of one compaction.
    pub(crate) fn compaction_places(&self) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        let place = || Arc::clone(&self.compaction_slots).try_acquire_owned().ok();
        Some((place()?, place()?))
    }

    /// The places for the ends of turns the CLI started by itself.
    pub(crate) fn cli_places(&self) -> Arc<Semaphore> {
        Arc::clone(&self.cli_slots)
    }

    /// The place for the end of one execution of a sub-agent.
    pub(crate) fn agent_place(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.agent_slots).try_acquire_owned().ok()
    }

    /// The place for the end of one tree of sub-agents.
    pub(crate) fn tree_place(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.tree_slots).try_acquire_owned().ok()
    }

    pub(crate) fn approval_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.approval_slots).try_acquire_owned().ok()
    }

    pub(crate) fn close_slot(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.close_slot)
            .try_acquire_owned()
            .expect("only the first close uses this slot")
    }

    pub(crate) fn session_event(&self, frame: Value, capacity: SessionCapacity) -> bool {
        let mut delivered = true;
        self.with_queue(|queue| {
            if queue.sealed && matches!(capacity, SessionCapacity::Command(_)) {
                delivered = false;
                return;
            }
            let capacity = match capacity {
                SessionCapacity::TitleUpdate if queue.session_events < WRITER_QUEUE => {
                    SessionCapacity::Event
                }
                capacity => capacity,
            };
            match capacity {
                SessionCapacity::Event if queue.session_events == WRITER_QUEUE => {
                    if frame["type"] != "event" {
                        queue.count(&frame, droppable(&frame));
                    }
                    delivered = droppable(&frame);
                    return;
                }
                SessionCapacity::Event => queue.session_events += 1,
                SessionCapacity::Report => queue.frames.retain(|pending| {
                    !matches!(pending, Pending::Session(_, SessionCapacity::Report))
                }),
                // A new identity also ends what the old session still has to report.
                SessionCapacity::Context | SessionCapacity::Identity => queue.frames.retain(|pending| {
                    !matches!(pending, Pending::Session(_, SessionCapacity::Context))
                }),
                SessionCapacity::TitleUpdate => {
                    let reserved = queue.frames.iter().position(|pending| {
                        matches!(pending, Pending::Session(_, SessionCapacity::TitleUpdate))
                    });
                    if let Some(index) = reserved
                        && let Some(Pending::Session(previous, _)) = queue.frames.remove(index)
                    {
                        queue.count(&previous, false);
                    }
                }
                SessionCapacity::Command(_) => {
                    queue.commands.push_back(Pending::Session(frame, capacity));
                    return;
                }
                _ => {}
            }
            queue.frames.push_back(Pending::Session(frame, capacity));
        });
        delivered
    }

    pub(crate) fn discard_session_events_after(&self, deadline: Instant) {
        self.with_queue(|queue| queue.discard_at = Some(deadline));
    }

    pub(crate) fn count_session_discard(&self, frame: &Value) {
        self.with_queue(|queue| queue.count(frame, droppable(frame)));
    }

    pub(crate) fn finish_session(&self, result: Value) {
        self.with_queue(|queue| {
            queue.sealed = true;
            let frame = json!({ "type": "finished", "session": result });
            #[cfg(debug_assertions)]
            let frame = if let Some(complete) = queue.session_cleanup_complete {
                // Snapshot at publication. The held reader may see the frame
                // only after cleanup has completed.
                let mut frame = frame;
                frame["x_test_cleanup_complete"] = json!(complete);
                frame
            } else {
                frame
            };
            queue.finished = Some(Finished::Other(frame));
        });
    }

    #[cfg(debug_assertions)]
    pub(crate) fn observe_session_cleanup(&self, complete: bool) {
        self.with_queue(|queue| queue.session_cleanup_complete = Some(complete));
    }

    /// Whether nothing further comes and the queued frames are to be written.
    pub(crate) fn is_closing(&self) -> bool {
        let (lock, _) = &*self.shared;
        lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner).closed
    }

    /// Stop after the queued frames without a `finished` frame.
    pub fn close(&self) {
        self.with_queue(|queue| queue.closed = true);
    }

    pub(crate) fn monitor_auth_output(&self, stop: StopHandle) {
        self.with_queue(|queue| {
            if queue.output_closed {
                stop.request(StopReason::Cancel);
            } else {
                queue.auth_output = Some(stop);
            }
        });
    }

    pub(crate) fn auth_event(
        &self,
        identity: Value,
        progress: crate::account::host_auth::Progress,
        stop: crate::system::process::Stop,
        deadline: Instant,
    ) -> bool {
        let mut delivered = false;
        self.with_queue(|queue| {
            if !queue.full()
                && !queue.output_closed
                && (matches!(progress, crate::account::host_auth::Progress::Gui)
                    || !stop.is_set() && Instant::now() < deadline)
            {
                queue
                    .frames
                    .push_back(Pending::Auth(identity, progress, stop, deadline));
                delivered = true;
            }
        });
        delivered
    }

    pub(crate) fn finish_auth(&self, result: Value) {
        self.with_queue(|queue| {
            queue.auth_output = None;
            if result["outcome"] == "timed_out" {
                queue.frames.retain(|frame| !matches!(frame, Pending::Auth(_, progress, ..) if progress.is_challenge()));
            }
            queue.finish("auth", result);
        });
    }

    pub(crate) fn finish_trust(&self, result: Value) {
        self.finish_with("workspace_trust", result);
    }

    pub(crate) fn finish_update(&self, result: Value) {
        self.finish_with("cli_update", result);
    }

    pub(crate) fn finish_self_test(&self, result: Value) {
        self.finish_with("self_test", result);
    }

    pub(crate) fn finish_chat(&self, result: Value) {
        self.finish_with("chat_change", result);
    }

    pub(crate) fn finish_install(&self, result: Value) {
        self.finish_with("install_cli", result);
    }

    /// Queue the inventory's `finished` frame.
    pub fn finish_inventory(&self, providers: Vec<Value>) {
        self.finish_with("providers", Value::Array(providers));
    }

    /// Queue the `finished` frame of an operation that is no run.
    fn finish_with(&self, key: &str, value: Value) {
        self.with_queue(|queue| queue.finish(key, value));
    }
}
