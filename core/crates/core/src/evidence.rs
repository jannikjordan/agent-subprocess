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
pub(crate) const PERMISSION_MODES: [(&str, &str); 2] = [
    ("auto_review", "interactive_auto_review"),
    ("full_access", "interactive_full_access"),
];

pub(crate) fn permission_mode_feature(mode: &str) -> Option<&'static str> {
    PERMISSION_MODES
        .iter()
        .find_map(|&(name, feature)| (name == mode).then_some(feature))
}

/// A candidate can substitute for missing evidence only for an implemented mode.
pub(crate) fn supports_permission_mode(provider: Provider, mode: &str, feature: &str) -> bool {
    #[cfg(debug_assertions)]
    let candidate = provider == Provider::Claude
        && hooks::listed_pair(hooks::PERMISSION_MODE_CANDIDATE, provider.name(), mode);
    #[cfg(not(debug_assertions))]
    let candidate = {
        let _ = mode;
        false
    };
    supports_or_candidate(provider, feature, candidate)
}

/// The outcome of one live check.
struct Row {
    provider: Provider,
    feature: &'static str,
    passed: bool,
    evidence: &'static str,
}

const ROWS: [Row; 3] = [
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
];

/// Whether the evidence lets `provider` use `feature`. The debug-only
/// `EVIDENCE_OFF` hook switches rows off to test the refusal.
pub fn supports(provider: Provider, feature: &str) -> bool {
    // The debug hook lets the live harness exercise the adapter before its
    // mandatory evidence is complete. Inventory and open share this decision.
    let candidate = provider == Provider::Codex
        && feature == INTERACTIVE
        && hooks::get(hooks::INTERACTIVE_PROVIDERS).is_some_and(|value| value == provider.name());
    supports_or_candidate(provider, feature, candidate)
}

fn supports_or_candidate(provider: Provider, feature: &str, candidate: bool) -> bool {
    let mut rows = ROWS
        .iter()
        .filter(|row| row.provider == provider && row.feature == feature)
        .peekable();
    !hooks::evidence_off(provider.name(), feature)
        && if rows.peek().is_some() {
            rows.all(|row| row.passed && !row.evidence.is_empty())
        } else {
            candidate
        }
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
