//! Live evidence per provider and feature on the active transports (Claude
//! print mode with stream-json, Codex exec and App Server).
//!
//! A run may use an opt-in feature with a provider only when every row for
//! that pair passed. A provider without a passing row gets
//! `unsupported_setting` before anything launches.

use crate::base::failure::Failure;
use crate::base::hooks;
use crate::system::platform::Platform;
use crate::providers::{Permission, Provider, Session};
use crate::rules::run_rules;

pub const SESSION: &str = "session";
pub const INTERACTIVE: &str = "interactive";
pub(crate) const OUTPUT_SCHEMA: &str = "output_schema";
pub(crate) const REPORTS: &str = "reports";
pub(crate) const ANSWER_DELTAS: &str = "answer_deltas";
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

impl Retention {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Ephemeral => "ephemeral",
            Self::Persistent => "persistent",
            Self::Resume => "resume",
        }
    }
}

// Provider, OS and turn_usage/<profile>/<retention>/<approval mode>.
// Add a row only after the SDK live scenario passes on that route.
// 2026-12-22, build of 4b5c6128, Haiku or gpt-6-luna low, SDK numbers equal to the native
// counters: Claude Code 2.1.353 (macOS app sessions 2.1.354), Codex CLI 0.179.0.
const TURN_USAGE_ROWS: &[(Provider, &str, &str)] = &[
    (Provider::Claude, "darwin", "turn_usage/user_cli/persistent/ask"),
    (Provider::Claude, "linux", "turn_usage/user_cli/persistent/ask"),
    (Provider::Claude, "win32", "turn_usage/user_cli/persistent/ask"),
    (Provider::Claude, "darwin", "turn_usage/app_tools/ephemeral/ask"),
    (Provider::Claude, "linux", "turn_usage/app_tools/ephemeral/ask"),
    (Provider::Claude, "win32", "turn_usage/app_tools/ephemeral/ask"),
    (Provider::Codex, "darwin", "turn_usage/user_cli/persistent/ask"),
    (Provider::Codex, "linux", "turn_usage/user_cli/persistent/ask"),
];

/// The interactive cells enabled on this worker, independent of installation.
pub(crate) fn inventory_interactive(provider: Provider) -> Vec<&'static str> {
    [INTERACTIVE]
        .into_iter()
        .chain(PERMISSION_MODES.iter().map(|(_, feature)| *feature))
        .filter(|feature| supports(provider, feature))
        .chain(TURN_USAGE_ROWS.iter().filter_map(|&(candidate, os, route)| {
            (candidate == provider
                && crate::system::platform::current().is_some_and(|platform| platform.name() == os)
                && !hooks::evidence_off(provider.name(), crate::run::run_usage::TURN_USAGE))
                .then_some(route)
        }))
        .collect()
}

/// Whether an inventory of chats can name this as evidence.
pub(crate) fn known_interactive_evidence(name: &str) -> bool {
    name == INTERACTIVE
        || PERMISSION_MODES.iter().any(|(_, feature)| *feature == name)
        || TURN_USAGE_ROWS.iter().any(|row| row.2 == name)
}

/// Content-free worker evidence for operation-aware inventory, including revocations.
/// Usage receipts qualify default options and do not authorize any launch.
pub(crate) fn inventory_routes(provider: Provider) -> Vec<Vec<&'static str>> {
    let Some(platform) = crate::system::platform::current() else {
        return Vec::new();
    };
    let mut rows: Vec<_> = run_rules::EVIDENCE
        .iter()
        .filter(|row| {
            row.1 == provider.name()
                && row.2 == platform.name()
                && !hooks::evidence_off(provider.name(), row.0)
                && (row.3 != "user_cli" || configured(provider, platform)
                    && (!matches!(row.0, crate::run::run_usage::RUN_USAGE | crate::run::run_usage::LIVE_USAGE)
                        || row.4 == "ephemeral"))
        })
        .map(|row| vec![row.0, row.3, row.4])
        .collect();
    if configured(provider, platform)
        && !rows.contains(&vec!["run_user_cli", "user_cli", "ephemeral"])
    {
        rows.push(vec!["run_user_cli", "user_cli", "ephemeral"]);
    }
    if configured_deltas(provider, platform)
        && !rows.contains(&vec![ANSWER_DELTAS, "user_cli", "ephemeral"])
    {
        rows.push(vec![ANSWER_DELTAS, "user_cli", "ephemeral"]);
    }
    rows
}

