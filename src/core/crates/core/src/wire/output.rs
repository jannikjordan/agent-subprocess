//! The stdout writer thread: one queued frame to one line.

use super::events::Finished;
use super::frames::RunIdentity;
use super::protocol::{FEATURES, MAX_CORE_FRAME, PROTOCOL};
use super::queue::{Pending, Queue, SessionCapacity};
use crate::account::host_auth::Progress;
use crate::base::failure::Failure;
use crate::rules::run_rules::RECEIPT_BYTES;
use crate::system::process::Stop;
use serde::ser::Serialize;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::sync::{Condvar, Mutex};
use tokio::time::Instant;

fn hello() -> Value {
    json!({
        "type": "hello",
        "protocol": PROTOCOL,
        "core_version": env!("CARGO_PKG_VERSION"),
        "features": FEATURES,
    })
}

/// The next frame or result to write, waiting until there is one. None once
/// the queue closed without a result, and (None, None) for a keepalive.
fn next_write(
    shared: &(Mutex<Queue>, Condvar),
    sequence: u64,
) -> Option<(Option<Pending>, Option<Finished>)> {
    let (lock, ready) = shared;
    let mut queue = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if let Some(pending) = queue.next_write(sequence) {
            return Some((Some(pending), None));
        }
        if queue.frames.is_empty()
            && queue.commands.is_empty()
            && let Some(mut finished) = queue.finished.take()
        {
            if let Finished::Run { truncated, .. } = &mut finished {
                *truncated = queue.truncated;
            }
            return Some((None, Some(finished)));
        }
        if queue.closed {
            return None;
        }
        if queue.auth_output.is_some() {
            let (guard, waited) = ready
                .wait_timeout(queue, std::time::Duration::from_millis(250))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue = guard;
            if waited.timed_out() && queue.auth_output.is_some() && queue.frames.is_empty()
            {
                return Some((None, None));
            }
            continue;
        }
        queue = if let Some(deadline) = queue.discard_at {
            ready
                .wait_timeout(queue, deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0
        } else {
            ready
                .wait(queue)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
    }
}

/// Give a session frame its number and check that its receipt fits. None when
/// the writer has to end.
fn numbered(
    mut frame: Value,
    shared: &(Mutex<Queue>, Condvar),
    sequence: &mut u64,
) -> Option<Value> {
    *sequence = sequence.checked_add(1)?;
    frame["sequence"] = json!(*sequence);
    if frame["kind"] == "command_result" {
        let negotiated = shared.0.lock().unwrap().credit.is_some();
        if negotiated
            && serde_json::to_vec(&frame).map_or(true, |v| v.len() + 1 > RECEIPT_BYTES)
        {
            if frame["data"]["outcome"] == "rejected" {
                frame["data"]["error"]["message"] = json!("The command was rejected.");
            }
            if serde_json::to_vec(&frame).map_or(true, |v| v.len() + 1 > RECEIPT_BYTES) {
                return None;
            }
        }
    }
    Some(frame)
}

/// The frame of a sign-in step. None for a challenge that came too late to be
/// shown; `undelivered` then names why the sign-in cannot succeed.
fn auth_frame(
    (identity, progress, stop, deadline): (Value, Progress, Stop, Instant),
    sequence: &mut u64,
    undelivered: &mut Option<Failure>,
) -> Option<Value> {
    if progress.is_challenge() {
        *undelivered = if stop.is_set() {
            Some(crate::account::host_auth::public::stopped(
                crate::account::host_auth::interruption(&stop),
            ))
        } else if Instant::now() >= deadline {
            Some(progress.timeout_failure())
        } else {
            None
        };
        if undelivered.is_some() {
            return None;
        }
    }
    *sequence += 1;
    Some(progress.encode(identity, *sequence))
}

pub(super) fn write_frames(
    output: &mut impl Write,
    shared: &(Mutex<Queue>, Condvar),
    identity: &Mutex<Option<RunIdentity>>,
) {
    let mut sequence = 0u64;
    let mut undelivered_auth = None;
    #[cfg(debug_assertions)]
    let mut frame_gate = crate::base::hooks::get(crate::base::hooks::WRITER_GATE).map(std::path::PathBuf::from);
    loop {
        let Some((frame, last)) = next_write(shared, sequence) else {
            return;
        };
        let mut reservation = None;
        let mut command_credit = None;
        let value = match (frame, last) {
            (Some(Pending::Hello), _) => hello(),
            (Some(Pending::Auth(identity, progress, stop, deadline)), _) => {
                let auth = (identity, progress, stop, deadline);
                let Some(frame) = auth_frame(auth, &mut sequence, &mut undelivered_auth) else {
                    continue;
                };
                frame
            }
            (Some(Pending::Barrier(frame)), _) => frame,
            (Some(Pending::Session(frame, capacity)), _) => {
                match capacity {
                    SessionCapacity::Command(permit) | SessionCapacity::ConfirmedTitle(permit) => {
                        command_credit = Some(permit);
                    }
                    SessionCapacity::TurnEnd(permit) => {
                        // The reader can send its next turn as soon as the
                        // newline reaches the pipe, before this write returns.
                        drop(permit);
                    }
                    SessionCapacity::ApprovalEnd(permit)
                    | SessionCapacity::Compaction(permit) => {
                        reservation = Some(permit);
                    }
                    _ => {}
                }
                let Some(frame) = numbered(frame, shared, &mut sequence) else {
                    return;
                };
                frame
            }
            (Some(Pending::Event(event)), _) => {
                let Some(run) = identity
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                else {
                    continue;
                };
                let Some(next_sequence) = sequence.checked_add(1) else {
                    return;
                };
                sequence = next_sequence;
                // Serialize reports directly so exact decimal tokens never
                // pass through the floating-point Value representation.
                let frame = event.frame(&run, sequence);
                if write_line(output, &frame).is_err() {
                    return;
                }
                #[cfg(debug_assertions)]
                if !after_writer_start(frame.kind == "started", &mut frame_gate) {
                    return;
                }
                continue;
            }
            (None, Some(mut finished)) => {
                if let (Some(error), Finished::Other(frame)) = (undelivered_auth, &mut finished)
                    && frame["auth"]["outcome"] == "succeeded"
                {
                    crate::account::host_auth::set_outcome(&mut frame["auth"], Some(error));
                }
                let _ = write_line(output, &finished);
                return;
            }
            (None, None) => json!({"type":"auth_keepalive"}),
        };
        // A closed or failed stdout ends the writer; cleanup never waits on it.
        if write_line(output, &value).is_err() {
            return;
        }
        drop(reservation);
        drop(command_credit);
        #[cfg(debug_assertions)]
        if !after_writer_start(
            value["kind"] == "turn_started"
                || (value["type"] == "auth_event" && value["kind"] == "started"),
            &mut frame_gate,
        ) {
            return;
        }
    }
}

#[cfg(debug_assertions)]
fn after_writer_start(started: bool, gate: &mut Option<std::path::PathBuf>) -> bool {
    !started
        || gate
            .take()
            .is_none_or(|directory| crate::base::hooks::writer_gate(&directory).is_ok())
}

pub(super) fn write_line(output: &mut impl Write, frame: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(frame)?;
    line.push(b'\n');
    if line.len() > MAX_CORE_FRAME {
        return Err(io::Error::other("core frame over the cap"));
    }
    output.write_all(&line)?;
    output.flush()
}
