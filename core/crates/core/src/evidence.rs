//! Live evidence per provider and feature on the active transports (Claude
//! print mode with stream-json, Codex exec and App Server).
//!
//! A run may use an opt-in feature with a provider only when every row for
//! that pair passed. A provider without a passing row gets
//! `unsupported_setting` before anything launches.

use crate::hooks;
use crate::platform::Platform;
use crate::providers::{Permission, Provider, Session};

pub const SESSION: &str = "session";
pub const INTERACTIVE: &str = "interactive";
pub(crate) const OUTPUT_SCHEMA: &str = "output_schema";
pub(crate) const REPORTS: &str = "reports";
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RunRoute {
    pub provider: Provider,
    pub platform: Platform,
    pub permission: Permission,
    pub retention: Retention,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retention {
    Ephemeral,
    Persistent,
    Resume,
}

impl RunRoute {
    pub(crate) fn new(
        provider: Provider,
        platform: Platform,
        permission: Permission,
        session: Session<'_>,
    ) -> Self {
        let retention = match session {
            Session::Ephemeral => Retention::Ephemeral,
            Session::Persistent => Retention::Persistent,
            Session::Resume(_) => Retention::Resume,
        };
        Self {
            provider,
            platform,
            permission,
            retention,
        }
    }
}

// Each enabled row needs a passing receipt from the reviewed core and SDK.
const SCHEMA_ROUTES: &[(RunRoute, &str)] = &[
    (
        RunRoute {
            provider: Provider::Claude,
            platform: Platform::Darwin,
            permission: Permission::PromptOnly,
            retention: Retention::Ephemeral,
        },
        "2026-12-15 macOS live receipt, Claude Code 2.1.347",
    ),
    (
        RunRoute {
            provider: Provider::Codex,
            platform: Platform::Darwin,
            permission: Permission::PromptOnly,
            retention: Retention::Ephemeral,
        },
        "2026-12-15 macOS live receipt, codex-cli 0.177.4",
    ),
];

// Each enabled row needs a passing R2c.2 receipt for its exact cell.
const REPORT_ROUTES: &[(RunRoute, &str)] = &[(
    RunRoute {
        provider: Provider::Codex,
        platform: Platform::Darwin,
        permission: Permission::PromptOnly,
        retention: Retention::Ephemeral,
    },
    "2026-12-15 macOS live receipt, codex-cli 0.177.4, gpt-6-luna low",
)];

/// A run opt-in a request may carry. Each feature's name, evidence rows and
/// CLI option (`flag`, in providers) are mapped once, exhaustively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunOptIn {
    OutputSchema,
    Reports,
}

impl RunOptIn {
    pub(crate) const ALL: [Self; 2] = [Self::OutputSchema, Self::Reports];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::OutputSchema => OUTPUT_SCHEMA,
            Self::Reports => REPORTS,
        }
    }

    const fn routes(self) -> &'static [(RunRoute, &'static str)] {
        match self {
            Self::OutputSchema => SCHEMA_ROUTES,
            Self::Reports => REPORT_ROUTES,
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    /// The routes a test enables for every run opt-in.
    pub(crate) static TEST_RUN_ROUTES: Vec<RunRoute>;
}

/// Use the same evidence for inventory and inference of a run opt-in.
pub(crate) fn supports_route(
    opt_in: RunOptIn,
    route: RunRoute,
    _executable: Option<&[String]>,
) -> bool {
    if hooks::evidence_off(route.provider.name(), opt_in.name()) {
        return false;
    }
    // The test runner supplies an explicit fake and a scenario inside its confined root.
    // Live qualification never uses this bypass: it needs the row in the table.
    #[cfg(all(debug_assertions, feature = "schema-fixtures"))]
    if route.permission == Permission::PromptOnly
        && route.retention == Retention::Ephemeral
        && let Some([binary, scenario]) = _executable
        && hooks::get("AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI").as_deref() == Some(binary.as_ref())
        && let Some(root) = hooks::get(hooks::CONFINE)
        && std::path::Path::new(scenario).parent() == Some(std::path::Path::new(&root))
    {
        return true;
    }
    #[cfg(test)]
    if let Ok(allowed) = TEST_RUN_ROUTES.try_with(|rows| rows.contains(&route)) {
        return allowed
            && crate::operation::TEST_DISCOVERY_CANDIDATES
                .try_with(|candidates| {
                    _executable.is_none_or(|argv| {
                        candidates
                            .iter()
                            .any(|path| path == std::path::Path::new(&argv[0]))
                    })
                })
                .unwrap_or_else(|_| {
                    _executable
                        .and_then(|argv| argv.first())
                        .is_some_and(|path| std::path::Path::new(path) == schema_fake_cli())
                });
    }
    opt_in
        .routes()
        .iter()
        .any(|&(candidate, receipt)| candidate == route && !receipt.is_empty())
}

#[cfg(test)]
pub(crate) fn schema_fake_cli() -> &'static std::path::Path {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    static FAKE: OnceLock<PathBuf> = OnceLock::new();
    FAKE.get_or_init(|| {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let fake = fake_cli::executable::fake_cli(&workspace);
        crate::platform::resolve(fake).expect("resolve the test fake CLI")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_verified_routes_enable_run_opt_ins() {
        for provider in Provider::ALL {
            for platform in [Platform::Darwin, Platform::Linux, Platform::Win32] {
                for permission in [Permission::PromptOnly, Permission::WorkspaceRead] {
                    for session in [
                        Session::Ephemeral,
                        Session::Persistent,
                        Session::Resume("id"),
                    ] {
                        let route = RunRoute::new(provider, platform, permission, session);
                        let verified = platform == Platform::Darwin
                            && permission == Permission::PromptOnly
                            && session == Session::Ephemeral;
                        assert_eq!(
                            supports_route(RunOptIn::OutputSchema, route, None),
                            verified
                        );
                        assert_eq!(
                            supports_route(RunOptIn::Reports, route, None),
                            verified && provider == Provider::Codex
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn features_without_rows_are_unsupported() {
        assert!(supports(Provider::Claude, SESSION));
        assert!(supports(Provider::Codex, SESSION));
        assert!(!supports(Provider::Codex, "reports"));
    }
}
