//! Sign-in and usage probes. They read account state without sending a
//! user prompt, and keep identities and raw status out of results.

use crate::base::failure::{Error, Failure, Result};
use crate::system::process::{Invocation, Reply, Stop, command, run_child};
use crate::providers::codex_app_server::rpc::{initialize_request, initialized_notification};
use crate::providers::{
    Launch, Permission, Provider, Session, Shape, claude_launch, claude_status_launch,
    codex_account_launch, config_path, parse_object,
};
use crate::base::time;
use serde_json::{Map, Value, json};
use std::ffi::OsString;
use std::path::Path;
use tokio::time::Instant;

pub(crate) mod api_key;
pub(crate) mod guard;
mod check;
mod details;
mod probe;
mod screen;
pub(crate) use screen::FUNCTION as ACCOUNT_CALL;
pub use check::*;
pub(crate) use details::SignInDetails;
pub use probe::*;

pub(crate) const AUTH_SOURCE: &str = "auth_source";

/// Coarse authentication evidence safe to expose across the SDK boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AuthSource {
    Subscription,
    ApiKey,
}

/// Whether a failure invalidates authentication evidence already collected.
pub(crate) fn invalidates_source(code: &str) -> bool {
    matches!(code, "auth_required" | "subscription_required" | "auth_check_failed" | "auth_mismatch")
}

/// The category a result may carry next to its error code. A sign-in
/// contradiction supersedes any earlier attestation.
pub(crate) fn result_source(source: Option<AuthSource>, code: Option<&str>) -> Option<AuthSource> {
    source.filter(|_| !code.is_some_and(|code| code == "invalid_request" || invalidates_source(code)))
}

/// Subscription evidence a live connection collects. A contradiction is final.
#[derive(Default)]
pub(crate) struct Evidence {
    plan: Option<String>,
    confirmed: bool,
    revoked: bool,
}

impl Evidence {
    /// Record a verified subscription, with its plan where the route reports one.
    pub(crate) fn confirm(&mut self, plan: Option<&str>) {
        if self.plan.is_some() && self.plan.as_deref() != plan {
            self.revoke();
        }
        self.plan = plan.map(str::to_owned);
        self.confirmed = true;
    }

    /// A new provider process has to prove the account again.
    pub(crate) fn restart(&mut self) {
        self.confirmed = false;
    }

    pub(crate) fn revoke(&mut self) {
        self.revoked = true;
    }

    pub(crate) fn source(&self) -> Option<AuthSource> {
        (self.confirmed && !self.revoked).then_some(AuthSource::Subscription)
    }
}

const MAX_STATUS_BYTES: usize = 65_536;
const CODEX_PLANS: [&str; 15] = [
    "go",
    "plus",
    "pro",
    "prolite",
    "promax",
    "team",
    "business",
    "self_serve_business_prolite",
    "enterprise",
    "ent26",
    "edu",
    "edu_plus",
    "edu_pro",
    "sci",
    "sci_plus",
];
const CLAUDE_PLANS: [&str; 5] = ["pro", "max", "team", "enterprise", "ultra"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitKind {
    Session,
    Weekly,
}

impl LimitKind {
    pub(crate) const ALL: [Self; 2] = [Self::Session, Self::Weekly];

    fn minutes(self) -> u32 {
        match self {
            Self::Session => 300,
            Self::Weekly => 10_080,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Weekly => "weekly",
        }
    }
}

/// A provider-reported percentage and next reset for one quota window.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub kind: LimitKind,
    pub used_percent: f64,
    /// RFC 3339 UTC, as the reference package formats it.
    pub resets_at: Option<String>,
}

impl Window {
    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind.name(),
            "used_percent": self.used_percent,
            "resets_at": self.resets_at,
            "window_minutes": self.kind.minutes(),
        })
    }
}

pub struct Subscription {
    pub plan: String,
    pub limits: Vec<Window>,
}

pub(crate) fn unverified() -> Failure {
    Failure::new(
        "auth_check_failed",
        "The provider CLI could not verify subscription sign-in.",
    )
}

fn signed_out(provider: Provider) -> Failure {
    let command = match provider {
        Provider::Codex => "codex login",
        Provider::Claude => "claude auth login",
    };
    Failure::new(
        "auth_required",
        format!("Sign in with {command} and retry."),
    )
}

fn subscription_required() -> Failure {
    Failure::new(
        "subscription_required",
        "Sign in to the provider CLI with a supported subscription.",
    )
}

