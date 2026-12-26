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

pub(crate) mod guard;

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
    matches!(code, "auth_required" | "subscription_required" | "auth_check_failed")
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

fn control(request_id: &str, request: Value) -> Vec<u8> {
    rpc(&[json!({ "type": "control_request", "request_id": request_id, "request": request })])
}

/// A control-message probe: the first stdin message and a record handler.
trait ControlProbe {
    fn initial(&self) -> Vec<u8>;
    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure>;
}

struct ClaudeUsageRead {
    size: usize,
    initialized: bool,
    limits: Vec<Window>,
}

impl ControlProbe for ClaudeUsageRead {
    fn initial(&self) -> Vec<u8> {
        control("initialize", json!({ "subtype": "initialize" }))
    }

    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        self.size += record.len();
        if self.size > MAX_STATUS_BYTES {
            return Err(unverified());
        }
        let message = object(record, &CLAUDE_CONTROL)?;
        if message.get("type").and_then(Value::as_str) != Some("control_response") {
            return Ok(Reply::Nothing);
        }
        let Some(response) = message
            .get("response")
            .and_then(Value::as_object)
            .filter(|response| response.get("subtype").and_then(Value::as_str) == Some("success"))
        else {
            return Err(unverified());
        };
        let request_id = response.get("request_id").and_then(Value::as_str);
        let Some(result) = response.get("response").and_then(Value::as_object) else {
            return Err(unverified());
        };
        if request_id == Some("initialize") && !self.initialized {
            self.initialized = true;
            return Ok(Reply::Send(control(
                "usage",
                json!({ "subtype": "get_usage", "skip_behaviors": true }),
            )));
        }
        if request_id != Some("usage") || !self.initialized {
            return Err(unverified());
        }
        self.limits = claude_limits(result);
        Ok(Reply::Close)
    }
}

struct CodexAccountRead {
    size: usize,
    initialized: bool,
    include_usage: bool,
    api_key: bool,
    plan: Option<String>,
    limits: Vec<Window>,
}

impl ControlProbe for CodexAccountRead {
    fn initial(&self) -> Vec<u8> {
        rpc(&[initialize_request(1)])
    }

    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        self.size += record.len();
        if self.size > MAX_STATUS_BYTES {
            return Err(unverified());
        }
        let message = object(record, &CODEX_MESSAGE)?;
        if message.contains_key("method") && !message.contains_key("id") {
            return Ok(Reply::Nothing);
        }
        let request_id = message
            .get("id")
            .filter(|id| id.is_i64() || id.is_u64())
            .and_then(Value::as_i64);
        let result = message.get("result").and_then(Value::as_object);
        let (Some(request_id), Some(result)) = (request_id, result) else {
            return Err(unverified());
        };
        if message.contains_key("error") {
            return Err(unverified());
        }
        if request_id == 1 && !self.initialized {
            self.initialized = true;
            return Ok(Reply::Send(rpc(&[
                initialized_notification(),
                json!({ "id": 2, "method": "account/read", "params": { "refreshToken": false } }),
            ])));
        }
        if request_id == 3 && self.plan.is_some() && self.include_usage {
            self.limits = codex_limits(result);
            return Ok(Reply::Close);
        }
        if request_id != 2 || !self.initialized || self.plan.is_some() {
            return Err(unverified());
        }
        self.api_key = codex_api_key(result);
        let plan = codex_account_plan(result)?;
        self.plan = Some(plan);
        if self.include_usage {
            return Ok(Reply::Send(rpc(&[
                json!({ "id": 3, "method": "account/rateLimits/read" }),
            ])));
        }
        Ok(Reply::Close)
    }
}

/// Keep provider-controlled plan text out of public auth results.
pub(crate) fn public_codex_plan(plan: &str) -> Option<&'static str> {
    crate::rules::run_rules::AUTH_PLANS
        .iter()
        .copied()
        .find(|known| *known == plan)
}

/// Recognize the exact API key account variant on the OpenAI route.
pub(crate) fn codex_api_key(result: &Map<String, Value>) -> bool {
    result.get("requiresOpenaiAuth").and_then(Value::as_bool) == Some(true)
        && result
            .get("account")
            .and_then(|account| account.get("type"))
            .and_then(Value::as_str)
            == Some("apiKey")
}

