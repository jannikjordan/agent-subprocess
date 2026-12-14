//! Live evidence per provider and feature on the active transports (Claude
//! print mode with stream-json, Codex exec and App Server).
//!
//! A run may use an opt-in feature with a provider only when every row for
//! that pair passed. A provider without a passing row gets
//! `unsupported_setting` before anything launches.

use crate::hooks;
use crate::providers::Provider;

pub const SESSION: &str = "session";
pub const INTERACTIVE: &str = "interactive";
const AUTO_REVIEW: &str = "interactive_auto_review";
const FULL_ACCESS: &str = "interactive_full_access";
pub(crate) const PERMISSION_MODES: [(&str, &str); 2] =
    [("auto_review", AUTO_REVIEW), ("full_access", FULL_ACCESS)];

pub(crate) fn permission_mode_feature(mode: &str) -> Option<&'static str> {
    PERMISSION_MODES
        .iter()
        .find_map(|&(name, feature)| (name == mode).then_some(feature))
}

/// The outcome of one live check.
struct Row {
    provider: Provider,
    feature: &'static str,
    passed: bool,
    evidence: &'static str,
}

const ROWS: [Row; 8] = [
    // S0 C3: a persistent run resumed from its own and from another directory.
    Row {
        provider: Provider::Claude,
        feature: SESSION,
        passed: true,
        evidence: "S0 C3",
    },
    // S0b R1, R2: resumed under the fresh-run restrictions, both profiles.
    Row {
        provider: Provider::Codex,
        feature: SESSION,
        passed: true,
        evidence: "S0b R1-R2",
    },
    Row {
        provider: Provider::Claude,
        feature: INTERACTIVE,
        passed: true,
        evidence: "S1 C1-C5 and C9 passed on Claude Code 2.1.340, owner decision Q6(a)",
    },
    Row {
        provider: Provider::Codex,
        feature: INTERACTIVE,
        passed: true,
        evidence: "I3b A4 and X-L passed on Codex CLI 0.177.0",
    },
    Row {
        provider: Provider::Claude,
        feature: AUTO_REVIEW,
        passed: true,
        evidence: "live-elevated-direct C-A passed on Claude Code 2.1.346",
    },
    Row {
        provider: Provider::Claude,
        feature: FULL_ACCESS,
        passed: true,
        evidence: "live-elevated-direct C-F passed on Claude Code 2.1.346",
    },
    Row {
        provider: Provider::Codex,
        feature: AUTO_REVIEW,
        passed: true,
        evidence: "live-elevated-direct X-A passed on Codex CLI 0.177.4",
    },
    Row {
        provider: Provider::Codex,
        feature: FULL_ACCESS,
        passed: true,
        evidence: "live-elevated-direct X-F passed on Codex CLI 0.177.4",
    },
];

/// Whether the evidence lets `provider` use `feature`. The debug-only
/// `EVIDENCE_OFF` hook switches rows off to test the refusal.
pub fn supports(provider: Provider, feature: &str) -> bool {
    let mut rows = ROWS
        .iter()
        .filter(|row| row.provider == provider && row.feature == feature)
        .peekable();
    !hooks::evidence_off(provider.name(), feature)
        && rows.peek().is_some()
        && rows.all(|row| row.passed && !row.evidence.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn features_without_rows_are_unsupported() {
        assert!(supports(Provider::Claude, SESSION));
        assert!(supports(Provider::Codex, SESSION));
        assert!(!supports(Provider::Codex, "reports"));
    }
}
