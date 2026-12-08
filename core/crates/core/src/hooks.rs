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
/// Panic when the run decodes its first activity event.
pub const PANIC_ON_ACTIVITY: &str = "AGENT_SUBPROCESS_CORE_TEST_PANIC_ON_ACTIVITY";
/// Fail Windows job creation before any provider starts.
pub const FAIL_JOB: &str = "AGENT_SUBPROCESS_CORE_TEST_FAIL_JOB";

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

/// The spawn delay for an invocation label, if the hook names it.
pub fn spawn_delay(label: &str) -> Option<std::time::Duration> {
    let value = get(SPAWN_DELAY)?.into_string().ok()?;
    let (name, millis) = value.split_once(':')?;
    (name == label)
        .then(|| millis.parse().ok().map(std::time::Duration::from_millis))
        .flatten()
}
