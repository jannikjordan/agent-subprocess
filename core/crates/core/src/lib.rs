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

use process::{Stop, StopHandle, StopReason, stop_channel};
use protocol::{Inbound, RunFrame, RunIdentity, Writer};
use serde_json::Value;
use std::io;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};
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
    let code = runtime.block_on(serve(
        start_stdio,
        async |request, writer, stop, deadline| {
            let outcome = operation::run(request, writer, stop, deadline).await;
            process::settle_orphans().await;
            outcome.finish(stop)
        },
    ));
    std::process::exit(code)
}

fn start_stdio(
    identity: Arc<Mutex<Option<RunIdentity>>>,
    sender: mpsc::Sender<Inbound>,
    close: watch::Sender<Option<String>>,
    stop: StopHandle,
) -> io::Result<(Writer, impl FnOnce())> {
    let (writer, output) = Writer::start(identity)?;
    process::start_spawner(tokio::runtime::Handle::current())?;
    protocol::spawn_reader(sender, close, stop)?;
    // A stalled reader keeps the core here until the SDK watchdog closes its pipe.
    Ok((writer, move || {
        let _ = output.join();
    }))
}

async fn serve<F: FnOnce()>(
    start_io: impl FnOnce(
        Arc<Mutex<Option<RunIdentity>>>,
        mpsc::Sender<Inbound>,
        watch::Sender<Option<String>>,
        StopHandle,
    ) -> io::Result<(Writer, F)>,
    run: impl AsyncFnOnce(RunFrame, &Writer, &Stop, Instant) -> Value,
) -> i32 {
    let identity = Arc::new(Mutex::new(None));
    // The stdin reader reserves one slot for an ordered overflow marker.
    let (sender, frames) = mpsc::channel(protocol::WRITER_QUEUE + 1);
    let (stop_handle, stop) = stop_channel();
    let (close_tx, close) = watch::channel(None);
    let Ok((writer, finish_output)) =
        start_io(Arc::clone(&identity), sender, close_tx, stop_handle.clone())
    else {
        return STARTUP_EXIT;
    };
    let code = dispatch(&writer, &identity, frames, close, stop_handle, stop, run).await;
    if code == 0 {
        finish_output();
    }
    code
}

async fn dispatch(
    writer: &Writer,
    identity: &Mutex<Option<RunIdentity>>,
    mut frames: mpsc::Receiver<Inbound>,
    close: watch::Receiver<Option<String>>,
    stop_handle: StopHandle,
    stop: Stop,
    run: impl AsyncFnOnce(RunFrame, &Writer, &Stop, Instant) -> Value,
) -> i32 {
    let first = frames.recv().await.unwrap_or(Inbound::Eof);
    // The SDK debits the time it spent before writing the request.
    let start = Instant::now();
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
            let deadline = operation::deadline_after(request.deadline_seconds, start);
            writer.finish_run(run(request, writer, &stop, deadline).await);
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use tokio::sync::oneshot;
    use tokio::time::{advance, sleep};

    #[tokio::test(start_paused = true)]
    async fn work_crossing_the_hello_based_deadline_fits_the_budget_from_receipt() {
        let (hello_tx, hello_rx) = oneshot::channel();
        let before_write = Duration::from_secs(1);
        let budget = Duration::from_secs(2);
        let frame = json!({
            "type": "run", "run_id": "r1", "provider": "codex", "cwd": "/w",
            "prompt": "Hi", "permissions": "prompt_only", "deadline_seconds": budget.as_secs_f64(),
        });
        let frame = protocol::parse_frame(frame.to_string().as_bytes(), true);
        let start_io = |_, sender: mpsc::Sender<Inbound>, _, _| {
            assert!(hello_tx.send((Instant::now(), sender)).is_ok());
            Ok((Writer::new(), || {}))
        };
        let mut finished = None;
        let run = async |request: RunFrame, _: &Writer, stop: &Stop, deadline| {
            assert_eq!(request.run_id, "r1");
            let result =
                process::before_stop(sleep(Duration::from_millis(1500)), stop, deadline).await;
            assert!(
                result.is_ok(),
                "dispatched work timed out before the request's budget expired"
            );
            finished = Some(Instant::now());
            json!({"status": "succeeded"})
        };
        let send = async {
            // The SDK can send only after the core started its writer.
            let (hello, sender) = hello_rx.await.unwrap();
            advance(before_write).await;
            assert!(sender.send(frame).await.is_ok());
            hello
        };

        let (code, hello) = tokio::join!(biased; serve(start_io, run), send);
        assert_eq!(code, 0);
        let finished = finished.expect("the request was dispatched");
        assert!(finished > hello + budget);
        assert!(finished < hello + before_write + budget);
    }
}
