//! Static run-mode rules: which run features a selection excludes, and why.
//!
//! One ordered table (`x-run-mode-rules` in `src/protocol/schema/run.schema.json`)
//! is generated into `run_rules/table.rs` and into each SDK, so the core and
//! the SDKs refuse a request with the same code and words before any CLI
//! starts. Evaluation reads only the selection and an evidence predicate: no
//! probe, flag, path or login.
#[rustfmt::skip]
pub(crate) mod table;

use crate::base::failure::Failure;
use crate::system::platform::Platform;
pub(crate) use table::{
    AUTH_PLANS, CHECK_PROMPT_SIZE, COMPACTION_MESSAGE_BYTES, COMPACTION_PLACES, CONFIGURED_SHAPE, CONFIGURED_UNAVAILABLE,
    EVENT_WINDOW_BYTES, EVENT_WINDOW_FRAMES, EVIDENCE, MAX_PROMPT_BYTES, PERSISTENT_SESSION_COMMANDS, POLICY_ELEVATED, POLICY_EVIDENCE,
    POLICY_INVALID, POLICY_MODES, POLICY_UNAVAILABLE, POLICY_VALUES, RECEIPT_BYTES, RECEIPT_FRAMES, TITLE_PERMITS,
    TRUST_MESSAGE_MALFORMED_TOKEN,
};

/// Use the same generated disabled-cell text for discovery and request failures.
pub(crate) fn policy_unavailable(
    operation: &str,
    provider: &str,
    os: &str,
    mode: &str,
    retention: &str,
    policy: &str,
) -> &'static str {
    table::POLICY_DISABLED
        .iter()
        .find_map(|&(op, p, platform, m, keep, choice, message)| {
            ((op, p, platform, m, keep, choice)
                == (operation, provider, os, mode, retention, policy))
                .then_some(message)
        })
        .unwrap_or(POLICY_UNAVAILABLE)
}

type NativeToolRoute = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    Option<[u32; 3]>,
    bool,
);

/// Check the provisional route table before selecting any provider switches.
pub(crate) fn native_tool_candidate(
    tool: &str,
    provider: &str,
    platform: &str,
    permissions: &str,
    retention: &str,
) -> bool {
    native_tool_route(tool, provider, platform, permissions, retention).is_some()
}

fn native_tool_route(
    tool: &str,
    provider: &str,
    platform: &str,
    permissions: &str,
    retention: &str,
) -> Option<&'static NativeToolRoute> {
    table::NATIVE_TOOL_CANDIDATES.iter().find(|row| {
        (row.0, row.1, row.2, row.3, row.4, row.5)
            == (tool, provider, platform, "run", permissions, retention)
    })
}

/// The minimum version and live status of a route the table names.
pub(crate) fn native_tool_facts(
    tool: &str,
    provider: &str,
    platform: &str,
    permissions: &str,
    retention: &str,
) -> Option<(Option<[u32; 3]>, bool)> {
    native_tool_route(tool, provider, platform, permissions, retention).map(|row| (row.6, row.7))
}

/// The oldest CLI version of a route that names one.
pub(crate) fn native_tool_minimum(tool: &str, provider: &str, platform: &str) -> Option<[u32; 3]> {
    native_tool_route(tool, provider, platform, "prompt_only", "ephemeral")?.6
}

