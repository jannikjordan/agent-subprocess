//! Strict quota probes, separate from best-effort inventory.

use crate::system::process::StartGate;
use super::*;
use crate::system::claims::Store;
use crate::base::exact_json::Payload;
use crate::providers::codex_app_server::rpc::experimental_initialize_request;
use crate::system::process::{
    RecordMode, restricted_environment, run_child_with_settlement, settle_orphans,
};
use crate::rules::usage_headroom::{Clock, Guard, Route, Sample, Snapshot};
#[cfg(test)]
use std::time::Duration;

/// Codex reports the whole user configuration twice, which grows with the
/// number of trusted projects.
const MAX_PROBE_BYTES: usize = 1_048_576;

pub(crate) fn probe_failed() -> Failure {
    Failure::new(
        "usage_probe_failed",
        "The subscription usage probe could not be verified and settled.",
    )
}

pub(crate) fn strict_record(
    record: &[u8],
    max_bytes: usize,
) -> std::result::Result<Value, Failure> {
    let payload = Payload::read(record, max_bytes).map_err(|_| probe_failed())?;
    serde_json::from_str(&payload.into_compact()).map_err(|_| probe_failed())
}

async fn settle_probe(
    argv: &[OsString],
    cwd: &Path,
    probe: &mut dyn ControlProbe,
    stop: &Stop,
    deadline: Instant,
    cleanup: &crate::run::operation::RunCleanup<'_>,
) -> Result<()> {
    let initial = probe.initial();
    let mut reply = |record: &[u8]| probe.handle(record);
    let invocation = Invocation {
        argv,
        cwd,
        input: initial,
        interactive: true,
        records: RecordMode::BoundedJson(MAX_PROBE_BYTES),
        label: hook_label!("usage-guard"),
    };
    let start = (invocation, StartGate::outside_local_only());
    let exit = run_probe(start, &mut reply, stop, deadline, cleanup, |_| None).await?;
    if exit.code != 0 {
        return Err(probe_failed().into());
    }
    Ok(())
}

pub(super) async fn run_probe(
    (invocation, gate): (Invocation<'_>, StartGate),
    collect: &mut dyn FnMut(&[u8]) -> std::result::Result<Reply, Failure>,
    stop: &Stop,
    deadline: Instant,
    cleanup: &crate::run::operation::RunCleanup<'_>,
    diagnose: impl Fn(&crate::system::process::Exit) -> Option<Failure> + Sync,
) -> Result<crate::system::process::Exit> {
    let report = |primary: Option<&Failure>, exit: Option<&crate::system::process::Exit>| {
        let diagnosis = exit.and_then(|exit| exit.incomplete().or_else(|| diagnose(exit)));
        let primary = primary.or(diagnosis.as_ref());
        let failure = if let Some(primary) = primary.filter(|failure| {
            matches!(failure.code, "cancelled" | "timeout" | "auth_required" | "subscription_required" | "auth_check_failed")
        }) {
            primary.clone()
        } else if stop.is_set() {
            Failure::cancelled()
        } else {
            crate::system::process::check_deadline(deadline).err().unwrap_or_else(probe_failed)
        };
        cleanup.probe_unsettled(failure, Vec::new());
    };
    let outcome = run_child_with_settlement(
        (invocation, gate), collect, stop, deadline, None, &report,
    ).await;
    let outcome = outcome.and_then(|exit| exit.complete());
    let primary = match &outcome { Err(Error::Fail(failure)) => Some(failure), _ => None };
    while settle_orphans(deadline.min(Instant::now())).await.is_err() {
        report(primary, outcome.as_ref().ok());
    }
    settled_probe_result(outcome, cleanup.reported(), stop, deadline)
}

fn settled_probe_result(
    outcome: Result<crate::system::process::Exit>,
    unconfirmed: bool,
    stop: &Stop,
    deadline: Instant,
) -> Result<crate::system::process::Exit> {
    if stop.is_set() {
        return Err(Failure::cancelled().into());
    }
    crate::system::process::check_deadline(deadline)?;
    match outcome {
        Err(error)
            if matches!(
                error.code(),
                Some("timeout" | "cancelled" | "auth_required" | "subscription_required" | "auth_check_failed")
            ) =>
        {
            Err(error)
        }
        Ok(exit) if !unconfirmed => Ok(exit),
        _ => Err(probe_failed().into()),
    }
}

fn reset(
    value: Option<&Value>,
    parse: fn(&Value) -> Option<String>,
) -> std::result::Result<Option<String>, Failure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse(value).map(Some).ok_or_else(probe_failed),
    }
}