const CLAUDE_STATUS: Shape = Shape::Object(&[
    ("loggedIn", Shape::Leaf),
    ("authMethod", Shape::Leaf),
    ("apiProvider", Shape::Leaf),
    ("subscriptionType", Shape::Leaf),
    ("configDirectory", Shape::Leaf),
    // Optional facts: unreadable or repeated, only that value is lost.
    ("loginExpiresAt", Shape::Tolerant(&Shape::Leaf)),
    ("apiKeySource", Shape::Tolerant(&Shape::Leaf)),
    ("email", Shape::Tolerant(&Shape::Leaf)),
]);

const CLAUDE_LIMIT: Shape = Shape::Object(&[
    ("kind", Shape::Leaf),
    ("utilization", Shape::Leaf),
    ("percent", Shape::Leaf),
    ("resets_at", Shape::Leaf),
]);

const CLAUDE_CONTROL: Shape = Shape::Object(&[
    ("type", Shape::Leaf),
    (
        "response",
        Shape::Object(&[
            ("subtype", Shape::Leaf),
            ("request_id", Shape::Leaf),
            (
                "response",
                Shape::Object(&[
                    ("rate_limits_available", Shape::Leaf),
                    (
                        "rate_limits",
                        Shape::Object(&[
                            ("five_hour", CLAUDE_LIMIT),
                            ("seven_day", CLAUDE_LIMIT),
                            ("limits", Shape::Array(&CLAUDE_LIMIT)),
                        ]),
                    ),
                ]),
            ),
        ]),
    ),
]);

const CODEX_WINDOW: Shape = Shape::Object(&[
    ("windowDurationMins", Shape::Leaf),
    ("usedPercent", Shape::Leaf),
    ("resetsAt", Shape::Leaf),
]);

const CODEX_BUCKET: Shape = Shape::Object(&[
    ("limitId", Shape::Leaf),
    ("primary", CODEX_WINDOW),
    ("secondary", CODEX_WINDOW),
]);

const CODEX_MESSAGE: Shape = Shape::Object(&[
    ("id", Shape::Leaf),
    ("method", Shape::Leaf),
    ("error", Shape::Leaf),
    (
        "result",
        Shape::Object(&[
            ("codexHome", Shape::Leaf),
            ("requiresOpenaiAuth", Shape::Leaf),
            (
                "account",
                Shape::Object(&[("type", Shape::Leaf), ("planType", Shape::Leaf)]),
            ),
            (
                "rateLimitsByLimitId",
                Shape::Object(&[("codex", CODEX_BUCKET)]),
            ),
            ("rateLimits", CODEX_BUCKET),
        ]),
    ),
]);

/// The members of one status message that `shape` names.
fn object(data: &[u8], shape: &'static Shape) -> std::result::Result<Map<String, Value>, Failure> {
    std::str::from_utf8(data)
        .ok()
        .and_then(|text| parse_object(text, shape))
        .ok_or_else(unverified)
}

fn plan_supported(plan: &str, supported: &[&str]) -> bool {
    supported.contains(&plan.to_lowercase().as_str())
}

pub(crate) fn rpc(messages: &[Value]) -> Vec<u8> {
    messages
        .iter()
        .flat_map(|message| {
            let mut line = message.to_string().into_bytes();
            line.push(b'\n');
            line
        })
        .collect()
}

fn window(kind: LimitKind, percent: Option<&Value>, reset: Option<String>) -> Option<Window> {
    let percent = percent.filter(|value| value.is_number())?.as_f64()?;
    (0.0..=100.0).contains(&percent).then_some(Window {
        kind,
        used_percent: percent,
        resets_at: reset,
    })
}

fn ordered(limits: Vec<Window>) -> Vec<Window> {
    LimitKind::ALL
        .iter()
        .filter_map(|kind| limits.iter().find(|window| window.kind == *kind).cloned())
        .collect()
}

fn codex_limits(result: &Map<String, Value>) -> Vec<Window> {
    let bucket = result
        .get("rateLimitsByLimitId")
        .and_then(Value::as_object)
        .and_then(|buckets| buckets.get("codex"))
        .and_then(Value::as_object)
        .or_else(|| {
            result
                .get("rateLimits")
                .and_then(Value::as_object)
                .filter(|bucket| bucket.get("limitId").and_then(Value::as_str) == Some("codex"))
        });
    let Some(bucket) = bucket else {
        return Vec::new();
    };
    let mut limits: Vec<Window> = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(row) = bucket.get(key).and_then(Value::as_object) else {
            continue;
        };
        let duration = row.get("windowDurationMins").and_then(Value::as_f64);
        for kind in LimitKind::ALL {
            if duration == Some(f64::from(kind.minutes()))
                && !limits.iter().any(|window| window.kind == kind)
                && let Some(window) = window(
                    kind,
                    row.get("usedPercent"),
                    row.get("resetsAt").and_then(time::from_timestamp),
                )
            {
                limits.push(window);
            }
        }
    }
    ordered(limits)
}