/// A tool of the closed vocabulary and the providers that map it.
pub(crate) type NativeTool = (&'static str, &'static [&'static str]);

fn invalid_tools() -> Failure {
    Failure::invalid_request(table::NATIVE_INVALID).with_native_tool(
        "native_tools",
        "invalid",
        table::NATIVE_INVALID_REMEDY,
    )
}

/// Check the closed vocabulary before a selection value reaches any text.
pub(crate) fn tool_selection<'a>(
    names: impl IntoIterator<Item = Option<&'a str>>,
) -> Result<Vec<NativeTool>, Failure> {
    let mut selected = Vec::new();
    for tool in names {
        let Some(entry) = table::NATIVE_TOOLS.iter().find(|(name, _)| Some(*name) == tool) else {
            return Err(invalid_tools());
        };
        if selected.contains(entry) {
            return Err(invalid_tools());
        }
        selected.push(*entry);
    }
    Ok(selected)
}

/// Check the destination spelling without touching the filesystem. `present`
/// tells whether the request names a destination at all.
pub(crate) fn artifact_dir_failure(
    selected: &[NativeTool],
    present: bool,
    path: Option<&str>,
) -> Option<Failure> {
    let image = selected.iter().any(|(name, _)| *name == "image_generation");
    if (!present && !image)
        || (image && path.is_some_and(|path| !path.is_empty() && !path.contains('\0')))
    {
        return None;
    }
    Some(
        Failure::invalid_request(table::NATIVE_ARTIFACT_DIR).with_native_tool(
            "image_generation",
            "invalid",
            table::NATIVE_ARTIFACT_REMEDY,
        ),
    )
}

/// The first tool whose route is closed. `resume` is read from `retention`.
pub(crate) fn tool_failure(
    selected: &[NativeTool],
    provider: &str,
    permissions: &str,
    retention: &str,
    composed: bool,
    platform: Option<Platform>,
) -> Option<Failure> {
    let configured = permissions == "user_cli";
    let resume = retention == "resume";
    let platform = platform.map(Platform::name).unwrap_or_default();
    let (tool, providers) = *selected.iter().find(|(tool, _)| {
        composed || !native_tool_candidate(tool, provider, platform, permissions, retention)
    })?;
    let (reason, message, remedy) = if configured {
        (
            "configured",
            table::NATIVE_CONFIGURED,
            table::NATIVE_CONFIGURED_REMEDY,
        )
    } else if resume {
        ("resume", table::NATIVE_RESUME, table::NATIVE_RESUME_REMEDY)
    } else if provider == "codex" && tool == "web_search" && retention == "ephemeral" {
        (
            "unverified",
            table::NATIVE_CODEX_SEARCH_UNAVAILABLE,
            table::NATIVE_REMEDY,
        )
    } else if providers.is_empty() {
        ("deferred", table::NATIVE_DEFERRED, table::NATIVE_REMEDY)
    } else if !providers.contains(&provider) {
        ("unmapped", table::NATIVE_UNMAPPED, table::NATIVE_REMEDY)
    } else {
        ("unverified", table::NATIVE_UNVERIFIED, table::NATIVE_REMEDY)
    };
    Some(
        Failure::unsupported(format!("{message} {remedy}"))
            .with_native_tool(tool, reason, remedy),
    )
}

/// (feature, provider, os, permissions, retention) of one verified route.
pub(crate) type AdmissionRoute = (
    &'static str, &'static str, &'static str, &'static str, &'static str, &'static str,
    Option<[u32; 3]>,
);

#[cfg(test)]
tokio::task_local! {
    /// The admission rows a test uses in place of the generated ones.
    pub(crate) static TEST_ADMISSION_ROUTES: Vec<AdmissionRoute>;
}

/// The floor of an image run, with the guard's where windows are asked for.
/// None unless every receipt of the combination exists.
pub(crate) fn image_floor(
    provider: &str,
    guard_provider: &str,
    os: &str,
    windows: &[crate::account::auth::LimitKind],
) -> Option<[u32; 3]> {
    let floor = admission_evidence(crate::run::image_input::FEATURE, provider, os, "")?;
    if windows.is_empty() {
        return Some(floor);
    }
    let combined = admission_evidence("usage_headroom_with_images", guard_provider, os, "")?;
    windows.iter().try_fold(floor.max(combined), |minimum, window| {
        let guard = crate::rules::usage_headroom::FEATURE;
        admission_evidence(guard, guard_provider, os, window.name()).map(|own| minimum.max(own))
    })
}

pub(crate) fn admission_evidence(
    feature: &str, provider: &str, os: &str, window: &str,
) -> Option<[u32; 3]> {
    #[cfg(test)]
    if let Ok(floor) = TEST_ADMISSION_ROUTES.try_with(|rows| admission_floor(rows, feature, provider, os, window)) {
        return floor;
    }
    admission_floor(table::ADMISSION_ROUTES, feature, provider, os, window)
}

fn admission_floor(
    rows: &[AdmissionRoute], feature: &str, provider: &str, os: &str, window: &str,
) -> Option<[u32; 3]> {
    rows.iter().find_map(|&(name, candidate, host, permissions, retention, kind, floor)| {
        (name == feature && candidate == provider && host == os && permissions == "prompt_only"
            && retention == "ephemeral" && kind == window).then_some(floor?)
    })
}

type Route = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

/// One run feature and its wording: `label` names it in a list, `subject`
/// is the singular subject of a reason that names it alone, and `keep` and
/// `omit` are its remedy clauses.
struct Feature {
    name: &'static str,
    label: &'static str,
    subject: &'static str,
    keep: &'static str,
    omit: &'static str,
    future: &'static [(&'static str, &'static str)],
}

/// One ordered exclusion. An empty selector list matches every value; a
/// fallback rule names the requested features without evidence and applies
/// only when no earlier rule matched.
struct Rule {
    provider: &'static [&'static str],
    os: &'static [&'static str],
    permissions: &'static [&'static str],
    retention: &'static [&'static str],
    features: &'static [&'static str],
    min_features: usize,
    fallback: bool,
    code: &'static str,
    reason: &'static str,
}