fn rate(
    kind: LimitKind,
    percent: Option<&Value>,
    resets: Option<&Value>,
    parse: fn(&Value) -> Option<String>,
) -> std::result::Result<Window, Failure> {
    let resets_at = reset(resets, parse)?;
    window(kind, percent, resets_at).ok_or_else(probe_failed)
}

fn codex_bucket(data: &Value) -> std::result::Result<Vec<Window>, Failure> {
    let mut windows = Vec::new();
    for row in [data.get("primary"), data.get("secondary")]
        .into_iter()
        .flatten()
    {
        if row.is_null() {
            continue;
        }
        // A window without a length can be a requested one.
        if !row.is_object() || !row["windowDurationMins"].is_u64() {
            return Err(probe_failed());
        }
        if let Some(kind) = LimitKind::ALL
            .into_iter()
            .find(|kind| row["windowDurationMins"].as_u64() == Some(u64::from(kind.minutes())))
        {
            if windows.iter().any(|prior: &Window| prior.kind == kind) {
                return Err(probe_failed());
            }
            windows.push(rate(
                kind,
                row.get("usedPercent"),
                row.get("resetsAt"),
                time::from_timestamp,
            )?);
        }
    }
    Ok(ordered(windows))
}

fn codex_readings(result: &Value) -> std::result::Result<Vec<Window>, Failure> {
    let mut keyed = None;
    if let Some(Value::Object(buckets)) = result.get("rateLimitsByLimitId") {
        for (key, bucket) in buckets {
            if bucket["limitId"].as_str() != Some(key) {
                return Err(probe_failed());
            }
            if key == "codex" {
                keyed = Some(codex_bucket(bucket)?);
            }
        }
    } else if result
        .get("rateLimitsByLimitId")
        .is_some_and(|value| !value.is_null())
    {
        return Err(probe_failed());
    }
    let legacy = result
        .get("rateLimits")
        .filter(|row| row["limitId"] == "codex")
        .map(codex_bucket)
        .transpose()?;
    if keyed
        .as_ref()
        .zip(legacy.as_ref())
        .is_some_and(|(keyed, legacy)| keyed != legacy)
    {
        return Err(probe_failed());
    }
    if keyed.is_none() && result.get("rateLimits").is_some_and(|row| {
        !row.is_null() && row["limitId"].as_str().is_none()
    }) {
        // A number without a name can be the requested one.
        return Err(probe_failed());
    }
    Ok(keyed.or(legacy).unwrap_or_default())
}

pub(crate) fn claude_readings(result: &Value) -> std::result::Result<Vec<Window>, Failure> {
    match result.get("rate_limits_available") {
        None | Some(Value::Bool(false)) if result["rate_limits"].is_null() => return Ok(Vec::new()),
        Some(Value::Bool(true)) => (),
        _ => return Err(probe_failed()),
    }
    // The CLI reports null until it has a reading, for example on a new host.
    if result["rate_limits"].is_null() {
        return Ok(Vec::new());
    }
    let usage = result["rate_limits"].as_object().ok_or_else(probe_failed)?;
    let names = [
        (LimitKind::Session, "five_hour", "session"),
        (LimitKind::Weekly, "seven_day", "weekly_all"),
    ];
    let flat = match usage.get("limits") {
        None => &[][..],
        Some(value) => value.as_array().ok_or_else(probe_failed)?.as_slice(),
    };
    let mut windows = Vec::new();
    for (kind, nested_name, flat_name) in names {
        let nested = usage
            .get(nested_name)
            .filter(|row| !row.is_null())
            .map(|row| {
                rate(
                    kind,
                    row.get("utilization_precise")
                        .or_else(|| row.get("utilization")),
                    row.get("resets_at"),
                    time::from_iso,
                )
            })
            .transpose()?;
        let mut rows = flat.iter().filter(|row| {
            row["kind"] == flat_name
                && row.get("scope").is_none_or(|scope| scope == "account")
                && row.get("model").is_none()
                && row.get("surface").is_none()
        });
        let overlap = rows
            .next()
            .map(|row| {
                rate(
                    kind,
                    row.get("percent"),
                    row.get("resets_at"),
                    time::from_iso,
                )
            })
            .transpose()?;
        if rows.next().is_some()
            || nested
                .as_ref()
                .zip(overlap.as_ref())
                .is_some_and(|(a, b)| a != b)
        {
            return Err(probe_failed());
        }
        windows.extend(nested.or(overlap));
    }
    Ok(windows)
}

