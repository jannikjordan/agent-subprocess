//! `agent-subprocess-core`: runs one Codex or Claude Code operation per
//! process for the Agent Subprocess SDKs.
//!
//! The SDK starts the core, reads `hello`, sends one `run` or
//! `list_providers` frame and reads events until `finished`. See
//! `docs/protocol/overview.md` for the wire protocol and `docs/architecture/design.md` for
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

mod account;
mod base;
mod chats;
#[cfg(debug_assertions)]
pub use base::hooks;
mod install;
pub use install::discovery;
#[doc(hidden)]
pub use run::image_input::{
    DecoderAllocator, OUTPUT_VALIDATOR_FLAG, TEMPLATE_VALIDATOR_FLAG, VALIDATOR_FLAG,
    output_validator_entry, template_validator_entry, validator_entry,
};
pub mod providers;
mod rules;
mod run;
mod screening;
mod session;
mod system;
pub use system::platform;
mod wire;
#[cfg(test)]
#[path = "../tests/common/child_test.rs"]
mod child_test;
#[cfg(test)]
#[path = "../tests/conformance/consistency.rs"]
mod consistency;

#[path = "lib/admission.rs"]
mod admission;
#[cfg(test)]
#[path = "lib/run_schema_tests.rs"]
mod run_schema_tests;
#[cfg(test)]
#[path = "base/hooks/run_test.rs"]
mod run_test_hooks;
#[cfg(all(test, unix))]
#[path = "lib/local_only_tests.rs"]
mod local_only_tests;

use system::policy::{Asked, LocalOnly};
use system::process::{Stop, StopHandle, StopReason, stop_channel};
use wire::protocol::{Inbound, InventoryFrame, RunIdentity, Writer};
use std::io;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// Exit status for an unattributable invalid operation frame.
const INVALID_FRAME_EXIT: i32 = 2;
/// Exit status when the core cannot set up its own runtime.
const STARTUP_EXIT: i32 = 70;

/// Run a harness-only Codex close diagnostic on stdio.
#[cfg(all(debug_assertions, unix))]
pub fn observe_codex_close(wrapped: bool) -> ! {
    leave_host();
    #[cfg(target_os = "linux")]
    if !system::process::diagnostic_adoption_available() {
        eprintln!("The Codex close diagnostic requires Linux child subreaping and readable child lists.");
        std::process::exit(STARTUP_EXIT);
    }
    session::one_turn::enable_close_diagnostic(wrapped);
    serve_stdio()
}

/// Leave the host's group and terminal, or exit: a provider must not start there.
fn leave_host() {
    if system::process::lead_own_group().is_err() {
        std::process::exit(STARTUP_EXIT);
    }
}

/// Serve one operation on stdin and stdout, then exit.
pub fn main_entry() -> ! {
    leave_host();
    serve_stdio()
}

fn serve_stdio() -> ! {
    system::process::install_panic_cleanup();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => std::process::exit(STARTUP_EXIT),
    };
    let code = runtime.block_on(serve(start_stdio));
    std::process::exit(code)
}

fn start_stdio(
    identity: Arc<Mutex<Option<RunIdentity>>>,
    sender: mpsc::Sender<Inbound>,
    close: watch::Sender<Option<String>>,
    stop: StopHandle,
) -> io::Result<(Writer, impl FnOnce())> {
    let (writer, output) = Writer::start(identity)?;
    system::process::start_spawner(tokio::runtime::Handle::current())?;
    wire::protocol::spawn_reader(sender, close, stop, writer.clone())?;
    // A stalled reader keeps the core here until the SDK watchdog closes its pipe.
    Ok((writer, move || {
        let _ = output.join();
    }))
}

// Tests inject typed frames and a writer here so they use the same dispatch,
// stop handling and settlement as stdio.
pub(crate) async fn serve<F: FnOnce()>(
    start_io: impl FnOnce(
        Arc<Mutex<Option<RunIdentity>>>,
        mpsc::Sender<Inbound>,
        watch::Sender<Option<String>>,
        StopHandle,
    ) -> io::Result<(Writer, F)>,
) -> i32 {
    let identity = Arc::new(Mutex::new(None));
    // The stdin reader reserves one slot for an ordered overflow marker.
    let (sender, frames) = mpsc::channel(wire::protocol::WRITER_QUEUE + 1);
    let (stop_handle, stop) = stop_channel();
    let (close_tx, close) = watch::channel(None);
    let Ok((writer, finish_output)) =
        start_io(Arc::clone(&identity), sender, close_tx, stop_handle.clone())
    else {
        return STARTUP_EXIT;
    };
    let code = dispatch(&writer, &identity, frames, close, stop_handle, stop).await;
    // A closing writer still holds frames the SDK has to get.
    if code == 0 || writer.is_closing() {
        finish_output();
    }
    code
}