/// A run's static selection in request spelling. `retention` is
/// `ephemeral`, `persistent` or `resume`.
#[derive(Clone, Copy)]
pub(crate) struct RunMode<'a> {
    pub provider: &'a str,
    pub os: &'a str,
    pub permissions: &'a str,
    pub retention: &'a str,
    pub features: &'a [&'a str],
}

/// The permission profiles the run rules know.
pub(crate) fn permissions() -> impl Iterator<Item = &'static str> {
    table::PERMISSIONS_LABELS.iter().map(|&(name, _)| name)
}

impl RunMode<'_> {
    /// The requested features in table order, whatever order the caller used.
    fn requested(&self) -> impl Iterator<Item = &'static str> + '_ {
        table::FEATURES
            .iter()
            .map(|feature| feature.name)
            .filter(|name| self.features.contains(name))
    }
}

/// Whether `feature` has evidence on the route of `mode`.
pub(crate) type Eligible<'e> = &'e dyn Fn(&str, RunMode<'_>) -> bool;

/// Public feature label from the error registry, for installation failures.
pub(crate) fn feature_label(name: &str) -> &'static str {
    wording(name).label
}

/// A selection failure whose safe wording comes from the schema table.
pub(crate) fn validation_failure(name: &str) -> Failure {
    Failure::invalid_request(label(table::VALIDATION_MESSAGES, name))
}

/// A safe selector-domain error, with no supplied value in the message.
pub(crate) fn invalid_selector(parameter: &str) -> Failure {
    let domain = label(table::SELECTOR_DOMAINS, parameter);
    let mut failure = validation_failure("selector");
    failure.message = failure
        .message
        .replace("{parameter}", parameter)
        .replace("{domain}", domain);
    failure
}

/// The refusal for a selection the rules exclude: every matching reason in
/// table order, then one alternative per requested feature.
pub(crate) fn refusal(mode: RunMode<'_>, eligible: Eligible<'_>) -> Option<Failure> {
    let reasons = reasons(mode, eligible);
    let code = reasons.first()?.0;
    let mut parts: Vec<String> = reasons.into_iter().map(|(_, text)| text).collect();
    parts.extend(
        mode.requested()
            .map(|feature| alternative(feature, mode, eligible)),
    );
    Some(Failure::new(code, parts.join(" ")))
}

fn reasons(mode: RunMode<'_>, eligible: Eligible<'_>) -> Vec<(&'static str, String)> {
    let selects = |values: &[&str], value: &str| values.is_empty() || values.contains(&value);
    let mut found = Vec::new();
    for rule in table::RULES {
        let named: Vec<&str> = if rule.fallback {
            if !found.is_empty() {
                break;
            }
            let missing = mode.requested()
                // Usage receipts qualify discovery without adding a run option or remedy.
                .chain(
                    table::RUN_USAGE_FEATURES
                        .iter()
                        .copied()
                        .filter(|name| mode.features.contains(name)),
                )
                .filter(|feature| !eligible(feature, mode));
            found.extend(missing.map(|feature| (rule.code, render(rule.reason, mode, &[feature]))));
            break;
        } else if mode.requested().count() >= rule.min_features
            && selects(rule.provider, mode.provider)
            && selects(rule.os, mode.os)
            && selects(rule.permissions, mode.permissions)
            && selects(rule.retention, mode.retention)
        {
            mode.requested()
                .filter(|feature| selects(rule.features, feature))
                .collect()
        } else {
            continue;
        };
        if !named.is_empty() {
            found.push((rule.code, render(rule.reason, mode, &named)));
        }
    }
    found
}