const WORKSPACE_READY: &str = "workspaceRoutingReady";

fn readiness(message: &Value, plan: &str) -> bool {
    message["method"] == "account/updated"
        && message["params"]["reason"] == WORKSPACE_READY
        && message["params"]["authMode"] == "chatgpt"
        && message["params"]["planType"].as_str() == Some(plan)
}

#[derive(Clone, Copy, Default)]
enum CodexStep {
    #[default]
    Initialize,
    SignIn,
    ManagedAuth,
    ProbeConfig,
    TaskConfig,
    Baseline,
    Quota,
    ConfirmAccount,
    ConfirmAuth,
    Finished,
}

#[derive(Default)]
struct CodexProbe {
    expected: i64,
    task_cwd: String,
    plan: String,
    routing: Value,
    notifications: Vec<Value>,
    changed: bool,
    retried_baseline: bool,
    retried_quota: bool,
    quota_sent: Option<Clock>,
    /// The readings and the clocks around them.
    quota: Option<(Clock, Clock, Vec<Window>)>,
    /// The quota reply named the signed-in account.
    named: bool,
    /// The account and its routing were the same before and after the quota.
    bound: bool,
    step: CodexStep,
    /// The home that App Server reports.
    home: Option<String>,
}

impl CodexProbe {
    fn request(&mut self, step: CodexStep, method: &str, params: Option<Value>) -> Reply {
        self.expected += 1;
        self.step = step;
        let mut frame = json!({"id": self.expected, "method":method});
        if let Some(params) = params {
            frame["params"] = params;
        }
        Reply::Send(rpc(&[frame]))
    }

    fn account(&mut self, step: CodexStep) -> Reply {
        self.request(step, "account/read", Some(json!({"refreshToken":false})))
    }

    fn config(&mut self, cwd: Option<&str>, step: CodexStep) -> Reply {
        let mut params = json!({"includeLayers":false});
        if let Some(cwd) = cwd {
            params["cwd"] = json!(cwd);
        }
        self.request(step, "config/read", Some(params))
    }

    fn auth(&mut self, step: CodexStep) -> Reply {
        self.request(
            step,
            "getAuthStatus",
            Some(json!({"includeToken":false,"refreshToken":false})),
        )
    }

    fn quota(&mut self) -> Reply {
        self.quota_sent = Some(Clock::now());
        self.request(CodexStep::Quota, "account/rateLimits/read", None)
    }

    fn finish(&mut self) -> Reply {
        self.step = CodexStep::Finished;
        Reply::Close
    }
}

fn managed_auth(result: &Value) -> bool {
    result["authMethod"] == "chatgpt"
        && result["requiresOpenaiAuth"] == true
        && result.get("authToken").is_none_or(Value::is_null)
}

pub(crate) fn first_party_config(result: &Value) -> bool {
    let config = &result["config"];
    config["model_provider"] == "openai"
        && config["chatgpt_base_url"] == "https://chatgpt.com/backend-api/"
        && config
            .get("openai_base_url")
            .is_none_or(|url| url.is_null() || url == "")
        && config.get("model_providers").is_none_or(|providers| {
            providers.is_null() || providers.is_object() && providers.get("openai").is_none()
        })
        && config.get("usage_url").is_none_or(Value::is_null)
}

