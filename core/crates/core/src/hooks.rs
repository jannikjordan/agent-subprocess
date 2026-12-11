//! Test hooks, honored only in builds with debug assertions.
//!
//! Release builds compile every hook to "unset", so a deployed core cannot be
//! redirected or made to misbehave through its environment. The conformance
//! harness and fault tests run the debug build.

use std::ffi::OsString;

/// Replaces the fixed system binary directories (a path list, may be empty).
pub const SYSTEM_BIN_DIRS: &str = "AGENT_SUBPROCESS_CORE_TEST_SYSTEM_BIN_DIRS";
/// Replaces the macOS `/Applications` directory.
pub const APPLICATIONS: &str = "AGENT_SUBPROCESS_CORE_TEST_APPLICATIONS";
/// Drops discovery candidates outside this directory and reports them on
/// stderr. Also confines writer claims and the fake Windows Codex profile.
pub const CONFINE: &str = "AGENT_SUBPROCESS_CORE_TEST_CONFINE";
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
/// deadline. Waits at most a minute.
pub const EXIT_GATE: &str = "AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE";
/// `<label>:<milliseconds>`: override post-exit pipe drain grace in debug tests
/// and log when the deadline ends the drain.
pub const DRAIN_GRACE: &str = "AGENT_SUBPROCESS_CORE_TEST_DRAIN_GRACE";
/// The marker the core prints when a drain under that hook reaches its deadline.
pub const DRAIN_DEADLINE_MARKER: &str = "test-hook: post-exit drain reached the deadline";
/// A case directory for parking the writer after the first flushed turn start.
pub const WRITER_GATE: &str = "AGENT_SUBPROCESS_CORE_TEST_WRITER_GATE";
/// Saturate the legacy output history filter as soon as it is allocated.
pub const SATURATE_ID_FILTER: &str = "AGENT_SUBPROCESS_CORE_TEST_SATURATE_ID_FILTER";
/// `<provider>:<feature>[,...]`: treat those evidence rows as not passed.
pub const EVIDENCE_OFF: &str = "AGENT_SUBPROCESS_CORE_TEST_EVIDENCE_OFF";
/// `<provider>:<mode>[,...]`: make those permission modes available without a live row.
pub const PERMISSION_MODE_CANDIDATE: &str = "AGENT_SUBPROCESS_CORE_TEST_PERMISSION_MODE_CANDIDATE";
/// The S14 adapter handoff file for an interactive conformance case.
pub const ADAPTER: &str = "AGENT_SUBPROCESS_CORE_TEST_ADAPTER";
/// A provider whose unshipped interactive adapter is enabled in a debug run.
pub const INTERACTIVE_PROVIDERS: &str = "AGENT_SUBPROCESS_CORE_TEST_INTERACTIVE_PROVIDERS";
/// `<label>:<milliseconds>`: shorten a native session control deadline in tests.
pub const SESSION_CONTROL_TIMEOUT: &str = "AGENT_SUBPROCESS_CORE_TEST_SESSION_CONTROL_TIMEOUT";

pub(crate) fn session_control_timeout(label: &str) -> Option<std::time::Duration> {
    labeled_duration(SESSION_CONTROL_TIMEOUT, label)
}

pub(crate) fn drain_grace(label: &str) -> Option<std::time::Duration> {
    labeled_duration(DRAIN_GRACE, label)
}

/// The marker the core prints on stderr when confinement dropped a candidate.
pub const ESCAPE_MARKER: &str = "test-hook: discovery candidate outside confinement";