/// One eligible fresh ephemeral selection for `feature` alone: the current
/// profile if it qualifies, else the fallback profile. Without evidence for
/// either, the provider's own alternative, or else the build it needs.
fn alternative(feature: &str, mode: RunMode<'_>, eligible: Eligible<'_>) -> String {
    // A configured run keeps its provider's own configured alternative.
    if mode.permissions == "user_cli"
        && let Some(own) = configured_alternative(feature, mode, eligible)
    {
        return own;
    }
    let only = [feature];
    let fresh = |permissions| RunMode {
        permissions,
        retention: table::RETENTION,
        features: &only,
        ..mode
    };
    let mut target = fresh(mode.permissions);
    if !reasons(target, eligible).is_empty() {
        target = fresh(table::FALLBACK_PERMISSIONS);
    }
    let mut settings: Vec<String> = table::SETTINGS
        .iter()
        .map(|clause| {
            clause.replace("{permissions}", target.permissions).replace(
                "workspace_trusted=False",
                if target.permissions == "user_cli" {
                    "workspace_trusted=True"
                } else {
                    "workspace_trusted=False"
                },
            )
        })
        .collect();
    settings.extend(table::FEATURES.iter().map(|entry| {
        let clause = if entry.name == feature {
            entry.keep
        } else {
            entry.omit
        };
        clause.to_owned()
    }));
    let text = table::ALTERNATIVE
        .replace("{feature}", wording(feature).label)
        .replace("{settings}", &settings.join(", "));
    if reasons(target, eligible).is_empty() {
        return text;
    }
    if let Some(own) = configured_alternative(feature, mode, eligible) {
        return own;
    }
    let build = table::MISSING_BUILD
        .replace("{provider}", label(table::PROVIDER_LABELS, mode.provider))
        .replace("{capability}", feature)
        .replace("{permissions}", target.permissions)
        .replace(
            "{retention}",
            label(table::RETENTION_LABELS, target.retention),
        );
    format!("{build} {text}")
}

/// The provider's own alternative in the configured mode, if it has one,
/// without its build prerequisite where a configured run is eligible.
fn configured_alternative(feature: &str, mode: RunMode<'_>, eligible: Eligible<'_>) -> Option<String> {
    let (_, text) = wording(feature)
        .future
        .iter()
        .find(|(provider, _)| *provider == mode.provider)?;
    let only = [feature];
    let target = RunMode {
        permissions: "user_cli",
        retention: "ephemeral",
        features: &only,
        ..mode
    };
    if !reasons(target, eligible).is_empty() {
        return Some((*text).to_owned());
    }
    Some(text.split_once(". ").expect("future build prerequisite").1.to_owned())
}

fn render(template: &str, mode: RunMode<'_>, features: &[&str]) -> String {
    let join = |part: fn(&Feature) -> &'static str| -> String {
        let parts: Vec<&str> = features
            .iter()
            .map(|name| {
                if table::RUN_USAGE_FEATURES.contains(name) {
                    *name
                } else {
                    part(wording(name))
                }
            })
            .collect();
        parts.join(", ")
    };
    template
        .replace("{provider}", label(table::PROVIDER_LABELS, mode.provider))
        .replace("{features}", &join(|feature| feature.label))
        .replace("{subject}", &join(|feature| feature.subject))
        .replace("{os}", label(table::OS_LABELS, mode.os))
        .replace(
            "{permissions}",
            label(table::PERMISSIONS_LABELS, mode.permissions),
        )
        .replace(
            "{retention}",
            label(table::RETENTION_LABELS, mode.retention),
        )
}

/// The wording of a feature; callers pass only table features.
fn wording(name: &str) -> &'static Feature {
    table::FEATURES
        .iter()
        .find(|feature| feature.name == name)
        .expect("run features come from the generated table")
}