/// Settings that select the login, its store or its network route. The probe
/// loads the user configuration and `codex exec --ignore-user-config` does not.
/// https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/login/src/auth/manager.rs
const LOGIN_SETTINGS: [&str; 3] = ["forced_chatgpt_workspace_id", "profile", "profiles"];
/// Parts of the names Codex gives such settings and features. A new one is
/// refused by its name, at the cost of a few that do not matter here.
const LOGIN_NAMES: [&str; 9] = [
    "auth", "account", "login", "identity", "credential", "secret", "api_key", "agent_instances", "proxy",
];

fn selects_login(key: &str) -> bool {
    let name = key.strip_prefix("features.").unwrap_or(key).split('.').next().unwrap_or_default();
    // MCP servers have their own sign-ins.
    !name.starts_with("mcp_")
        && (LOGIN_SETTINGS.contains(&name) || LOGIN_NAMES.iter().any(|part| name.contains(part)))
}

/// Managed and built-in layers apply to the probe and the run alike.
fn same_login_as_exec(result: &Value) -> bool {
    result["origins"].as_object().is_some_and(|origins| {
        origins.iter().all(|(key, origin)| {
            !selects_login(key)
                || matches!(
                    origin["name"]["type"].as_str(),
                    Some("packagedDefaults" | "mdm" | "system" | "enterpriseManaged" | "sessionFlags")
                )
        })
    })
}

fn first_party_routing(route: &Value) -> bool {
    route["chatgptAccountId"]
        .as_str()
        .is_some_and(|id| !id.is_empty())
        && route["backendOrigin"] == "https://chatgpt.com"
        && route["accountRoutingOverride"] == "NO_CONSTRAINT"
}

impl ControlProbe for CodexProbe {
    fn initial(&self) -> Vec<u8> {
        rpc(&[experimental_initialize_request(1)])
    }

    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        let message = strict_record(record, MAX_PROBE_BYTES)?;
        use CodexStep::*;
        let notification = message.get("id").is_none() && message["method"].is_string();
        // App Server reports other state, such as skills, at any time.
        if notification && message["method"] != "account/updated" {
            return Ok(Reply::Nothing);
        }
        if matches!(self.step, Finished) {
            return Err(probe_failed());
        }
        if notification {
            if self.plan.is_empty() {
                if self.notifications.len() == 8 {
                    return Err(unverified());
                }
                self.notifications.push(message);
            } else if !readiness(&message, &self.plan) {
                return Err(unverified());
            } else if matches!(self.step, Baseline | Quota | ConfirmAccount | ConfirmAuth) {
                self.changed = true;
            }
            return Ok(Reply::Nothing);
        }
        let result = &message["result"];
        let object = result.as_object().ok_or_else(probe_failed)?;
        if message["id"].as_i64() != Some(self.expected) || message.get("error").is_some() {
            return Err(probe_failed());
        }
        match self.step {
            Initialize => {
                self.home = result["codexHome"].as_str().map(str::to_owned);
                (self.expected, self.step) = (2, SignIn);
                Ok(Reply::Send(rpc(&[
                    initialized_notification(),
                    json!({"id":2,"method":"account/read","params":{"refreshToken":false}}),
                ])))
            }
            SignIn => {
                self.plan = codex_account_plan(object)?;
                if self
                    .notifications
                    .iter()
                    .any(|message| !readiness(message, &self.plan))
                {
                    return Err(unverified());
                }
                self.notifications.clear();
                Ok(self.auth(ManagedAuth))
            }
            ManagedAuth if managed_auth(result) => Ok(self.config(None, ProbeConfig)),
            ManagedAuth => Err(subscription_required()),
            ProbeConfig if first_party_config(result) && same_login_as_exec(result) => {
                Ok(self.config(Some(&self.task_cwd.clone()), TaskConfig))
            }
            TaskConfig if first_party_config(result) && same_login_as_exec(result) => Ok(self.account(Baseline)),
            ProbeConfig | TaskConfig => Err(unverified()),
            Baseline => {
                if codex_account_plan(object)? != self.plan {
                    return Err(unverified());
                }
                if std::mem::take(&mut self.changed) {
                    if self.retried_baseline {
                        return Ok(self.finish());
                    }
                    self.retried_baseline = true;
                    return Ok(self.account(Baseline));
                }
                self.routing = result["workspaceRouting"].clone();
                if self.routing.is_null() {
                    return Ok(self.finish());
                }
                if !first_party_routing(&self.routing) {
                    return Err(unverified());
                }
                Ok(self.quota())
            }
            Quota => {
                let received = Clock::now();
                let windows = codex_readings(result)?;
                let sent = self.quota_sent.take().ok_or_else(probe_failed)?;
                self.named = match result["accountId"].as_str() {
                    None | Some("") => false,
                    id if id == self.routing["chatgptAccountId"].as_str() => true,
                    // The number belongs to another login than the run's.
                    _ => return Err(unverified()),
                };
                self.quota = Some((sent, received, windows));
                Ok(self.account(ConfirmAccount))
            }
            ConfirmAccount => {
                if codex_account_plan(object)? != self.plan
                    || result["workspaceRouting"] != self.routing
                {
                    return Err(unverified());
                }
                Ok(self.auth(ConfirmAuth))
            }
            ConfirmAuth => {
                if !managed_auth(result) {
                    return Err(subscription_required());
                }
                if std::mem::take(&mut self.changed) {
                    self.quota = None;
                    if !self.retried_quota {
                        self.retried_quota = true;
                        return Ok(self.quota());
                    }
                } else {
                    self.bound = true;
                }
                Ok(self.finish())
            }
            Finished => Err(probe_failed()),
        }
    }
}

