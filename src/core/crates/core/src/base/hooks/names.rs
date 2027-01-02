//! Hook names and markers shared with the test harness, including release tests.

/// Replaces the fixed system binary directories (a path list, may be empty).
pub const SYSTEM_BIN_DIRS: &str = "AGENT_SUBPROCESS_CORE_TEST_SYSTEM_BIN_DIRS";
/// Replaces the macOS `/Applications` directory.
pub const APPLICATIONS: &str = "AGENT_SUBPROCESS_CORE_TEST_APPLICATIONS";
/// Drops discovery candidates outside this directory and reports them on
/// stderr. Also confines writer claims and the fake Windows Codex profile.
pub const CONFINE: &str = "AGENT_SUBPROCESS_CORE_TEST_CONFINE";
/// Treat the macOS caller's session as headless.
#[cfg(all(debug_assertions, target_os = "macos"))]
pub const AUTH_HEADLESS: &str = "AGENT_SUBPROCESS_CORE_TEST_AUTH_HEADLESS";
/// Linux account home for production-layout claim tests, still verified from `/`.
pub const CLAIM_ACCOUNT_HOME: &str = "AGENT_SUBPROCESS_CORE_TEST_CLAIM_ACCOUNT_HOME";
/// `<label>:<milliseconds>`: hold the spawn of that invocation after the process exists.
pub const SPAWN_DELAY: &str = "AGENT_SUBPROCESS_CORE_TEST_SPAWN_DELAY";
/// `<label>:<milliseconds>[:<text>]`: on POSIX, hold that invocation after
/// its group is registered and before the exec gate opens, so the CLI has
/// not run. With `<text>`, only invocations with an argument containing it.
pub const GATE_DELAY: &str = "AGENT_SUBPROCESS_CORE_TEST_GATE_DELAY";
/// Panic when the run decodes its first activity event.
pub const PANIC_ON_ACTIVITY: &str = "AGENT_SUBPROCESS_CORE_TEST_PANIC_ON_ACTIVITY";
/// Fail Windows job creation before any provider starts.
pub const FAIL_JOB: &str = "AGENT_SUBPROCESS_CORE_TEST_FAIL_JOB";
/// Hand `CreateProcessW` a job handle without the right to assign processes,
/// so the real job assignment fails.
pub const FAIL_ASSIGN: &str = "AGENT_SUBPROCESS_CORE_TEST_FAIL_ASSIGN";
/// `<label>:<milliseconds>`: from the first cleanup check of that invocation
/// on, stop requests are not sent and every check that the tree is gone
/// fails, for that long.
pub const CLEANUP_FAULT: &str = "AGENT_SUBPROCESS_CORE_TEST_CLEANUP_FAULT";
/// `<label>:<milliseconds>`: on Windows, from the first time that
/// invocation collects its job's members on, no new member can be
/// retained, for that long.
pub const TRACK_FAULT: &str = "AGENT_SUBPROCESS_CORE_TEST_TRACK_FAULT";
/// `<label>:<milliseconds>`: on Windows, from the first time that
/// invocation reads its job's process list on, the read fails, for that
/// long.
pub const LIST_FAULT: &str = "AGENT_SUBPROCESS_CORE_TEST_LIST_FAULT";
/// `<label>:<milliseconds>`: on Windows, from the first time that
/// invocation reads its job's process list on, for that long, the first
/// read fails, later reads list no process, the job's accounting reports no
/// active process, and termination is reported without being requested.
/// Only the system-wide sweep can then find a live member.
pub const HIDE_MEMBERS: &str = "AGENT_SUBPROCESS_CORE_TEST_HIDE_MEMBERS";
/// `<milliseconds>:<path>`: when an operation starts to settle its orphans,
/// create the file at `path`, then hold the drain for that long.
pub const SETTLE_HOLD: &str = "AGENT_SUBPROCESS_CORE_TEST_SETTLE_HOLD";

/// `<label>:<directory>`: once the core observed that invocation's exit
/// within the budget, create `exited` in the directory and block the thread
/// until `resume` exists there, as if the core were descheduled across the
/// deadline. Waits at most a minute. The label `operation-settlement` holds a
/// run or chat before its final orphan drain instead.
pub const EXIT_GATE: &str = "AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE";
/// `<label>:<milliseconds>`: override post-exit pipe drain grace in debug tests
/// and log when the deadline ends the drain.
pub const DRAIN_GRACE: &str = "AGENT_SUBPROCESS_CORE_TEST_DRAIN_GRACE";
/// The marker the core prints when a drain under that hook reaches its deadline.
pub const DRAIN_DEADLINE_MARKER: &str = "test-hook: post-exit drain reached the deadline";
/// A file that gets the messages and approval answers the core wrote to a CLI's
/// stdin: a CLI that is ended right after may not have recorded the last ones.
pub const WRITTEN_FRAMES: &str = "AGENT_SUBPROCESS_CORE_TEST_WRITTEN_FRAMES";
/// A case directory for parking the writer after flushing `started` or `turn_started`.
pub const WRITER_GATE: &str = "AGENT_SUBPROCESS_CORE_TEST_WRITER_GATE";
/// Saturate the legacy output history filter as soon as it is allocated.
pub const SATURATE_ID_FILTER: &str = "AGENT_SUBPROCESS_CORE_TEST_SATURATE_ID_FILTER";
/// `<provider>:<feature>[,...]`: treat those evidence rows as not passed.
pub const EVIDENCE_OFF: &str = "AGENT_SUBPROCESS_CORE_TEST_EVIDENCE_OFF";
/// The S14 adapter handoff file for an interactive conformance case.
pub const ADAPTER: &str = "AGENT_SUBPROCESS_CORE_TEST_ADAPTER";
/// `<label>:<milliseconds>[,...]`: override native session control deadlines in tests.
/// `session-exit` overrides the fallback wait for a failed or reopened session to exit.
pub const SESSION_CONTROL_TIMEOUT: &str = "AGENT_SUBPROCESS_CORE_TEST_SESSION_CONTROL_TIMEOUT";

/// The marker the core prints on stderr when confinement dropped a candidate.
pub const ESCAPE_MARKER: &str = "test-hook: discovery candidate outside confinement";
