//! `agent-subprocess-core`: runs one Codex or Claude Code operation per
//! process for the Agent Subprocess SDKs.
//!
//! The SDK starts the core, reads `hello`, sends one `run` or
//! `list_providers` frame and reads events until `finished`. See
//! `docs/protocol.md` for the wire protocol and `docs/architecture.md` for
//! the design. The library target exists so tests can reach discovery
//! directly; the binary is the supported interface.

/// Keep hook labels at their call sites without embedding them in release binaries.
macro_rules! hook_label {
    ($label:expr) => {{
        #[cfg(debug_assertions)]
        {
            $label
        }
        #[cfg(not(debug_assertions))]
        {
            ""
        }
    }};
}

mod auth;
mod claims;
mod compat;
pub mod discovery;
mod evidence;
mod failure;
#[cfg(debug_assertions)]
pub mod hooks;
#[cfg(not(debug_assertions))]
#[path = "hooks/disabled.rs"]
mod hooks;
mod operation;
pub mod platform;
mod process;
mod protocol;
pub mod providers;
mod session;
mod time;
mod user_cli;

use process::{StopReason, stop_channel};
use protocol::{Inbound, RunIdentity, Writer};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::time::Instant;

/// Exit status for an unattributable invalid operation frame.
const INVALID_FRAME_EXIT: i32 = 2;
/// Exit status when the core cannot set up its own runtime.
const STARTUP_EXIT: i32 = 70;

/// Serve one operation on stdin and stdout, then exit.
pub fn main_entry() -> ! {
    process::lead_own_group();
    process::install_panic_cleanup();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => std::process::exit(STARTUP_EXIT),
    };
    let identity = Arc::new(Mutex::new(None));
    let Ok((writer, output)) = Writer::start(Arc::clone(&identity)) else {
        std::process::exit(STARTUP_EXIT);
    };
    let code = runtime.block_on(serve(&writer, &identity));
    if code == 0 {
        // Wait until `finished` is written or stdout fails. A stalled reader
        // keeps the core here; the SDK watchdog closes the pipe in that case.
        let _ = output.join();
    }
    std::process::exit(code)
}

async fn serve(writer: &Writer, identity: &Mutex<Option<RunIdentity>>) -> i32 {
    if process::start_spawner(tokio::runtime::Handle::current()).is_err() {
        return STARTUP_EXIT;
    }
    // The stdin reader reserves one slot for an ordered overflow marker.
    let (sender, mut frames) = mpsc::channel(protocol::WRITER_QUEUE + 1);
    let (stop_handle, stop) = stop_channel();
    let (close_tx, close) = tokio::sync::watch::channel(None);
    if protocol::spawn_reader(sender, close_tx, stop_handle.clone()).is_err() {
        return STARTUP_EXIT;
    }
    let (first, start) = receive_request(&mut frames).await;
    let first = match first {
        Inbound::OpenSession(id, request) => {
            session::run(id, request, writer, frames, close, &stop, start).await;
            return 0;
        }
        other => other,
    };
    tokio::spawn(async move {
        while let Some(frame) = frames.recv().await {
            match frame {
                Inbound::Cancel | Inbound::Eof => stop_handle.request(StopReason::Cancel),
                _ => stop_handle.request(StopReason::Invalid),
            }
        }
    });
    match first {
        Inbound::Run(request) => {
            *identity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RunIdentity {
                run_id: request.run_id.clone(),
                provider: request.provider,
            });
            let outcome = operation::run(request, writer, &stop, start).await;
            process::settle_orphans().await;
            writer.finish_run(outcome.finish(&stop));
        }
        Inbound::Inventory(request) => {
            let entries = operation::inventory(request, &stop, start).await;
            process::settle_orphans().await;
            writer.finish_inventory(operation::finish_inventory(entries, &stop));
        }
        Inbound::InvalidRun { run_id, provider } => {
            let failure = failure::Failure::new("invalid_request", "The request frame is invalid.");
            writer.finish_run(protocol::failed_result(&run_id, provider, &failure));
        }
        Inbound::InvalidInventory => writer.finish_inventory(operation::invalid_inventory()),
        Inbound::Eof => writer.close(),
        _ => return INVALID_FRAME_EXIT,
    }
    0
}

/// Receive the first frame and sample its budget's start on the same loop turn.
async fn receive_request(frames: &mut mpsc::Receiver<Inbound>) -> (Inbound, Instant) {
    let first = frames.recv().await.unwrap_or(Inbound::Eof);
    // The SDK debits the time it spent before writing the request.
    (first, Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use tokio::time::{advance, sleep};

    #[tokio::test(start_paused = true)]
    async fn work_crossing_the_hello_based_deadline_fits_the_budget_from_receipt() {
        let (sender, mut frames) = mpsc::channel(1);
        let (_stop_handle, stop) = stop_channel();
        let before_write = Duration::from_secs(1);
        let budget = Duration::from_secs(2);
        let frame = json!({
            "type": "run", "run_id": "r1", "provider": "codex", "cwd": "/w",
            "prompt": "Hi", "permissions": "prompt_only", "deadline_seconds": budget.as_secs_f64(),
        });
        let frame = protocol::parse_frame(frame.to_string().as_bytes(), true);
        let hello = Instant::now();
        let work = async {
            let (Inbound::Run(request), received) = receive_request(&mut frames).await else {
                panic!("expected a run frame");
            };
            let deadline = operation::deadline_after(request.deadline_seconds, received);
            process::before_stop(sleep(Duration::from_millis(1500)), &stop, deadline).await
        };
        let send = async {
            // Hold the frame until the SDK has spent its pre-write time.
            advance(before_write).await;
            assert!(sender.send(frame).await.is_ok());
        };

        // Poll the real receive path while the request is still withheld.
        let (result, ()) = tokio::join!(biased; work, send);
        assert!(
            result.is_ok(),
            "work timed out before the request's budget expired"
        );
        let finished = Instant::now();
        assert!(finished > hello + budget);
        assert!(finished < hello + before_write + budget);
    }
}
