//! Look for a provider CLI that somebody else started.

#[cfg(windows)]
use super::sys;
use std::path::Path;

/// Detect an independently started CLI by executable name without reading its arguments.
pub(crate) fn provider_writer_detected(
    provider: crate::providers::Provider,
    executable: &Path,
) -> bool {
    let matches = |name: &str| {
        let name = Path::new(name)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(name);
        let normalized = name.to_ascii_lowercase();
        let base = normalized.strip_suffix(".exe").unwrap_or(&normalized);
        executable
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|expected| name.eq_ignore_ascii_case(expected))
            || base == provider.name()
            || match provider {
                crate::providers::Provider::Codex => base.starts_with("codex-"),
                crate::providers::Provider::Claude => base == "claude-code",
            }
    };
    #[cfg(windows)]
    {
        sys::provider_writer_detected(matches)
    }
    #[cfg(unix)]
    {
        let own = std::process::id().to_string();
        // SAFETY: geteuid has no inputs or side effects.
        let uid = unsafe { libc::geteuid() }.to_string();
        let snapshot = std::process::Command::new("/bin/ps")
            .args(["-A", "-o", "ppid=", "-o", "uid=", "-o", "comm="])
            .env_clear()
            .output();
        snapshot
            .ok()
            .filter(|output| output.status.success())
            .is_none_or(|output| {
                String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                    let mut fields = line.trim_start().splitn(2, char::is_whitespace);
                    let parent = fields.next().unwrap_or_default();
                    let mut rest = fields
                        .next()
                        .unwrap_or_default()
                        .trim_start()
                        .splitn(2, char::is_whitespace);
                    parent != own
                        && rest.next() == Some(uid.as_str())
                        && rest.next().is_some_and(|name| matches(name.trim()))
                })
            })
    }
}
