//! Static run-mode rules: which run features a selection excludes, and why.
//!
//! One ordered table (`x-run-mode-rules` in `protocol/schema/run.schema.json`)
//! is generated into `run_rules/table.rs` and into each SDK, so the core and
//! the SDKs refuse a request with the same code and words before any CLI
//! starts. Evaluation reads only the selection and an evidence predicate: no
//! probe, flag, path or login.
// The run path adopts `refusal` together with the SDK preflight, so both
// languages switch to these words in the same revision.
#![cfg_attr(
    not(test),
    expect(dead_code, reason = "activated with the SDK preflight")
)]

#[rustfmt::skip]
mod table;

use crate::failure::Failure;
pub(crate) use table::EVIDENCE;

/// (feature, provider, os, permissions, retention) of one verified route.
pub(crate) type Route = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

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

impl RunMode<'_> {
    /// The requested features in table order, whatever order the caller used.
    fn requested(&self) -> impl Iterator<Item = &'static str> + '_ {
        table::FEATURES
            .iter()
            .map(|&(name, _)| name)
            .filter(|name| self.features.contains(name))
    }
}

/// Whether `feature` has evidence on the route of `mode`.
pub(crate) type Eligible<'e> = &'e dyn Fn(&str, RunMode<'_>) -> bool;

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
            mode.requested()
                .filter(|feature| !eligible(feature, mode))
                .collect()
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
/// either, the text names the build it needs instead of a local switch.
fn alternative(feature: &str, mode: RunMode<'_>, eligible: Eligible<'_>) -> String {
    let only = [feature];
    let fresh = |permissions| RunMode {
        permissions,
        retention: "ephemeral",
        features: &only,
        ..mode
    };
    let mut target = fresh(mode.permissions);
    if !reasons(target, eligible).is_empty() {
        target = fresh(table::FALLBACK_PERMISSIONS);
    }
    let mut settings = vec![
        format!("permissions=\"{}\"", target.permissions),
        "session=\"ephemeral\"".to_owned(),
        "omit resume_session_id".to_owned(),
    ];
    settings.extend(table::FEATURES.iter().map(|&(name, _)| {
        let action = if name == feature { "keep" } else { "omit" };
        format!("{action} {name}")
    }));
    let text = table::ALTERNATIVE
        .replace("{feature}", label(table::FEATURES, feature))
        .replace("{settings}", &settings.join(", "));
    if reasons(target, eligible).is_empty() {
        return text;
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

fn render(template: &str, mode: RunMode<'_>, features: &[&str]) -> String {
    let features: Vec<&str> = features
        .iter()
        .map(|feature| label(table::FEATURES, feature))
        .collect();
    template
        .replace("{provider}", label(table::PROVIDER_LABELS, mode.provider))
        .replace("{features}", &features.join(", "))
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
    const SCHEMA_FRESH: &str = "For structured output (output_schema), use permissions=\"prompt_only\", session=\"ephemeral\", omit resume_session_id, keep output_schema, omit reports.";
    const REPORTS_FRESH: &str = "For task reports (reports), use permissions=\"prompt_only\", session=\"ephemeral\", omit resume_session_id, omit output_schema, keep reports.";

    #[test]
    fn verified_routes_and_plain_runs_pass() {
        for provider in ["claude", "codex"] {
            let schema = mode(
                provider,
                "darwin",
                "prompt_only",
                "ephemeral",
                &["output_schema"],
            );
            assert!(check(schema, &packaged).is_none());
            // Plain runs keep their established result paths.
            let plain = mode(provider, "linux", "workspace_read", "resume", &[]);
            assert!(check(plain, &packaged).is_none());
        }
    }

    #[test]
    fn a_combination_names_every_feature_and_one_alternative_each() {
        let both = mode(
            "claude",
            "darwin",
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
            "Codex task reports (reports) require fresh ephemeral exec instructions. Codex task reports (reports) cannot use permissions=\"workspace_read\" on Linux. Workspace reads require macOS. Requires a Codex build and worker advertising reports for prompt_only and fresh ephemeral. {REPORTS_FRESH}"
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
            "Claude structured output (output_schema) cannot use permissions=\"workspace_read\" on Windows. Workspace reads require macOS. Requires a Claude build and worker advertising output_schema for prompt_only and fresh ephemeral. {SCHEMA_FRESH}"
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
                "Codex structured output (output_schema) is unverified for permissions=\"workspace_read\" with fresh persistent on macOS in this build. For structured output (output_schema), use permissions=\"workspace_read\", session=\"ephemeral\", omit resume_session_id, keep output_schema, omit reports.".to_owned()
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
        use crate::evidence::{Retention, RunOptIn};
        use crate::platform::Platform;
        use crate::providers::{Permission, Provider};
        let features: Vec<&str> = table::FEATURES.iter().map(|&(name, _)| name).collect();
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
            [Permission::PromptOnly, Permission::WorkspaceRead].map(Permission::name)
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