/// The closed label of a selector value; callers pass only table values.
fn label(labels: &[(&str, &'static str)], value: &str) -> &'static str {
    labels
        .iter()
        .find_map(|&(name, label)| (name == value).then_some(label))
        .expect("run-mode selector values come from the generated table")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packaged(feature: &str, mode: RunMode<'_>) -> bool {
        EVIDENCE.iter().any(|&route| {
            route
                == (
                    feature,
                    mode.provider,
                    mode.os,
                    mode.permissions,
                    mode.retention,
                )
        })
    }

    fn check(mode: RunMode<'_>, eligible: Eligible<'_>) -> Option<(&'static str, String)> {
        refusal(mode, eligible).map(|failure| (failure.code, failure.message))
    }

    fn mode<'a>(
        provider: &'a str,
        os: &'a str,
        permissions: &'a str,
        retention: &'a str,
        features: &'a [&'a str],
    ) -> RunMode<'a> {
        RunMode {
            provider,
            os,
            permissions,
            retention,
            features,
        }
    }

    // Each expected text is written by hand; the SDK tests repeat the same literals.
    const SCHEMA_FRESH: &str = "For structured output (output_schema), use permissions=\"prompt_only\", workspace_trusted=False, session=\"ephemeral\", omit resume_session_id, keep output_schema, omit reports, answer_deltas=False, omit approval_policy, omit approval_timeout_seconds.";
    const REPORTS_FRESH: &str = "For task reports (reports), use permissions=\"prompt_only\", workspace_trusted=False, session=\"ephemeral\", omit resume_session_id, omit output_schema, keep reports, answer_deltas=False, omit approval_policy, omit approval_timeout_seconds.";

    #[test]
    fn validation_messages_keep_the_public_literals() {
        assert_eq!(
            validation_failure("deadline").message,
            "The deadline must be a finite number of seconds above zero."
        );
        assert_eq!(
            invalid_selector("permissions").message,
            "Invalid permissions. Expected prompt_only, workspace_read or user_cli."
        );
        assert_eq!(
            validation_failure("retention_pair").message,
            "resume_session_id requires session=\"persistent\". Remove resume_session_id to start fresh."
        );
    }

    #[test]
    fn verified_routes_and_plain_runs_pass() {
        for &(feature, provider, os, permissions, retention) in EVIDENCE {
            if matches!(feature, "run_user_cli" | "max_turns") {
                continue; // Gated by configured evidence and by turn_limit::check, not this evaluator.
            }
            let features = [feature];
            let selection = mode(provider, os, permissions, retention, &features);
            assert!(check(selection, &packaged).is_none());
            let without_row = |name: &str, candidate: RunMode<'_>| {
                (
                    name,
                    candidate.provider,
                    candidate.os,
                    candidate.permissions,
                    candidate.retention,
                ) != (feature, provider, os, permissions, retention)
                    && packaged(name, candidate)
            };
            let (code, message) =
                check(selection, &without_row).expect("missing evidence refuses the route");
            assert_eq!(code, "unsupported_setting");
            assert!(message.contains("is unverified"), "{message}");
        }
        for provider in ["claude", "codex"] {
            // Plain runs keep their established result paths.
            let plain = mode(provider, "linux", "workspace_read", "resume", &[]);
            assert!(check(plain, &packaged).is_none());
        }
    }

    #[test]
    fn missing_usage_receipts_have_one_reason_per_feature() {
        let selection = mode(
            "claude",
            "darwin",
            "prompt_only",
            "ephemeral",
            &["run_usage", "live_usage"],
        );
        let (code, message) = check(selection, &|_, _| false).unwrap();
        assert_eq!(code, "unsupported_setting");
        assert!(message.contains("Claude run_usage is unverified"));
        assert!(message.contains("Claude live_usage is unverified"));
    }

    #[test]
    fn a_combination_names_every_feature_and_one_alternative_each() {
        let both = mode(
            "claude",
            "linux",
            "prompt_only",
            "ephemeral",
            &["reports", "output_schema"],
        );
        let expected = format!(
            "Claude cannot combine structured output (output_schema), task reports (reports) in one run. {SCHEMA_FRESH} Requires a Claude build and worker advertising reports for prompt_only and fresh ephemeral. {REPORTS_FRESH}"
        );
        assert_eq!(
            check(both, &packaged),
            Some(("unsupported_setting", expected))
        );
    }

    #[test]
    fn every_matching_exclusion_joins_in_table_order() {
        let codex = mode(
            "codex",
            "linux",
            "workspace_read",
            "persistent",
            &["reports"],
        );
        let expected = format!(
            "Codex task reports (reports) require fresh ephemeral exec instructions. Codex task reports (reports) cannot use permissions=\"workspace_read\" on Linux. Workspace reads require macOS. {REPORTS_FRESH}"
        );
        assert_eq!(
            check(codex, &packaged),
            Some(("unsupported_setting", expected))
        );
        let windows = mode(
            "claude",
            "win32",
            "workspace_read",
            "ephemeral",
            &["output_schema"],
        );
        let expected = format!(
            "Claude structured output (output_schema) cannot use permissions=\"workspace_read\" on Windows. Workspace reads require macOS. {SCHEMA_FRESH}"
        );
        assert_eq!(
            check(windows, &packaged),
            Some(("unsupported_setting", expected))
        );
    }

    #[test]
    fn a_route_without_evidence_is_unverified_with_a_verified_alternative() {
        let resume = mode(
            "claude",
            "darwin",
            "workspace_read",
            "resume",
            &["output_schema"],
        );
        let expected = format!(
            "Claude structured output (output_schema) is unverified for permissions=\"workspace_read\" with persistent resume on macOS in this build. {SCHEMA_FRESH}"
        );
        assert_eq!(
            check(resume, &packaged),
            Some(("unsupported_setting", expected))
        );
        // A plural feature label still reads as one subject with "is".
        let reports = mode("claude", "linux", "prompt_only", "ephemeral", &["reports"]);
        let expected = format!(
            "Claude task reporting (reports) is unverified for permissions=\"prompt_only\" with fresh ephemeral on Linux in this build. Requires a Claude build and worker advertising reports for prompt_only and fresh ephemeral. {REPORTS_FRESH}"
        );
        assert_eq!(
            check(reports, &packaged),
            Some(("unsupported_setting", expected))
        );
    }

    #[test]
    fn codex_d_cannot_read_the_workspace_and_names_the_fresh_route() {
        let d = "For live answer deltas (answer_deltas=True), use permissions=\"prompt_only\", workspace_trusted=False, session=\"ephemeral\", omit resume_session_id, omit output_schema, omit reports, answer_deltas=True, omit approval_policy, omit approval_timeout_seconds.";
        for (os, label) in [
            ("darwin", "macOS"),
            ("linux", "Linux"),
            ("win32", "Windows"),
        ] {
            for retention in ["ephemeral", "persistent", "resume"] {
                let selection = mode("codex", os, "workspace_read", retention, &["answer_deltas"]);
                let mut expected = "Codex live answer deltas (answer_deltas=True) are unavailable with permissions=\"workspace_read\". A restricted Codex run streams on a thread without a shell tool, which Codex needs to read the workspace. ".to_owned();
                if os != "darwin" {
                    expected.push_str(&format!("Codex live answer deltas (answer_deltas=True) cannot use permissions=\"workspace_read\" on {label}. Workspace reads require macOS. "));
                }
                expected.push_str(d);
                // Even arbitrary test evidence cannot lift an inherent exclusion.
                assert_eq!(
                    check(selection, &|_, _| true),
                    Some(("unsupported_setting", expected))
                );
            }
        }
        // Without evidence for the restricted route the configured one is named.
        let prompt = mode("codex", "win32", "prompt_only", "ephemeral", &["answer_deltas"]);
        let (_, message) = check(prompt, &|_, _| false).unwrap();
        assert!(message.contains("run_user_cli_answer_deltas"), "{message}");
    }

    #[test]
    fn claude_s_plus_d_matches_the_plan_and_unverified_d_stays_off() {
        let d = "For live answer deltas (answer_deltas=True), use permissions=\"prompt_only\", workspace_trusted=False, session=\"ephemeral\", omit resume_session_id, omit output_schema, omit reports, answer_deltas=True, omit approval_policy, omit approval_timeout_seconds.";
        let both = mode(
            "claude",
            "darwin",
            "prompt_only",
            "ephemeral",
            &["output_schema", "answer_deltas"],
        );
        let expected = format!(
            "Claude cannot combine structured output (output_schema), live answer deltas (answer_deltas=True) in one run. {SCHEMA_FRESH} {d}"
        );
        assert_eq!(
            check(both, &|_, _| true),
            Some(("unsupported_setting", expected))
        );
        let only = mode(
            "claude",
            "darwin",
            "prompt_only",
            "ephemeral",
            &["answer_deltas"],
        );
        assert_eq!(
            check(only, &|_, _| false),
            Some((
                "unsupported_setting",
                format!(
                    "Claude live answer streaming (answer_deltas=True) is unverified for permissions=\"prompt_only\" with fresh ephemeral on macOS in this build. Requires a Claude build and worker advertising answer_deltas for prompt_only and fresh ephemeral. {d}"
                )
            ))
        );
    }

    /// Every selection of the table's domains, with each feature subset.
    fn every_mode(each: &mut dyn FnMut(RunMode<'_>)) {
        let names = |labels: &[(&'static str, &str)]| -> Vec<&'static str> {
            labels.iter().map(|&(name, _)| name).collect()
        };
        let features: Vec<&str> = table::FEATURES.iter().map(|feature| feature.name).collect();
        let subsets: Vec<Vec<&str>> = (0..1usize << features.len())
            .map(|bits| {
                features
                    .iter()
                    .enumerate()
                    .filter(|&(index, _)| bits & (1 << index) != 0)
                    .map(|(_, &name)| name)
                    .collect()
            })
            .collect();
        for provider in names(table::PROVIDER_LABELS) {
            for os in names(table::OS_LABELS) {
                for permissions in names(table::PERMISSIONS_LABELS) {
                    for retention in names(table::RETENTION_LABELS) {
                        for subset in &subsets {
                            each(mode(provider, os, permissions, retention, subset));
                        }
                    }
                }
            }
        }
    }

    /// Replay each rendered alternative as a request: it passes unless it
    /// names a build, and it names a build only when the fallback profile
    /// fails too.
    #[test]
    fn every_alternative_is_eligible_or_names_the_missing_build() {
        let anything = |_: &str, _: RunMode<'_>| true;
        let nothing = |_: &str, _: RunMode<'_>| false;
        let codex_only =
            |feature: &str, mode: RunMode<'_>| mode.provider == "codex" && packaged(feature, mode);
        let predicates: [Eligible<'_>; 4] = [&packaged, &anything, &nothing, &codex_only];
        for eligible in predicates {
            let mut checked = 0;
            every_mode(&mut |selection| {
                let Some((_, message)) = check(selection, eligible) else {
                    return;
                };
                let sentences: Vec<&str> = message.split(". ").collect();
                let requested: Vec<&str> = selection.requested().collect();
                let alternatives = sentences
                    .iter()
                    .filter(|sentence| sentence.starts_with("For "))
                    .count();
                // A provider's own alternative stands where no restricted run qualifies.
                let current: Vec<_> = requested
                    .iter()
                    .filter(|feature| {
                        let only = [**feature];
                        let restricted = mode(
                            selection.provider, selection.os, table::FALLBACK_PERMISSIONS, "ephemeral", &only,
                        );
                        (selection.permissions != "user_cli" && check(restricted, eligible).is_none())
                            || !wording(feature)
                                .future
                                .iter()
                                .any(|(provider, _)| *provider == selection.provider)
                    })
                    .copied()
                    .collect();
                assert_eq!(alternatives, current.len(), "{message}");
                for feature in current {
                    let entry = wording(feature);
                    let opening = format!("For {}, use permissions=\"", entry.label);
                    let index = sentences
                        .iter()
                        .position(|sentence| sentence.starts_with(&opening))
                        .unwrap_or_else(|| panic!("no alternative for {feature}: {message}"));
                    let rest = &sentences[index][opening.len()..];
                    let permissions = &rest[..rest.find('"').expect("closing quote")];
                    for other in table::FEATURES {
                        let clause = if other.name == feature {
                            other.keep
                        } else {
                            other.omit
                        };
                        assert!(rest.contains(clause), "{message}");
                    }
                    assert!(rest.contains("session=\"ephemeral\""), "{message}");
                    let build = index > 0 && sentences[index - 1].starts_with("Requires a ");
                    let only = [feature];
                    let replay = mode(
                        selection.provider,
                        selection.os,
                        permissions,
                        "ephemeral",
                        &only,
                    );
                    assert_eq!(check(replay, eligible).is_some(), build, "{message}");
                    if build {
                        let fallback = RunMode {
                            permissions: table::FALLBACK_PERMISSIONS,
                            ..replay
                        };
                        assert!(check(fallback, eligible).is_some(), "{message}");
                    }
                }
                // No message carries a path, an ID or a raw selector the table does not label.
                assert!(!message.contains('/'), "{message}");
                checked += 1;
            });
            assert!(checked > 0);
        }
    }

    #[test]
    fn the_alternative_keeps_an_eligible_requested_profile() {
        let read = |feature: &str, mode: RunMode<'_>| {
            feature == "output_schema" && mode.retention == "ephemeral"
        };
        let persistent = mode(
            "codex",
            "darwin",
            "workspace_read",
            "persistent",
            &["output_schema"],
        );
        assert_eq!(
            check(persistent, &read),
            Some((
                "unsupported_setting",
                "Codex structured output (output_schema) is unverified for permissions=\"workspace_read\" with fresh persistent on macOS in this build. For structured output (output_schema), use permissions=\"workspace_read\", workspace_trusted=False, session=\"ephemeral\", omit resume_session_id, keep output_schema, omit reports, answer_deltas=False, omit approval_policy, omit approval_timeout_seconds.".to_owned()
            ))
        );
        // An exclusion is static: evidence never lifts it.
        let anything = |_: &str, _: RunMode<'_>| true;
        let reports = mode("codex", "darwin", "prompt_only", "resume", &["reports"]);
        assert_eq!(
            check(reports, &anything),
            Some((
                "unsupported_setting",
                format!(
                    "Codex task reports (reports) require fresh ephemeral exec instructions. {REPORTS_FRESH}"
                )
            ))
        );
    }

    #[test]
    fn the_generated_table_matches_the_core_vocabulary() {
        use crate::rules::evidence::{Retention, RunOptIn};
        use crate::system::platform::Platform;
        use crate::providers::{Permission, Provider};
        let features: Vec<&str> = table::FEATURES.iter().map(|feature| feature.name).collect();
        assert_eq!(features, RunOptIn::ALL.map(RunOptIn::name));
        let names = |labels: &[(&'static str, &str)]| -> Vec<&'static str> {
            labels.iter().map(|&(name, _)| name).collect()
        };
        let mut providers = Provider::ALL.map(Provider::name);
        providers.sort_unstable();
        assert_eq!(names(table::PROVIDER_LABELS), providers);
        assert_eq!(
            names(table::OS_LABELS),
            [Platform::Darwin, Platform::Linux, Platform::Win32].map(Platform::name)
        );
        assert_eq!(
            names(table::PERMISSIONS_LABELS),
            [
                Permission::PromptOnly.name(),
                Permission::WorkspaceRead.name(),
                "user_cli"
            ]
        );
        assert_eq!(
            names(table::RETENTION_LABELS),
            [
                Retention::Ephemeral,
                Retention::Persistent,
                Retention::Resume
            ]
            .map(Retention::name)
        );
        assert!(table::RULES.last().is_some_and(|rule| rule.fallback));
    }
}

/// Where the Codex `auto_approve` cell is open. An OS joins with its own live rows.
#[cfg(test)]
pub(crate) const CODEX_AUTO_APPROVE_OS: &[&str] = &["darwin", "linux", "win32"];

#[cfg(test)]
mod policy_disabled_tests {
    #[test]
    fn disabled_policy_wording_matches_each_provider_and_os_cell() {
        for (provider, label, reason) in [
            ("codex", "Codex", "file-change scope qualification incomplete"),
            (
                "claude",
                "Claude",
                "file-tool scope qualification incomplete",
            ),
        ] {
            for (os, os_label) in [
                ("darwin", "macOS"),
                ("linux", "Linux"),
                ("win32", "Windows"),
            ] {
                if provider == "codex" && !super::CODEX_AUTO_APPROVE_OS.contains(&os) {
                    let expected = format!(
                        "auto_approve is unavailable for configured {label} runs on {os_label}: {reason}. Omit approval_policy and handle approvals with events() and reply(), or use approval_policy=\"auto_deny\" on a qualified worker."
                    );
                    assert_eq!(
                        super::policy_unavailable(
                            "run",
                            provider,
                            os,
                            "ask",
                            "ephemeral",
                            "auto_approve"
                        ),
                        expected
                    );
                    if os == crate::system::platform::current().unwrap().name() {
                        let failure = crate::session::approval::check_policy(
                            crate::system::platform::current(),
                            Some(&serde_json::json!("auto_approve")),
                            "run",
                            provider,
                            "ask",
                            "ephemeral",
                        )
                        .unwrap_err();
                        assert_eq!(failure.code, "unsupported_setting");
                        assert_eq!(failure.message, expected);
                    }
                } else {
                    assert!(super::POLICY_EVIDENCE.contains(&(
                        "run",
                        provider,
                        os,
                        "ask",
                        "ephemeral",
                        "auto_approve"
                    )));
                }
                assert_eq!(
                    super::policy_unavailable(
                        "interactive",
                        provider,
                        os,
                        "ask",
                        "ephemeral",
                        "auto_approve"
                    ),
                    super::POLICY_UNAVAILABLE
                );
            }
        }
    }
}