/// A run opt-in a request may carry. Each feature's name, evidence rows and
/// CLI option (`flag`, in providers) are mapped once, exhaustively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunOptIn {
    OutputSchema,
    Reports,
    AnswerDeltas,
}

impl RunOptIn {
    pub(crate) const ALL: [Self; 3] = [Self::OutputSchema, Self::Reports, Self::AnswerDeltas];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::OutputSchema => OUTPUT_SCHEMA,
            Self::Reports => REPORTS,
            Self::AnswerDeltas => ANSWER_DELTAS,
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    /// The routes a test enables for every run opt-in.
    pub(crate) static TEST_RUN_ROUTES: Vec<RunRoute>;
}

/// Refuse run features without evidence on the route of `mode`.
pub(crate) fn run_feature_refusal(
    mode: crate::rules::run_rules::RunMode<'_>,
    provider: Provider,
    platform: Platform,
    executable: Option<&[String]>,
) -> Option<Failure> {
    crate::rules::run_rules::refusal(mode, &|feature, target| {
        let opt_in = RunOptIn::ALL
            .into_iter()
            .find(|entry| entry.name() == feature)
            .unwrap();
        let permission = match target.permissions {
            "prompt_only" => Permission::PromptOnly,
            "workspace_read" => Permission::WorkspaceRead,
            "user_cli" => {
                return feature == "answer_deltas"
                    && target.retention == "ephemeral"
                    && configured_deltas(provider, platform);
            }
            _ => unreachable!("generated permissions"),
        };
        let session = match target.retention {
            "ephemeral" => Session::Ephemeral,
            "persistent" => Session::Persistent,
            "resume" => Session::Resume(""),
            _ => unreachable!("generated retention"),
        };
        supports_route(
            opt_in,
            RunRoute::new(provider, platform, permission, session),
            executable,
        )
    })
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
    if let Some(allowed) = test_run_route(route, _executable) {
        return allowed;
    }
    // Each row has a passing receipt from the reviewed core and SDK
    // (src/protocol/run-evidence.json); the SDKs read the same generated rows.
    run_rules::EVIDENCE.contains(&(
        opt_in.name(),
        route.provider.name(),
        route.platform.name(),
        route.permission.name(),
        route.retention.name(),
    ))
}

pub(crate) fn supports_turn_limit(route: RunRoute, _executable: Option<&[String]>) -> bool {
    let feature = crate::rules::turn_limit::FEATURE;
    if hooks::evidence_off(route.provider.name(), feature) {
        return false;
    }
    #[cfg(test)]
    if let Some(allowed) = test_run_route(route, _executable) {
        return allowed;
    }
    run_rules::EVIDENCE.contains(&(
        feature, route.provider.name(), route.platform.name(),
        route.permission.name(), route.retention.name(),
    ))
}

#[cfg(test)]
fn test_run_route(route: RunRoute, executable: Option<&[String]>) -> Option<bool> {
    TEST_RUN_ROUTES.try_with(|rows| rows.contains(&route)
        && crate::run::operation::TEST_DISCOVERY_CANDIDATES
            .try_with(|candidates| {
                executable.is_none_or(|argv| candidates.iter()
                    .any(|path| path == std::path::Path::new(&argv[0])))
            })
            .unwrap_or_else(|_| executable.and_then(|argv| argv.first())
                .is_some_and(|path| std::path::Path::new(path) == schema_fake_cli()))
    ).ok()
}