async fn run_inventory(
    request: InventoryFrame,
    writer: &Writer,
    stop: &Stop,
    start: Instant,
    local_only: LocalOnly,
) {
    let deadline = run::operation::deadline_after(request.deadline_seconds, start);
    let overrides = [request.codex.is_some(), request.claude.is_some()];
    let operation_facts = request.operation_facts_v1;
    let windows_install = request.windows_install;
    let answers = request.status_answers.then(|| request.requested_operation.clone());
    let entries = run::operation::inventory(request, stop, start, local_only).await;
    let installer_facts = if operation_facts {
        // Prerequisites are optional inventory facts. Leave time to
        // settle probes and deliver completed auth discovery to the SDK.
        if local_only.is_on() {
            Some(install::host_install::refused_inventory())
        } else {
            let now = Instant::now();
            let installer_deadline = now + deadline.saturating_duration_since(now) / 2;
            let facts = install::host_install::inventory(
                overrides,
                windows_install,
                &entries,
                (stop, installer_deadline, local_only),
            );
            Some(facts.await)
        }
    } else {
        None
    };
    let cleanup = system::process::settle_orphans(deadline).await;
    let mut entries =
        run::operation::finish_inventory(entries, stop, cleanup.err(), installer_facts);
    if let Some(requested) = answers
        && let Some(platform) = system::platform::current()
    {
        let features = serde_json::json!(wire::protocol::FEATURES);
        let local = Ok(local_only);
        rules::status::delivery::attach_under(
            &mut entries,
            &features,
            requested.as_deref(),
            platform,
            &local,
        );
    }
    writer.finish_inventory(entries);
}

/// Answer a leading question and give the request that follows with its
/// "local only" wishes, or the exit code of a process that only asked.
async fn first_request(
    writer: &Writer,
    frames: &mut mpsc::Receiver<Inbound>,
) -> Result<(Inbound, Asked), i32> {
    let (first, asked) = next_request(frames).await;
    match first {
        Inbound::Status(status) => {
            answer_and_end(writer, frames, status.answer_under(&LocalOnly::decide(asked))).await
        }
        Inbound::LocalOnlyStatus(id) => {
            answer_and_end(writer, frames, wire::protocol::local_status_answer(&id, asked)).await
        }
        Inbound::Check(check) => {
            writer.answer(check.answer_under(&LocalOnly::decide(asked)));
            // Then nothing, or the run or chat that was asked about.
            let next = next_request(frames).await;
            // Anything else ends the core, after the answer it already gave.
            if matches!(next.0, Inbound::Invalid) {
                writer.close();
            }
            // What the check asked for holds for what it was asked about.
            Ok((next.0, asked.and(next.1)))
        }
        other => Ok((other, asked)),
    }
}

/// The next frame and the wishes the reader sent ahead of it.
async fn next_request(frames: &mut mpsc::Receiver<Inbound>) -> (Inbound, Asked) {
    match frames.recv().await.unwrap_or(Inbound::Eof) {
        Inbound::LocalOnly(asked) => (frames.recv().await.unwrap_or(Inbound::Eof), asked),
        other => (other, Asked::default()),
    }
}

/// One question, then only the end of input. The answer is written first.
async fn answer_and_end<T>(
    writer: &Writer,
    frames: &mut mpsc::Receiver<Inbound>,
    answer: serde_json::Value,
) -> Result<T, i32> {
    writer.answer(answer);
    let ended = matches!(frames.recv().await, None | Some(Inbound::Eof));
    writer.close();
    Err(if ended { 0 } else { INVALID_FRAME_EXIT })
}

/// Turn what follows a one-shot request into its codes and stop.
fn forward_input(
    mut frames: mpsc::Receiver<Inbound>,
    stop_handle: StopHandle,
) -> account::host_auth::Codes {
    let codes = account::host_auth::Codes::default();
    let submitted = codes.clone();
    tokio::spawn(async move {
        while let Some(frame) = frames.recv().await {
            match frame {
                // Only the reader of a sign-in yields one.
                Inbound::AuthCode(code) => submitted.push(code),
                Inbound::Cancel | Inbound::Eof => stop_handle.request(StopReason::Cancel),
                _ => stop_handle.request(StopReason::Invalid),
            }
        }
    });
    codes
}