/// Accept only a signed-in subscription account from an `account/read` result.
/// The restricted probe and the configured App Server connection share this rule.
pub(crate) fn codex_account_plan(
    result: &Map<String, Value>,
) -> std::result::Result<String, Failure> {
    let Some(Value::Bool(requires_auth)) = result.get("requiresOpenaiAuth") else {
        return Err(unverified());
    };
    let Some(account) = result.get("account") else {
        return Err(unverified());
    };
    if !requires_auth {
        return Err(subscription_required());
    }
    if account.is_null() {
        return Err(signed_out(Provider::Codex));
    }
    let Some(account_type) = account.get("type").and_then(Value::as_str) else {
        return Err(unverified());
    };
    if account_type != "chatgpt" {
        return Err(subscription_required());
    }
    let Some(plan) = account.get("planType").and_then(Value::as_str) else {
        return Err(unverified());
    };
    if !plan_supported(plan, &CODEX_PLANS) {
        return Err(subscription_required());
    }
    Ok(plan.to_lowercase())
}

/// The supported plan an unsolicited `account/updated` names for a ChatGPT sign-in.
pub(crate) fn codex_reported_plan(params: &Value) -> Option<String> {
    params["planType"]
        .as_str()
        .filter(|plan| params["authMode"] == "chatgpt" && plan_supported(plan, &CODEX_PLANS))
        .map(str::to_lowercase)
}

/// Run a control probe. A rejected answer closes stdin, so the child can
/// release its working directory, and is reported after cleanup.
async fn run_control_probe(
    argv: &[OsString],
    cwd: &Path,
    probe: &mut dyn ControlProbe,
    label: &'static str,
    stop: &Stop,
    deadline: Instant,
) -> Result<i32> {
    let mut rejection: Option<Failure> = None;
    let initial = probe.initial();
    let mut reply = |record: &[u8]| {
        if rejection.is_some() {
            return Ok(Reply::Nothing);
        }
        match probe.handle(record) {
            Ok(reply) => Ok(reply),
            Err(failure) => {
                rejection = Some(failure);
                Ok(Reply::Close)
            }
        }
    };
    let invocation = Invocation {
        argv,
        cwd,
        input: initial,
        interactive: true,
        records: crate::system::process::RecordMode::Json,
        label,
    };
    let code = run_child(invocation, &mut reply, stop, deadline, None)
        .await?
        .complete()?
        .code;
    match rejection {
        Some(failure) => Err(failure.into()),
        None => Ok(code),
    }
}

struct CatalogProbe {
    provider: Provider,
    bytes: usize,
    request_id: u64,
    catalog: crate::rules::model_catalog::CodexCatalog,
    models: Option<Vec<crate::rules::model_catalog::Model>>,
}

impl ControlProbe for CatalogProbe {
    fn initial(&self) -> Vec<u8> {
        match self.provider {
            Provider::Codex => rpc(&[initialize_request(1)]),
            Provider::Claude => control("catalog", json!({"subtype": "initialize"})),
        }
    }

    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        use crate::rules::model_catalog::{CodexCatalog, claude_models, unavailable};
        self.bytes += record.len();
        if self.bytes > crate::rules::model_catalog::REPLY_BUDGET {
            return Err(unavailable());
        }
        let message = object(record, &Shape::Unique).map_err(|_| unavailable())?;
        if self.models.is_some() {
            return Ok(Reply::Nothing);
        }
        if self.provider == Provider::Claude {
            if message.get("type").and_then(Value::as_str) != Some("control_response") {
                return Ok(Reply::Nothing);
            }
            let response = message.get("response").ok_or_else(unavailable)?;
            if response["request_id"] != "catalog" || response["subtype"] != "success" {
                return Err(unavailable());
            }
            self.models = Some(claude_models(&response["response"])?);
            return Ok(Reply::Close);
        }
        if message.get("id").is_none() && message.get("method").is_some_and(Value::is_string) {
            return Ok(Reply::Nothing);
        }
        if message.get("id").and_then(Value::as_u64) != Some(self.request_id)
            || message.contains_key("error") || !message.get("result").is_some_and(Value::is_object)
        {
            return Err(unavailable());
        }
        let mut frames = Vec::new();
        let cursor = if self.request_id == 1 {
            frames.push(initialized_notification());
            None
        } else if let Some(cursor) = self.catalog.page(&message["result"])? {
            Some(cursor)
        } else {
            self.models = Some(std::mem::take(&mut self.catalog).inventory());
            return Ok(Reply::Close);
        };
        self.request_id += 1;
        frames.push(json!({"id": self.request_id, "method": "model/list", "params": CodexCatalog::params(cursor.as_deref(), false)}));
        Ok(Reply::Send(rpc(&frames)))
    }
}

