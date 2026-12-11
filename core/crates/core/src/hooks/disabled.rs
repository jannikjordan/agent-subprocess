//! No-op hook defaults shared by the release process and session code.

use std::time::Duration;

pub(crate) fn session_control_timeout(_label: &str) -> Option<Duration> {
    None
}

pub(crate) fn drain_grace(_label: &str) -> Option<Duration> {
    None
}

pub(crate) fn cleanup_fault(_label: &str) -> bool {
    false
}

#[cfg(windows)]
pub(crate) fn list_fault(_label: &str) -> bool {
    false
}

#[cfg(windows)]
pub(crate) fn hide_members(_label: &str) -> bool {
    false
}

#[cfg(windows)]
pub(crate) fn track_fault(_label: &str) -> bool {
    false
}

#[cfg(unix)]
pub(crate) fn gate_delay(_label: &str, _argv: &[std::ffi::OsString]) -> Option<Duration> {
    None
}

pub(crate) fn evidence_off(_provider: &str, _feature: &str) -> bool {
    false
}