#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_PROVEN_USAGE: (Vec<Window>, Duration); }

/// Read the account and its quota in the environment of the run. The caller
/// starts the run while the readings last.
pub(crate) async fn preflight(
    provider: Provider,
    argv: &[OsString],
    probe_cwd: &Path,
    task_cwd: &Path,
    guard: &Guard,
    route: &Route,
    stop: &Stop,
    deadline: Instant,
    cleanup: &crate::run::operation::RunCleanup<'_>,
) -> Result<Snapshot> {
    #[cfg(test)]
    if let Ok((readings, lifetime)) = TEST_PROVEN_USAGE.try_with(Clone::clone) {
        return Ok(Snapshot::test_proven(readings, lifetime));
    }
    if provider == Provider::Claude {
        // Claude reads its usage in the process of the run. No such route
        // exists for images.
        return Err(unverified().into());
    }
    let mut probe = CodexProbe {
        expected: 1,
        task_cwd: config_path(task_cwd)?.to_owned(),
        ..Default::default()
    };
    let argv = command(argv, account_launch(provider, probe_cwd)?.argv());
    settle_probe(&argv, probe_cwd, &mut probe, stop, deadline, cleanup).await?;
    if !matches!(probe.step, CodexStep::Finished) {
        return Err(probe_failed().into());
    }
    super::check::verify_codex_home(probe.home.as_deref(), stop, deadline).await?;
    if !probe.bound {
        let now = Clock::now();
        Snapshot::new(now, now, None, Vec::new(), route).admit(guard, &mut Vec::new())?;
        return Err(unverified().into());
    }
    let (sent, received, windows) = probe.quota.ok_or_else(probe_failed)?;
    let proof = probe.named.then_some(Sample::Requested);
    Ok(Snapshot::new(sent, received, proof, windows, route))
}