#[cfg(debug_assertions)]
pub fn get(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

#[cfg(not(debug_assertions))]
pub fn get(_name: &str) -> Option<OsString> {
    None
}

pub fn enabled(name: &str) -> bool {
    get(name).is_some_and(|value| !value.is_empty())
}

/// The duration a `<label>:<milliseconds>` hook sets for `label`.
fn labeled_duration(name: &str, label: &str) -> Option<std::time::Duration> {
    let value = get(name)?.into_string().ok()?;
    let (hook_label, millis) = value.split_once(':')?;
    (hook_label == label)
        .then(|| millis.parse().ok().map(std::time::Duration::from_millis))
        .flatten()
}

/// True while the window a `<label>:<milliseconds>` hook sets for `label`
/// is open. The window starts at the first check.
fn window_open(name: &str, label: &str, start: &std::sync::OnceLock<std::time::Instant>) -> bool {
    labeled_duration(name, label)
        .is_some_and(|window| start.get_or_init(std::time::Instant::now).elapsed() < window)
}

/// True while the [`CLEANUP_FAULT`] window for `label` is open.
pub fn cleanup_fault(label: &str) -> bool {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    window_open(CLEANUP_FAULT, label, &START)
}

/// True while the [`LIST_FAULT`] window for `label` is open.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn list_fault(label: &str) -> bool {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    window_open(LIST_FAULT, label, &START)
}

/// True while the [`HIDE_MEMBERS`] window for `label` is open.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn hide_members(label: &str) -> bool {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    window_open(HIDE_MEMBERS, label, &START)
}

/// True while the [`TRACK_FAULT`] window for `label` is open.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn track_fault(label: &str) -> bool {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    window_open(TRACK_FAULT, label, &START)
}

/// The [`SETTLE_HOLD`] duration and marker path, if the hook is set.
pub fn settle_hold() -> Option<(std::time::Duration, std::path::PathBuf)> {
    let value = get(SETTLE_HOLD)?.into_string().ok()?;
    let (millis, path) = value.split_once(':')?;
    let hold = std::time::Duration::from_millis(millis.parse().ok()?);
    Some((hold, std::path::PathBuf::from(path)))
}

/// Hold the thread at the [`EXIT_GATE`] for `label`, if the hook names it.
pub fn exit_gate(label: &str) {
    let Some(directory) = exit_gate_directory(label) else {
        return;
    };
    let _ = std::fs::write(directory.join("exited"), b"");
    wait_for_resume(&directory);
}

#[cfg(debug_assertions)]
pub(crate) async fn pause_at(label: &str) {
    if exit_gate_directory(label).is_some() {
        let label = label.to_owned();
        let _ = tokio::task::spawn_blocking(move || exit_gate(&label)).await;
    }
}

pub(crate) fn exit_gate_directory(label: &str) -> Option<std::path::PathBuf> {
    let value = get(EXIT_GATE)?.into_string().ok()?;
    let (hook_label, directory) = value.split_once(':')?;
    (hook_label == label).then(|| std::path::PathBuf::from(directory))
}

/// Signal a complete-frame boundary before selecting any more frames.
#[cfg(debug_assertions)]
pub(crate) fn writer_gate(directory: &std::path::Path) -> std::io::Result<()> {
    touch(&directory.join("writer-paused"))?;
    wait_for_resume(directory);
    Ok(())
}

/// Create a new marker without overwriting an existing file or symlink.
#[cfg(debug_assertions)]
pub(crate) fn touch(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map(|_| ())
}

fn wait_for_resume(directory: &std::path::Path) {
    let resume = directory.join("resume");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !resume.exists() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The spawn delay for an invocation label, if the hook names it.
pub fn spawn_delay(label: &str) -> Option<std::time::Duration> {
    labeled_duration(SPAWN_DELAY, label)
}

/// The exec gate delay for an invocation label, if the hook names it.
pub fn gate_delay(label: &str, argv: &[OsString]) -> Option<std::time::Duration> {
    let value = get(GATE_DELAY)?.into_string().ok()?;
    let mut parts = value.splitn(3, ':');
    let (hook_label, millis, text) = (parts.next()?, parts.next()?, parts.next());
    let matches = hook_label == label
        && text.is_none_or(|text| {
            argv.iter()
                .any(|argument| argument.to_string_lossy().contains(text))
        });
    matches
        .then(|| millis.parse().ok().map(std::time::Duration::from_millis))
        .flatten()
}

/// Whether the evidence row of `provider` and `feature` is switched off.
pub fn evidence_off(provider: &str, feature: &str) -> bool {
    listed_pair(EVIDENCE_OFF, provider, feature)
}

pub(crate) fn listed_pair(hook: &str, provider: &str, setting: &str) -> bool {
    get(hook)
        .and_then(|value| value.into_string().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|row| row.split_once(':') == Some((provider, setting)))
        })
}
