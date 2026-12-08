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
/// Drops discovery candidates outside this directory and reports them on stderr.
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

/// True while the [`TRACK_FAULT`] window for `label` is open.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn track_fault(label: &str) -> bool {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    window_open(TRACK_FAULT, label, &START)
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