async fn dispatch(
    writer: &Writer,
    identity: &Mutex<Option<RunIdentity>>,
    mut frames: mpsc::Receiver<Inbound>,
    close: watch::Receiver<Option<String>>,
    stop_handle: StopHandle,
    stop: Stop,
) -> i32 {
    let (first, asked) = match first_request(writer, &mut frames).await {
        Ok(first) => first,
        Err(code) => return code,
    };
    // The SDK debits the time it spent before writing the request.
    let start = Instant::now();
    // Before anything is started: the one decision of this process.
    let Some(local_only) = admission::admit(&first, asked, writer) else {
        return 0;
    };
    let first = match first {
        Inbound::OpenSession(id, mut request) => {
            if request
                .as_ref()
                .is_some_and(|request| writer.configure_event_window(&id.run_id, request).is_err())
            {
                request = None;
            }
            session::run(id, request, writer, frames, close, &stop, start, (session::one_turn::Mode::Chat, local_only)).await;
            return 0;
        }
        other => other,
    };
    if let Inbound::Run(request) = &first {
        *identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RunIdentity {
            run_id: request.run_id.clone(),
            provider: request.provider,
        });
    }
    if let Inbound::Run(request) = &first
        && request.permissions == "user_cli"
        // The restricted operation refuses it: it never runs in the person's setup.
        && !request.compact
        && request.usage_guard.is_none()
        && request.images.is_empty()
        // A run that names `auth` is refused by the restricted operation.
        && request.auth.is_subscription()
    {
        if let Inbound::Run(request) = first {
            session::one_turn::run(request, writer, frames, close, &stop, (start, local_only)).await;
            return 0;
        }
        unreachable!();
    }
    if matches!(&first, Inbound::Auth(..)) {
        writer.monitor_auth_output(stop_handle.clone());
    }
    let codes = forward_input(frames, stop_handle);
    match first {
        Inbound::Run(request) => {
            let deadline = run::operation::deadline_after(request.deadline_seconds, start);
            run::operation::run_to_end(request, writer, &stop, deadline, local_only).await;
        }
        Inbound::Auth(id, request) => {
            account::host_auth::run(id, request, writer, &stop, start, codes, local_only).await
        },
        Inbound::WorkspaceTrust(id, request) => {
            writer.finish_trust(account::trust::run(id, request, &stop, start, local_only).await)
        }
        Inbound::InstallCli(id, request) => {
            writer.finish_install(install::host_install::run(id, request, &stop, start, local_only).await)
        }
        Inbound::CliUpdate(id, request) => {
            writer.finish_update(install::host_install::update::run(id, request, &stop, start, local_only).await)
        }
        Inbound::SelfTest(id, request) => {
            writer.finish_self_test(run::self_test::run(id, request, &stop, start, local_only).await)
        }
        Inbound::ChatChange(id, request) => {
            writer.finish_chat(chats::run(id, request, &stop, start, local_only).await)
        }
        Inbound::Inventory(request) => run_inventory(request, writer, &stop, start, local_only).await,
        Inbound::InvalidRun {
            run_id,
            provider,
            scoped,
        } => {
            let failure = if scoped {
                base::failure::Failure::invalid_frame()
            } else {
                base::failure::Failure::unreadable_frame()
            };
            writer.finish_run(wire::protocol::failed_result(&run_id, provider, &failure));
        }
        Inbound::InvalidInventory => writer.finish_inventory(run::operation::invalid_inventory()),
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
    use tokio::time::advance;

    #[tokio::test(start_paused = true)]
    async fn work_crossing_the_hello_based_deadline_fits_the_budget_from_receipt() {
        let (hello_tx, hello_rx) = oneshot::channel();
        let before_write = Duration::from_secs(1);
        let budget = Duration::from_secs(2);
        let frame = json!({
            "type": "run", "run_id": "r1", "provider": "codex", "cwd": "/w",
            "prompt": "Hi", "permissions": "prompt_only", "deadline_seconds": budget.as_secs_f64(),
        });
        let frame = wire::protocol::parse_frame(frame.to_string().as_bytes(), true);
        let start_io = |_, sender: mpsc::Sender<Inbound>, _, _| {
            let writer = Writer::new();
            let output = writer.clone();
            assert!(hello_tx.send((Instant::now(), sender)).is_ok());
            Ok((writer, move || {
                let finished = output.take_finished_for_test().expect("run did not finish");
                assert_eq!(finished["result"]["run_id"], "r1");
                assert_eq!(finished["result"]["status"], "succeeded", "{finished}");
            }))
        };
        let send = async {
            // The SDK can send only after the core started its writer.
            let (hello, sender) = hello_rx.await.unwrap();
            advance(before_write).await;
            assert!(sender.send(frame).await.is_ok());
            hello
        };

        let run = run::operation::TEST_RUN_DELAY.scope(Duration::from_millis(1500), serve(start_io));
        let (code, hello) = tokio::join!(biased; run, send);
        assert_eq!(code, 0);
        let finished = Instant::now();
        assert!(finished > hello + budget);
        assert!(finished < hello + before_write + budget);
    }

    #[tokio::test]
    async fn the_answer_to_a_check_is_written_before_a_bad_frame_ends_the_core() {
        let check = r#"{"type":"check","id":"c","operation":"run","selection":{}}"#;
        let check = wire::protocol::parse_frame(check.as_bytes(), true);
        let (written, mut drained) = oneshot::channel();
        let start_io = |_, sender: mpsc::Sender<Inbound>, _, _| {
            assert!(sender.try_send(check).is_ok());
            assert!(sender.try_send(Inbound::Invalid).is_ok());
            Ok((Writer::new(), move || written.send(()).unwrap()))
        };
        assert_eq!(serve(start_io).await, 2);
        assert_eq!(drained.try_recv(), Ok(()), "the core exits without draining its writer");
    }
}
