//! Sign-in and usage probes. They read account state without sending a
//! user prompt, and keep identities and raw status out of results.

use crate::compat::Requirement;
use crate::failure::{Error, Failure, Result};
use crate::process::{Invocation, Reply, Stop, command, run_child};
use crate::providers::{
    CLAUDE_STATUS_GLOBALS, Permission, Provider, claude_command_options, codex_account_options,
};
use crate::time;
use serde_json::{Map, Value, json};
use std::ffi::OsString;
use std::path::Path;
use tokio::time::Instant;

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
    const ALL: [Self; 2] = [Self::Session, Self::Weekly];

    fn minutes(self) -> u32 {
        match self {
            Self::Session => 300,
            Self::Weekly => 10_080,
        }
    }

    fn name(self) -> &'static str {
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

fn unverified() -> Failure {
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

fn object(data: &[u8]) -> std::result::Result<Map<String, Value>, Failure> {
    match serde_json::from_slice(data) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(unverified()),
    }
}

fn plan_supported(plan: &str, supported: &[&str]) -> bool {
    supported.contains(&plan.to_lowercase().as_str())
}

fn rpc(messages: &[Value]) -> Vec<u8> {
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
        let message = object(record)?;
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
    plan: Option<String>,
    limits: Vec<Window>,
}

impl ControlProbe for CodexAccountRead {
    fn initial(&self) -> Vec<u8> {
        rpc(&[json!({
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": {
                    "name": "agent_subprocess",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            },
        })])
    }

    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        self.size += record.len();
        if self.size > MAX_STATUS_BYTES {
            return Err(unverified());
        }
        let message = object(record)?;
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
                json!({ "method": "initialized" }),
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
        self.plan = Some(plan.to_lowercase());
        if self.include_usage {
            return Ok(Reply::Send(rpc(&[
                json!({ "id": 3, "method": "account/rateLimits/read" }),
            ])));
        }
        Ok(Reply::Close)
    }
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
        blank_records: false,
        label,
    };
    let (code, _) = run_child(invocation, &mut reply, stop, deadline, None).await?;
    match rejection {
        Some(failure) => Err(failure.into()),
        None => Ok(code),
    }
}

fn is_cancelled(error: &Error) -> bool {
    error.code() == Some("cancelled")
}

fn claude_usage_options() -> Vec<String> {
    claude_command_options(
        Permission::PromptOnly,
        Some("haiku"),
        Some("low"),
        "stream-json",
    )
}

/// What reading the account status launches.
pub fn account_requirements(provider: Provider, cwd: &Path) -> Vec<Requirement> {
    match provider {
        Provider::Codex => {
            let mut options = codex_account_options(cwd);
            let args = options.split_off(1);
            vec![Requirement {
                command: options,
                args,
            }]
        }
        Provider::Claude => {
            let status: Vec<&str> = CLAUDE_STATUS_GLOBALS
                .into_iter()
                .chain(["auth", "status"])
                .collect();
            vec![
                Requirement::new(&[], CLAUDE_STATUS_GLOBALS.map(str::to_owned).into()),
                Requirement::new(&status, vec!["--json".to_owned()]),
            ]
        }
    }
}

/// What reading usage launches beyond the account status.
pub fn usage_requirements(provider: Provider) -> Vec<Requirement> {
    match provider {
        Provider::Codex => Vec::new(),
        Provider::Claude => vec![Requirement::new(&[], claude_usage_options())],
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
    let checked = match provider {
        Provider::Codex => check_codex(argv, cwd, stop, deadline, include_usage).await,
        Provider::Claude => check_claude(argv, cwd, stop, deadline, include_usage).await,
    };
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
) -> Result<Subscription> {
    let mut account = CodexAccountRead {
        size: 0,
        initialized: false,
        include_usage,
        plan: None,
        limits: Vec::new(),
    };
    let probe = command(argv, codex_account_options(cwd));
    let code = match run_control_probe(&probe, cwd, &mut account, "account", stop, deadline).await {
        Ok(code) => code,
        Err(error) => {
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

async fn check_claude(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    include_usage: bool,
) -> Result<Subscription> {
    let mut status = Vec::new();
    let mut collect = |record: &[u8]| {
        if status.len() + record.len() > MAX_STATUS_BYTES {
            return Err(unverified());
        }
        status.extend_from_slice(record);
        Ok(Reply::Nothing)
    };
    let status_command = command(
        argv,
        CLAUDE_STATUS_GLOBALS
            .into_iter()
            .chain(["auth", "status", "--json"]),
    );
    let invocation = Invocation {
        argv: &status_command,
        cwd,
        input: Vec::new(),
        interactive: false,
        blank_records: false,
        label: "account",
    };
    let (exit_code, _) = run_child(invocation, &mut collect, stop, deadline, None).await?;
    let data = object(&status)?;
    match data.get("loggedIn") {
        Some(Value::Bool(false)) => return Err(signed_out(Provider::Claude).into()),
        Some(Value::Bool(true)) if exit_code == 0 => {}
        _ => return Err(unverified().into()),
    }
    if data.get("authMethod").and_then(Value::as_str) != Some("claude.ai")
        || data.get("apiProvider").and_then(Value::as_str) != Some("firstParty")
    {
        return Err(subscription_required().into());
    }
    let Some(plan) = data.get("subscriptionType").and_then(Value::as_str) else {
        return Err(unverified().into());
    };
    if !plan_supported(plan, &CLAUDE_PLANS) {
        return Err(subscription_required().into());
    }
    let mut limits = Vec::new();
    if include_usage {
        let mut probe = ClaudeUsageRead {
            size: 0,
            initialized: false,
            limits: Vec::new(),
        };
        let usage = command(argv, claude_usage_options());
        match run_control_probe(&usage, cwd, &mut probe, "usage", stop, deadline).await {
            Ok(0) => limits = probe.limits,
            Ok(_) => {}
            Err(error) if is_cancelled(&error) => return Err(error),
            Err(_) => {}
        }
    }
    Ok(Subscription {
        plan: plan.to_lowercase(),
        limits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