pub(crate) async fn inventory_models(
    provider: Provider,
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<Vec<crate::rules::model_catalog::Model>> {
    let launch = match provider {
        Provider::Codex => account_launch(provider, cwd)?,
        Provider::Claude => claude_usage_launch(),
    };
    let argv = command(argv, launch.argv());
    let mut probe = CatalogProbe { provider, bytes: 0, request_id: 1, catalog: Default::default(), models: None };
    let budget = deadline.min(Instant::now() + std::time::Duration::from_secs(5));
    match run_control_probe(&argv, cwd, &mut probe, hook_label!("account"), stop, budget).await {
        Ok(0) => probe.models.ok_or_else(|| crate::rules::model_catalog::unavailable().into()),
        Err(error) if is_cancelled(&error) || (error.code() == Some("timeout") && budget == deadline) => Err(error),
        _ => Err(crate::rules::model_catalog::unavailable().into()),
    }
}

fn is_cancelled(error: &Error) -> bool {
    error.code() == Some("cancelled")
}

fn claude_usage_launch() -> Launch {
    claude_launch(
        Permission::PromptOnly,
        Some("haiku"),
        Some("low"),
        "stream-json",
        Session::Ephemeral,
    )
}

/// What reading the account status launches.
pub fn account_launch(provider: Provider, cwd: &Path) -> std::result::Result<Launch, Failure> {
    Ok(match provider {
        Provider::Codex => codex_account_launch(config_path(cwd)?),
        Provider::Claude => claude_status_launch(),
    })
}

/// What reading usage launches beyond the account status.
pub fn usage_launches(provider: Provider) -> Vec<Launch> {
    match provider {
        Provider::Codex => Vec::new(),
        Provider::Claude => vec![claude_usage_launch()],
    }
}

/// Read the selected CLI's account status without sending a user prompt.
pub async fn check_subscription(
    provider: Provider,
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    include_usage: bool,
) -> Result<Subscription> {
    check_account(provider, argv, cwd, stop, deadline, include_usage, &mut None).await
}

/// Read subscription admission and retain the category even for a refused key.
pub(crate) async fn check_account(
    provider: Provider,
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    include_usage: bool,
    auth_source: &mut Option<AuthSource>,
) -> Result<Subscription> {
    let checked = match provider {
        Provider::Codex => check_codex(argv, cwd, stop, deadline, include_usage, auth_source).await,
        Provider::Claude => check_claude(argv, cwd, stop, deadline, include_usage, auth_source).await,
    };
    if checked.is_ok() {
        *auth_source = Some(AuthSource::Subscription);
    }
    checked.map_err(|error| match error {
        Error::Fail(failure) if failure.code != "protocol_error" => Error::Fail(failure),
        _ => unverified().into(),
    })
}

async fn check_codex(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    include_usage: bool,
    auth_source: &mut Option<AuthSource>,
) -> Result<Subscription> {
    let mut account = CodexAccountRead {
        size: 0,
        initialized: false,
        include_usage,
        api_key: false,
        plan: None,
        limits: Vec::new(),
    };
    let probe = command(argv, account_launch(Provider::Codex, cwd)?.argv());
    let code = match run_control_probe(
        &probe,
        cwd,
        &mut account,
        hook_label!("account"),
        stop,
        deadline,
    )
    .await
    {
        Ok(code) => code,
        Err(error) => {
            if account.api_key && error.code() == Some("subscription_required") {
                *auth_source = Some(AuthSource::ApiKey);
            }
            if is_cancelled(&error) || !include_usage {
                return Err(error);
            }
            return match account.plan {
                Some(plan) => Ok(Subscription {
                    plan,
                    limits: Vec::new(),
                }),
                None => Err(error),
            };
        }
    };
    let Some(plan) = account.plan else {
        return Err(unverified().into());
    };
    if code != 0 && !include_usage {
        return Err(unverified().into());
    }
    let limits = if code == 0 {
        account.limits
    } else {
        Vec::new()
    };
    Ok(Subscription { plan, limits })
}

pub(crate) enum ClaudeAccount {
    Out,
    Eligible(String),
    Ineligible(Option<AuthSource>),
}

impl ClaudeAccount {
    pub(crate) fn auth_source(&self) -> Option<AuthSource> {
        match self {
            Self::Out => None,
            Self::Eligible(_) => Some(AuthSource::Subscription),
            Self::Ineligible(source) => *source,
        }
    }
}

#[cfg(test)]
// Set around the account check of a configured Claude policy, whose fake CLI takes no globals.
tokio::task_local! { pub(crate) static CONFIGURED_STATUS: (); }
/// Read bounded status using the same restricted argv for every Claude caller.
pub(crate) async fn claude_account(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    bound_store: Option<&crate::system::claims::Store>,
) -> Result<ClaudeAccount> {
    claude_account_with(argv, cwd, stop, deadline, bound_store, None).await
}

async fn claude_account_with(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    bound_store: Option<&crate::system::claims::Store>,
    cleanup: Option<&crate::run::operation::RunCleanup<'_>>,
) -> Result<ClaudeAccount> {
    let usage_guard = cleanup.is_some();
    // The record handler and the cleanup observer run in sequence, but both
    // need access to the reply before the probe releases process ownership.
    let status = std::sync::Mutex::new(Vec::new());
    let mut collect = |record: &[u8]| {
        let mut status = status.lock().unwrap();
        if status.len() + record.len() > MAX_STATUS_BYTES {
            return Err(unverified());
        }
        status.extend_from_slice(record);
        Ok(Reply::Nothing)
    };
    #[cfg(test)]
    let status_launch = if CONFIGURED_STATUS.try_with(|()| ()).is_ok() {
        {
            let mut launch = claude_status_launch();
            launch.globals.clear();
            launch
        }
    } else {
        claude_status_launch()
    };
    #[cfg(not(test))]
    let status_launch = claude_status_launch();
    let status_command = command(argv, status_launch.argv());
    let invocation = Invocation {
        argv: &status_command,
        cwd,
        input: Vec::new(),
        interactive: false,
        records: if usage_guard { crate::system::process::RecordMode::BoundedJson(MAX_STATUS_BYTES) } else { crate::system::process::RecordMode::Json },
        label: hook_label!("account"),
    };
    let exit_code = if let Some(cleanup) = cleanup {
        let diagnose = |exit: &crate::system::process::Exit| {
            let status = status.lock().unwrap();
            match decode_guarded_claude_status(&status, exit.code) {
                Ok((_, ClaudeAccount::Out)) => Some(signed_out(Provider::Claude)),
                Ok((_, ClaudeAccount::Ineligible(_))) => Some(subscription_required()),
                Ok((_, ClaudeAccount::Eligible(_))) => None,
                Err(failure) => Some(failure),
            }
        };
        guard::run_probe(invocation, &mut collect, stop, deadline, cleanup, diagnose)
            .await?
            .code
    } else {
        run_child(invocation, &mut collect, stop, deadline, None).await?.complete()?.code
    };
    let status = status.into_inner().unwrap();
    let data = if usage_guard {
        let (data, account) = decode_guarded_claude_status(&status, exit_code)?;
        if !matches!(account, ClaudeAccount::Eligible(_)) {
            return Ok(account);
        }
        data
    } else {
        object(&status, &CLAUDE_STATUS)?
    };
    if let Some(store) = bound_store {
        let path = data
            .get("configDirectory")
            .and_then(Value::as_str)
            .ok_or_else(unverified)?;
        let store = store.clone();
        let path = std::path::PathBuf::from(path);
        crate::system::process::before_stop(
            crate::system::process::bounded_fs(
                "claude-auth-reported-store",
                deadline,
                "Claude Code's credential store could not be verified.",
                move || store.verify_claude_status_store(&path),
            ),
            stop,
            deadline,
        )
        .await??;
    }
    decode_claude_account(&data, exit_code, bound_store.is_some()).map_err(Into::into)
}

fn decode_guarded_claude_status(
    status: &[u8],
    code: i32,
) -> std::result::Result<(Map<String, Value>, ClaudeAccount), Failure> {
    let Value::Object(data) = guard::strict_record(status, MAX_STATUS_BYTES)? else {
        return Err(guard::probe_failed());
    };
    let account = decode_claude_account(&data, code, true)?;
    Ok((data, account))
}

fn decode_claude_account(
    data: &Map<String, Value>,
    code: i32,
    host_auth: bool,
) -> std::result::Result<ClaudeAccount, Failure> {
    if host_auth
        && ["authMethod", "apiProvider", "subscriptionType"]
            .into_iter()
            .any(|key| !matches!(data.get(key), None | Some(Value::Null | Value::String(_))))
    {
        return Err(unverified());
    }
    let method = data.get("authMethod").and_then(Value::as_str);
    let provider = data.get("apiProvider").and_then(Value::as_str);
    let plan = data.get("subscriptionType").and_then(Value::as_str);
    match (data.get("loggedIn"), code, method) {
        (Some(Value::Bool(false)), 1, None | Some("none")) => {
            if host_auth && (method.is_none() || plan.is_some_and(|plan| plan != "none")) {
                return Err(unverified());
            }
            Ok(ClaudeAccount::Out)
        }
        (Some(Value::Bool(true)), 0, Some("claude.ai")) if provider == Some("firstParty") => {
            let plan = plan.ok_or_else(unverified)?;
            if plan_supported(plan, &CLAUDE_PLANS) {
                Ok(ClaudeAccount::Eligible(plan.to_lowercase()))
            } else {
                Ok(ClaudeAccount::Ineligible(None))
            }
        }
        (
            Some(Value::Bool(true)),
            0,
            Some("api_key" | "api_key_helper"),
        ) if matches!(data.get("apiProvider"), None | Some(Value::Null))
            || provider == Some("firstParty") => Ok(ClaudeAccount::Ineligible(Some(AuthSource::ApiKey))),
        (
            Some(Value::Bool(true)),
            0,
            Some("oauth_token" | "api_key" | "api_key_helper" | "third_party"),
        ) => Ok(ClaudeAccount::Ineligible(None)),
        (Some(Value::Bool(true)), 0, _) if !host_auth => Ok(ClaudeAccount::Ineligible(None)),
        _ => Err(unverified()),
    }
}

pub(crate) async fn check_app_tools_subscription(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    store: &crate::system::claims::Store,
) -> Result<()> {
    let account = claude_account(argv, cwd, stop, deadline, Some(store)).await?;
    claude_subscription_plan(account).map(|_| ())
}

fn claude_subscription_plan(account: ClaudeAccount) -> Result<String> {
    match account {
        ClaudeAccount::Out => Err(signed_out(Provider::Claude).into()),
        ClaudeAccount::Ineligible(_) => Err(subscription_required().into()),
        ClaudeAccount::Eligible(plan) => Ok(plan),
    }
}

async fn check_claude(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    include_usage: bool,
    auth_source: &mut Option<AuthSource>,
) -> Result<Subscription> {
    let account = claude_account(argv, cwd, stop, deadline, None).await?;
    if account.auth_source() == Some(AuthSource::ApiKey) {
        *auth_source = Some(AuthSource::ApiKey);
    }
    let plan = claude_subscription_plan(account)?;
    let mut limits = Vec::new();
    if include_usage {
        let mut probe = ClaudeUsageRead {
            size: 0,
            initialized: false,
            limits: Vec::new(),
        };
        let usage = command(argv, claude_usage_launch().argv());
        match run_control_probe(
            &usage,
            cwd,
            &mut probe,
            hook_label!("usage"),
            stop,
            deadline,
        )
        .await
        {
            Ok(0) => limits = probe.limits,
            Ok(_) => {}
            Err(error) if is_cancelled(&error) => return Err(error),
            Err(_) => {}
        }
    }
    Ok(Subscription { plan, limits })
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
                provider, bytes: 0, request_id: id, catalog: Default::default(), models: None,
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
            let models = json!(models);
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
