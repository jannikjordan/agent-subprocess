//! The process runner: one provider invocation with deadline, cancellation,
//! output draining, record caps and process-tree cleanup.
//!
//! Every invocation, including version and account probes, runs in its own
//! process group on POSIX and in its own kill-on-close job on Windows. The
//! runner confirms the tree is gone before it returns, so a result is only
//! reported after cleanup.

#[cfg(test)]
mod admission_io_tests;
mod auth_command;
mod child;
#[cfg(test)]
mod contract_tests;
mod helpers;
mod interact;
mod options;
mod records;
mod run;
mod session;
mod settle;
mod secret;
pub(crate) use secret::Secret;
pub(crate) use records::{PROMPT_WRITE, PromptWrite};
mod spawn;
mod stop;
#[cfg(test)]
pub(crate) mod test_cleanup;
#[cfg(test)]
mod tests;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
mod writers;

use std::time::Duration;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
use windows as sys;

#[cfg(windows)]
pub(crate) use auth_command::auth_in_session_zero;
#[cfg(debug_assertions)]
pub(crate) use auth_command::hold_contained_fake;
pub(crate) use auth_command::{AUTH_VERIFICATION_UNSAFE, AuthProgress, native_auth_terminal, run_auth_command};
#[cfg(target_os = "linux")]
pub(crate) use auth_command::auth_gui_containment_available;
pub use child::Child;
pub(crate) use child::{ChildInput, ChildOutput};
use child::{Pipes, StartFailure, StdioMode, discard, end_discard};
pub(crate) use helpers::{with_auth_child, with_login_child, with_observed_child, with_server_child};
use interact::interact;
use options::argument_size_failure;
pub(crate) use options::{
    CHECK_RUN_ARGUMENTS, CHILD_ENVIRONMENT, CHILD_SECRET, InputGate, Prepared, RecordMode, Released,
    map_argument_size_error, restricted_environment,
};
#[cfg(test)]
pub(crate) use options::{TEST_COMPLETION_READ, TEST_DELAYED_READ_LABEL, TEST_FIRST_READ_DELAY, TEST_RECORD_PAUSE};
pub use options::{Invocation, RecordHandler, Reply, Spec, StartGate, command};
use run::CleanupNotice;
#[cfg(test)]
pub(crate) use run::{TEST_SPAWN_REPLY_DELAY, TEST_UNCONFIRMED_CLEANUP};
pub use run::{Exit, Output, run_child};
#[cfg(all(test, unix))]
pub(crate) use spawn::TEST_CHECKED_STARTS;
pub(crate) use run::{run_child_in, run_child_with_settlement};
#[cfg(all(test, unix))]
pub(crate) use options::copy_program;
#[cfg(all(test, unix))]
pub(crate) use options::marker_program;
pub(crate) use session::{
    CloseDiagnostic, Closed, with_one_turn_child, with_one_turn_child_diagnostics, with_session_child,
    with_session_child_diagnostics,
};
pub use settle::{settle_operation, settle_orphans};
#[cfg(test)]
use settle::observe_settlement;
use settle::{cleanup, cleanup_with_notice, poll_until};
pub use spawn::start_spawner;
#[cfg(test)]
pub(crate) use spawn::start_test_spawner;
use spawn::{spawn_contained_with_status, start};
pub use stop::{Stop, StopHandle, StopReason, before_stop, check_deadline, stop_channel};
pub(crate) use stop::bounded_fs;
pub(crate) use writers::provider_writer_detected;
// The private steps that this module's tests drive directly.
#[cfg(test)]
use crate::base::failure::Error;
#[cfg(test)]
use {
    interact::{drain_until_idle, drain_with_stop_retries},
    records::{ObservedRead, ReadProgress, read_records, read_stderr, write_guarded},
    session::wait_for_session_exit,
};

#[cfg(all(test, unix))]
pub(crate) use unix::argument_limit;
#[cfg(unix)]
pub use unix::{install_panic_cleanup, lead_own_group};
#[cfg(all(test, windows))]
pub(crate) use windows::stdin_pipe_for_test;
#[cfg(windows)]
pub use windows::{install_panic_cleanup, lead_own_group};
#[cfg(all(debug_assertions, target_os = "linux"))]
pub(crate) fn diagnostic_adoption_available() -> bool {
    sys::orphan_adoption_available()
}

/// Set to `1` by an SDK that starts the core as a plain child and wants it to
/// stay in the caller's session, so that terminal sign-in can use the terminal.
pub(crate) const INHERIT_TERMINAL: &str = "AGENT_SUBPROCESS_CORE_INHERIT_TERMINAL";

/// Longest native record, including its newline.
pub const MAX_RECORD: usize = 1_048_576;
const STDERR_SAMPLE: usize = 65_536;
/// Cleanup grace and the reader idle window between polite and forced stops.
pub const GRACE: Duration = Duration::from_millis(250);
/// Allow Claude exit and settlement, or a failed Codex session close.
pub(crate) const ONE_TURN_CLOSE: Duration = Duration::from_secs(2);
/// Codex shares this allowance across stdout EOF, exit and settlement.
pub(crate) const CODEX_ONE_TURN_CLOSE: Duration = Duration::from_secs(15);
pub(crate) const CODEX_CLOSE_OBSERVATION: Duration = Duration::from_secs(60);
/// After this long without confirmation, cleanup retries less often.
const BACKOFF_AFTER: Duration = Duration::from_secs(2);
const SLOW_POLL: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_millis(10);
