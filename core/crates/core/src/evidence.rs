//! Live evidence per provider and feature on the active transports (Claude
//! print mode with stream-json, `codex exec --json`).
//!
//! A run may use an opt-in feature with a provider only when every row for
//! that pair passed. A provider without a passing row gets
//! `unsupported_setting` before anything launches.

use crate::hooks;
use crate::providers::Provider;

pub const SESSION: &str = "session";
pub const INTERACTIVE: &str = "interactive";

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
    let mut rows = ROWS
        .iter()
        .filter(|row| row.provider == provider && row.feature == feature)
        .peekable();
    rows.peek().is_some()
        && rows.all(|row| row.passed && !row.evidence.is_empty())
        && !hooks::evidence_off(provider.name(), feature)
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
