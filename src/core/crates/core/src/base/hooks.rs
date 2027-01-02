//! Hooks available to the core when debug assertions are enabled.

use std::ffi::OsString;

mod names;
pub use names::*;

pub(crate) fn session_control_timeout(label: &str) -> Option<std::time::Duration> {
    labeled_duration(SESSION_CONTROL_TIMEOUT, label)
}

pub(crate) fn drain_grace(label: &str) -> Option<std::time::Duration> {
    labeled_duration(DRAIN_GRACE, label)
}

pub fn get(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

pub fn enabled(name: &str) -> bool {
    get(name).is_some_and(|value| !value.is_empty())
}

/// The duration a `<label>:<milliseconds>` hook sets for `label`.
fn labeled_duration(name: &str, label: &str) -> Option<std::time::Duration> {
    let value = get(name)?.into_string().ok()?;
    durations(&value, label)
}

fn durations(value: &str, label: &str) -> Option<std::time::Duration> {
    value.split(',').find_map(|entry| {
        let (hook_label, millis) = entry.split_once(':')?;
        (hook_label == label)
            .then(|| millis.parse().ok().map(std::time::Duration::from_millis))
            .flatten()
    })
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
pub fn list_fault(label: &str) -> bool {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    window_open(LIST_FAULT, label, &START)
}

/// True while the [`HIDE_MEMBERS`] window for `label` is open.
pub fn hide_members(label: &str) -> bool {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    window_open(HIDE_MEMBERS, label, &START)
}

/// True while the [`TRACK_FAULT`] window for `label` is open.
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
pub(crate) fn writer_gate(directory: &std::path::Path) -> std::io::Result<()> {
    touch(&directory.join("writer-paused"))?;
    wait_for_resume(directory);
    Ok(())
}

/// Append one written message to the [`WRITTEN_FRAMES`] file. A failure is
/// left to the test, which then misses the line.
pub(crate) fn written_frame(line: &[u8]) {
    if let Some(path) = get(WRITTEN_FRAMES) {
        let file = std::fs::OpenOptions::new().create(true).append(true).open(path);
        let _ = file.and_then(|mut file| std::io::Write::write_all(&mut file, line));
    }
}

/// Create a new marker without overwriting an existing file or symlink.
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
    get(EVIDENCE_OFF)
        .and_then(|value| value.into_string().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|row| row.split_once(':') == Some((provider, feature)))
        })
}

#[cfg(test)]
mod duration_tests {
    use super::durations;
    use std::time::Duration;

    #[test]
    fn independent_control_budgets_can_share_one_hook() {
        let value = "session-writer-claim:500,session-exit:5000";
        assert_eq!(
            durations(value, "session-writer-claim"),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            durations(value, "session-exit"),
            Some(Duration::from_secs(5))
        );
        assert_eq!(durations(value, "other"), None);
        assert_eq!(
            durations("session-exit:5000", "session-exit"),
            Some(Duration::from_secs(5))
        );
    }
}