fn claude_limits(result: &Map<String, Value>) -> Vec<Window> {
    let Some(usage) = result
        .get("rate_limits")
        .and_then(Value::as_object)
        .filter(|_| result.get("rate_limits_available") == Some(&Value::Bool(true)))
    else {
        return Vec::new();
    };
    let reported = [
        (LimitKind::Session, "five_hour", "session"),
        (LimitKind::Weekly, "seven_day", "weekly_all"),
    ];
    let reset = |row: &Map<String, Value>| row.get("resets_at").and_then(time::from_iso);
    let mut limits: Vec<Window> = Vec::new();
    for (kind, key, _) in reported {
        if let Some(row) = usage.get(key).and_then(Value::as_object)
            && let Some(window) = window(kind, row.get("utilization"), reset(row))
        {
            limits.push(window);
        }
    }
    if let Some(rows) = usage.get("limits").and_then(Value::as_array) {
        for row in rows.iter().filter_map(Value::as_object) {
            for (kind, _, reported_kind) in reported {
                if row.get("kind").and_then(Value::as_str) == Some(reported_kind)
                    && !limits.iter().any(|window| window.kind == kind)
                    && let Some(window) = window(kind, row.get("percent"), reset(row))
                {
                    limits.push(window);
                }
            }
        }
    }
    ordered(limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_catalog_rejects_duplicate_members_in_native_replies() {
        for (provider, id, record) in [
            (Provider::Codex, 1, br#"{"id":2,"id":1,"result":{}}"#.as_slice()),
            (Provider::Codex, 2, br#"{"id":2,"result":{"data":[],"nextCursor":"first","nextCursor":null}}"#.as_slice()),
            (Provider::Codex, 2, br#"{"id":2,"result":{"data":[{"id":"one","id":"two"}],"nextCursor":null}}"#.as_slice()),
            (Provider::Claude, 1, br#"{"type":"control_response","response":{"request_id":"other","request_id":"catalog","subtype":"success","response":{"models":[]}}}"#.as_slice()),
        ] {
            let mut probe = CatalogProbe {
                provider, bytes: 0, request_id: id, catalog: Default::default(), models: None, complete: false,
            };
            assert!(matches!(probe.handle(record), Err(error) if error.code == crate::rules::model_catalog::UNAVAILABLE));
        }
    }

    #[tokio::test]
    async fn model_catalog_probes_close_without_a_prompt() {
        crate::system::process::start_test_spawner();
        for (provider, script, expected) in [
            (Provider::Codex, vec![
                json!({"expect":{"id":1,"method":"initialize"}}),
                json!({"send":{"id":1,"result":{}}}),
                json!({"expect":{"method":"initialized"}}),
                json!({"expect":{"id":2,"method":"model/list","params":{"cursor":null}}}),
                json!({"send":{"id":2,"result":{"data":[],"nextCursor":"next"}}}),
                json!({"expect":{"id":3,"method":"model/list","params":{"cursor":"next"}}}),
                json!({"send":{"id":3,"result":{"data":[{"id":"gpt-6.2-sol","model":"gpt-6.2-sol",
                    "displayName":"Sol","hidden":false,"supportedReasoningEfforts":[{"reasoningEffort":"low"}]}],"nextCursor":null}}}),
                json!({"expect_eof": true}),
            ], "gpt-6.2-sol"),
            (Provider::Claude, vec![
                json!({"expect":{"type":"control_request","request_id":"catalog","request":{"subtype":"initialize"}}}),
                json!({"send":{"type":"control_response","response":{"request_id":"catalog","subtype":"success",
                    "response":{"models":[{"value":"sonnet[1m]","resolvedModel":"claude-sonnet-test[1m]",
                    "displayName":"Haiku","supportedEffortLevels":["low"]}]}}}}),
                json!({"expect_eof": true}),
            ], "claude-sonnet-test[1m]"),
        ] {
            let directory = crate::run::operation::probe_directory(provider).unwrap();
            let scenario = directory.path().join("catalog.json");
            std::fs::write(&scenario, json!({"session":{"script":script}}).to_string()).unwrap();
            let argv = [crate::rules::evidence::schema_fake_cli().as_os_str().to_owned(), scenario.into_os_string()];
            let (_cancel, stop) = crate::system::process::stop_channel();
            let models = inventory_models(provider, &argv, directory.path(), &stop,
                Instant::now() + std::time::Duration::from_secs(10)).await.unwrap();
            let models = crate::rules::model_catalog::listing(provider, &models, false);
            assert_eq!(models[0]["id"], expected);
            assert_eq!(models[0]["effort_levels"], json!(["low"]));
            assert!(models[0]["context_window"].is_null());
        }
    }

    #[test]
    fn codex_api_key_requires_the_exact_account_and_openai_route() {
        for (account, required, expected) in [
            (json!({"type":"apiKey"}), json!(true), true),
            (json!({"type":"apiKey"}), json!(false), false),
            (json!({"type":"apiKey"}), Value::Null, false),
            (json!({"type":"apikey"}), json!(true), false),
            (json!({"type":"chatgptAuthTokens"}), json!(true), false),
            (json!({"type":"amazonBedrock","credentialSource":"codexManaged"}), json!(true), false),
            (Value::Null, json!(true), false),
        ] {
            let result = json!({"account": account, "requiresOpenaiAuth": required});
            assert_eq!(codex_api_key(result.as_object().unwrap()), expected);
        }
    }

    #[test]
    fn claude_auth_source_requires_consistent_status() {
        for (method, provider, plan, signed_in, code, expected) in [
            ("claude.ai", "firstParty", "pro", true, 0, Some(AuthSource::Subscription)),
            ("claude.ai", "firstParty", "free", true, 0, None),
            ("api_key", "firstParty", "none", true, 0, Some(AuthSource::ApiKey)),
            ("api_key_helper", "firstParty", "none", true, 0, Some(AuthSource::ApiKey)),
            ("oauth_token", "firstParty", "pro", true, 0, None),
            ("third_party", "bedrock", "none", true, 0, None),
            ("api_key", "bedrock", "none", true, 0, None),
            ("api-key", "firstParty", "none", true, 0, None),
            ("unknown", "firstParty", "none", true, 0, None),
            ("api_key", "firstParty", "none", true, 1, None),
            ("api_key", "firstParty", "none", false, 1, None),
            ("none", "firstParty", "none", false, 1, None),
        ] {
            let status = json!({
                "loggedIn": signed_in, "authMethod": method, "apiProvider": provider,
                "subscriptionType": plan,
            });
            let data = status.as_object().unwrap();
            for host_auth in [false, true] {
                let source = decode_claude_account(data, code, host_auth)
                    .ok()
                    .and_then(|account| account.auth_source());
                assert_eq!(source, expected, "{status}");
            }
        }
    }

    #[test]
    fn account_probe_uses_the_stable_handshake_and_reads_without_refresh() {
        let mut probe = CodexAccountRead {
            size: 0,
            initialized: false,
            include_usage: false,
            api_key: false,
            plan: None,
            limits: Vec::new(),
            answered: false,
            home: None,
        };
        assert_eq!(probe.initial(), rpc(&[initialize_request(1)]));
        let Ok(Reply::Send(frames)) = probe.handle(br#"{"id":1,"result":{}}"#) else {
            panic!("expected the initialized notification and account read request");
        };
        assert_eq!(
            frames,
            rpc(&[
                initialized_notification(),
                json!({"id": 2, "method": "account/read", "params": {"refreshToken": false}}),
            ])
        );
    }

    #[test]
    fn codex_limits_prefer_the_codex_bucket() {
        let result = json!({
            "rateLimitsByLimitId": {
                "codex": {
                    "primary": { "usedPercent": 12.5, "windowDurationMins": 10080 },
                    "secondary": { "usedPercent": 0, "windowDurationMins": 300, "resetsAt": 1730947200 }
                }
            }
        });
        let limits = codex_limits(result.as_object().unwrap());
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].kind, LimitKind::Session);
        assert_eq!(
            limits[0].resets_at.as_deref(),
            Some("2024-11-07T02:40:00+00:00")
        );
        assert_eq!(limits[1].used_percent, 12.5);
    }

    #[test]
    fn out_of_range_percentages_are_dropped() {
        assert!(window(LimitKind::Session, Some(&json!(101)), None).is_none());
        assert!(window(LimitKind::Session, Some(&json!(true)), None).is_none());
        assert!(window(LimitKind::Session, Some(&json!(0)), None).is_some());
    }
}

/// Configured auth and inference must share this exact environment binding.
pub(crate) fn configured_environment(
    source: &crate::system::platform::Environment,
) -> std::result::Result<crate::system::platform::Environment, Failure> {
    let mut environment: crate::system::platform::Environment =
        crate::screening::user_cli::launch_environment(source, &[])?
            .into_iter()
            .collect();
    environment.remove(std::ffi::OsStr::new("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"));
    Ok(environment)
}