#[cfg(test)]
pub(crate) fn schema_fake_cli() -> &'static std::path::Path {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    static FAKE: OnceLock<PathBuf> = OnceLock::new();
    FAKE.get_or_init(|| {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let fake = fake_cli::executable::fake_cli(&workspace);
        crate::system::platform::resolve(fake).expect("resolve the test fake CLI")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_usage_opens_only_where_the_live_rows_passed() {
        let open = |provider, os, route| TURN_USAGE_ROWS.contains(&(provider, os, route));
        for os in ["darwin", "linux", "win32"] {
            assert!(open(Provider::Claude, os, "turn_usage/user_cli/persistent/ask"));
            assert!(open(Provider::Claude, os, "turn_usage/app_tools/ephemeral/ask"));
            assert!(!open(Provider::Codex, os, "turn_usage/app_tools/ephemeral/ask"));
        }
        assert!(open(Provider::Codex, "darwin", "turn_usage/user_cli/persistent/ask"));
        assert!(open(Provider::Codex, "linux", "turn_usage/user_cli/persistent/ask"));
        assert!(!open(Provider::Codex, "win32", "turn_usage/user_cli/persistent/ask"));
        assert_eq!(TURN_USAGE_ROWS.len(), 8);
    }

    #[test]
    fn configured_live_evidence_matches_qualified_platforms() {
        for provider in Provider::ALL {
            for platform in [Platform::Darwin, Platform::Linux, Platform::Win32] {
                let enabled = true;
                assert_eq!(configured(provider, platform), enabled);
                assert_eq!(configured_deltas(provider, platform), enabled);
                for policy in ["auto_deny", "auto_approve"] {
                    assert_eq!(
                        run_rules::POLICY_EVIDENCE.contains(&(
                            "run",
                            provider.name(),
                            platform.name(),
                            "ask",
                            "ephemeral",
                            policy
                        )),
                        enabled
                            && (policy == "auto_deny"
                                || provider == Provider::Claude
                                || run_rules::CODEX_AUTO_APPROVE_OS.contains(&platform.name()))
                    );
                }
            }
        }
    }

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
                        for feature in RunOptIn::ALL {
                            let verified = run_rules::EVIDENCE.contains(&(
                                feature.name(),
                                provider.name(),
                                platform.name(),
                                permission.name(),
                                route.retention.name(),
                            ));
                            assert_eq!(supports_route(feature, route, None), verified);
                        }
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

/// Public vocabulary is independent of permission qualification.
pub(crate) use crate::rules::run_rules::CONFIGURED_UNAVAILABLE;
#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_CONFIGURED_ROUTES: Vec<(Provider, Platform)>; }

pub(crate) fn configured(provider: Provider, platform: Platform) -> bool {
    if hooks::evidence_off(provider.name(), "run_user_cli") {
        return false;
    }
    #[cfg(test)]
    if let Ok(allowed) =
        TEST_CONFIGURED_ROUTES.try_with(|rows| rows.contains(&(provider, platform)))
    {
        return allowed;
    }
    run_rules::EVIDENCE.contains(&(
        "run_user_cli",
        provider.name(),
        platform.name(),
        "user_cli",
        "ephemeral",
    )) && !hooks::evidence_off(provider.name(), "run_user_cli")
}

/// Configured native deltas require both independent qualifications.
pub(crate) fn configured_deltas(provider: Provider, platform: Platform) -> bool {
    configured(provider, platform)
        && !hooks::evidence_off(provider.name(), ANSWER_DELTAS)
        && configured_delta_row(provider, platform)
}

#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_CONFIGURED_DELTA_ROUTES: Vec<(Provider, Platform)>; }
fn configured_delta_row(provider: Provider, platform: Platform) -> bool {
    #[cfg(test)]
    if let Ok(allowed) =
        TEST_CONFIGURED_DELTA_ROUTES.try_with(|rows| rows.contains(&(provider, platform)))
    {
        return allowed;
    }
    run_rules::EVIDENCE.contains(&(
        ANSWER_DELTAS,
        provider.name(),
        platform.name(),
        "user_cli",
        "ephemeral",
    ))
}

/// The minimum version in one app tools registry. Rows are added per OS and
/// architecture after full live qualification.
pub(crate) fn app_tools_minimum(
    platform: Platform,
    machine: &str,
    registry: &[(&str, &str, [u32; 3])],
) -> Option<[u32; 3]> {
    #[cfg(test)]
    if let Ok(minimum) = APP_TOOLS_TEST_MINIMUM.try_with(|minimum| *minimum) {
        return Some(minimum);
    }
    registry.iter().find_map(|&(os, arch, version)| {
        (os == platform.name() && arch == machine).then_some(version)
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn macos_installer(provider: Provider) -> bool {
    run_rules::table::MACOS_INSTALLER_ROUTES.contains(&provider.name())
}

#[cfg(test)]
tokio::task_local! { pub(crate) static APP_TOOLS_TEST_MINIMUM: [u32; 3]; }