/// Check the sign-in and its store before a guarded Claude run, and return the
/// state file next to that store. A restricted run never moves either.
pub(crate) async fn claude_state(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    (deadline, local_only): (Instant, crate::system::policy::LocalOnly),
    cleanup: &crate::run::operation::RunCleanup<'_>,
) -> Result<std::path::PathBuf> {
    let env = restricted_environment();
    let path = Provider::Claude.store(&env, cwd).ok_or_else(unverified)?;
    let configured = Provider::Claude.configured_folder(&env).map(|_| path.as_path());
    let state = Provider::Claude.state_folder(configured, &path)
        .ok_or_else(unverified)?
        .join(".claude.json");
    let store = crate::account::folder::bound_store(Provider::Claude)
        .unwrap_or_else(|| Store::new(Provider::Claude, Some(path)));
    let checked =
        claude_account_with(argv, cwd, stop, deadline, Some(&store), local_only, Some(cleanup)).await?;
    claude_subscription_plan(checked, local_only)?;
    if store.bound_path().is_none_or(|folder| !folder.is_dir()) {
        return Err(unverified().into());
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codex(result: Value) -> CodexProbe {
        let mut probe = CodexProbe {
            expected: 1,
            task_cwd: "/synthetic-task".to_owned(),
            ..Default::default()
        };
        let config = json!({"config": {
            "model_provider":"openai", "chatgpt_base_url":"https://chatgpt.com/backend-api/"
        }, "origins": {}});
        for (id, reply) in [
            (1, json!({})),
            (2, result.clone()),
            (
                3,
                json!({"authMethod":"chatgpt", "requiresOpenaiAuth":true, "authToken":null}),
            ),
            (4, config.clone()),
            (5, config),
            (6, result),
        ] {
            let frame = json!({"id":id, "result":reply}).to_string();
            assert!(
                matches!(probe.handle(frame.as_bytes()), Ok(Reply::Send(_))),
                "stage {id}"
            );
        }
        probe
    }

    fn account() -> Value {
        json!({
            "account": {"type":"chatgpt","planType":"plus"},
            "requiresOpenaiAuth":true,
            "workspaceRouting": {
                "chatgptAccountId":"synthetic-workspace",
                "backendOrigin":"https://chatgpt.com",
                "accountRoutingOverride":"NO_CONSTRAINT"
            }
        })
    }

    #[test]
    fn exact_readiness_spelling_retries_once_and_uses_no_quota_params() {
        let mut probe = codex(account());
        let hint = include_bytes!(
            "../../../../../../../tests/conformance/codex-workspace-routing-ready.json"
        );
        assert!(matches!(probe.handle(hint), Ok(Reply::Nothing)));
        assert!(matches!(
            probe.handle(br#"{"id":7,"result":{"accountId":"synthetic-workspace"}}"#),
            Ok(Reply::Send(_))
        ));
        let account = account();
        let reply = probe.handle(json!({"id":8, "result":account}).to_string().as_bytes());
        let Ok(Reply::Send(auth)) = reply else {
            panic!("expected auth recheck")
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&auth).unwrap(),
            json!({"id":9,"method":"getAuthStatus","params":{"includeToken":false,"refreshToken":false}})
        );
        let Ok(Reply::Send(retry)) = probe
            .handle(br#"{"id":9,"result":{"authMethod":"chatgpt","requiresOpenaiAuth":true}}"#)
        else {
            panic!("expected retry")
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&retry).unwrap(),
            json!({"id":10,"method":"account/rateLimits/read"})
        );
        assert!(probe.quota.is_none());
        probe
            .handle(br#"{"id":10,"result":{"accountId":"synthetic-workspace"}}"#)
            .unwrap();
        probe
            .handle(json!({"id":11, "result":account}).to_string().as_bytes())
            .unwrap();
        assert!(matches!(
            probe.handle(
                br#"{"id":12,"result":{"authMethod":"chatgpt","requiresOpenaiAuth":true}}"#
            ),
            Ok(Reply::Close)
        ));
        assert!(probe.quota.is_some());
        assert_eq!(
            probe.handle(br#"{"id":9,"result":{}}"#).err().unwrap().code,
            "usage_probe_failed"
        );
    }

    #[test]
    fn missing_account_and_routing_drift_discard_quota() {
        let mut probe = codex(account());
        probe.handle(br#"{"id":7,"result":{}}"#).unwrap();
        assert!(!probe.named);
        let mut next = account();
        next["workspaceRouting"]["chatgptAccountId"] = json!("different");
        assert_eq!(
            probe
                .handle(json!({"id":8,"result":next}).to_string().as_bytes())
                .err()
                .unwrap()
                .code,
            "auth_check_failed"
        );

        let mut probe = codex(account());
        let update = br#"{"method":"account/updated","params":{"reason":"workspace_routing_ready","authMode":"chatgpt","planType":"plus"}}"#;
        assert_eq!(
            probe.handle(update).err().unwrap().code,
            "auth_check_failed"
        );

        let mut probe = codex(account());
        probe
            .handle(br#"{"id":7,"result":{"accountId":"synthetic-workspace"}}"#)
            .unwrap();
        probe
            .handle(json!({"id":8,"result":account()}).to_string().as_bytes())
            .unwrap();
        let external =
            br#"{"id":9,"result":{"authMethod":"chatgptAuthTokens","requiresOpenaiAuth":true}}"#;
        assert_eq!(
            probe.handle(external).err().unwrap().code,
            "subscription_required"
        );
    }

    #[test]
    fn codex_notifications_about_other_state_do_not_fail_the_probe() {
        let mut probe = codex(account());
        for method in ["remoteControl/status/changed", "skills/changed"] {
            let frame = json!({"method":method, "params":{}}).to_string();
            assert!(matches!(probe.handle(frame.as_bytes()), Ok(Reply::Nothing)), "{method}");
        }
        assert!(matches!(
            probe.handle(br#"{"id":7,"result":{"accountId":"synthetic-workspace"}}"#),
            Ok(Reply::Send(_))
        ));
        let request = br#"{"id":8,"method":"skills/changed","params":{}}"#;
        assert_eq!(probe.handle(request).err().unwrap().code, "usage_probe_failed");
    }

    #[test]
    fn bucket_consistency_and_exact_durations() {
        let session = json!({"usedPercent":85, "windowDurationMins":300, "resetsAt":1950000000});
        let view = json!({"limitId":"codex","primary":session});
        let mut result = json!({"rateLimits":view, "rateLimitsByLimitId":{"codex":view}});
        assert_eq!(codex_readings(&result).unwrap()[0].used_percent, 85.0);
        result["rateLimits"]["secondary"] = session.clone();
        assert!(codex_readings(&result).is_err());
        result["rateLimits"]["secondary"] = Value::Null;
        result["rateLimits"]["primary"]["usedPercent"] = json!(20);
        assert!(codex_readings(&result).is_err());
        result["rateLimitsByLimitId"]["codex"]["limitId"] = json!("other");
        assert!(codex_readings(&result).is_err());

        let one = |row: Value| codex_readings(&json!({"rateLimits":row}));
        assert!(one(json!({"limitId":"other","primary":session})).unwrap().is_empty());
        assert!(one(json!({"limitId":null,"primary":session})).is_err());
        assert!(one(json!({"limitId":"codex","primary":{"usedPercent":85}})).is_err());
    }

    #[test]
    fn claude_fractional_precision_and_scoping() {
        let reset = "2029-01-01T00:00:00Z";
        let mut result = json!({"rate_limits_available":true,"rate_limits":{
            "five_hour":{"utilization":85, "utilization_precise":84.5,"resets_at":reset},
            "limits":[{"kind":"session","percent":84.5,"resets_at":reset},
                      {"kind":"weekly_all","percent":99,"resets_at":reset,"model":"other"}],
        }});
        let reading = claude_readings(&result).unwrap();
        assert_eq!(reading.len(), 1);
        assert_eq!(reading[0].used_percent, 84.5);
        result["rate_limits"]["limits"][0]["percent"] = json!(85.4);
        assert!(claude_readings(&result).is_err());
        result["rate_limits_available"] = json!(false);
        assert!(claude_readings(&result).is_err());
        assert!(claude_readings(&json!({})).unwrap().is_empty());
        assert!(strict_record(br#"{"field":1,"field":2}"#, 100).is_err());
    }
}

#[cfg(test)]
mod settlement_tests {
    use super::*;
    use crate::system::process::{Exit, Output, StopReason, stop_channel};

    #[test]
    fn cancellation_and_deadline_win_after_an_earlier_successful_exit() {
        let exit = || {
            Ok(Exit {
                code: 0,
                stderr: String::new(),
                output: Output::Complete,
            })
        };
        let (sender, stop) = stop_channel();
        let error = settled_probe_result(exit(), false, &stop, Instant::now()).unwrap_err();
        assert_eq!(error.code(), Some("timeout"));
        sender.request(StopReason::Cancel);
        let error = settled_probe_result(
            exit(),
            false,
            &stop,
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap_err();
        assert_eq!(error.code(), Some("cancelled"));
    }
}
