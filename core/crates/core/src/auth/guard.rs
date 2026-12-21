//! Strict quota probes, separate from best-effort inventory.

use super::*;
use crate::claims::Store;
use crate::exact_json::Payload;
use crate::process::{
    RecordMode, restricted_environment, run_child_with_settlement, settle_orphans,
};
use crate::usage_headroom::{Clock, Guard, Snapshot};
use crate::user_cli::filesystem;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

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
) -> Result<()> {
    let initial = probe.initial();
    let mut size = 0;
    let mut reply = |record: &[u8]| {
        size += record.len();
        if size > MAX_STATUS_BYTES {
            return Err(probe_failed());
        }
        probe.handle(record)
    };
    let invocation = Invocation {
        argv,
        cwd,
        input: initial,
        interactive: true,
        records: RecordMode::StrictJson,
        label: hook_label!("usage-guard"),
    };
    let (outcome, unconfirmed) =
        run_child_with_settlement(invocation, &mut reply, stop, deadline, None).await;
    let outcome = outcome.and_then(|exit| exit.complete());
    let settled = settle_orphans(deadline.min(Instant::now() + Duration::from_secs(1))).await;
    match outcome {
        Err(error) if matches!(error.code(), Some("timeout" | "cancelled")) => Err(error),
        _ if unconfirmed || settled.is_err() => Err(probe_failed().into()),
        Ok(exit) if exit.code == 0 => Ok(()),
        Err(error)
            if matches!(
                error.code(),
                Some("auth_required" | "subscription_required" | "auth_check_failed")
            ) =>
        {
            Err(error)
        }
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
        if !row.is_object() {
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
    Ok(keyed.or(legacy).unwrap_or_default())
}

fn claude_readings(result: &Value) -> std::result::Result<Vec<Window>, Failure> {
    match result.get("rate_limits_available") {
        None | Some(Value::Bool(false)) => return Ok(Vec::new()),
        Some(Value::Bool(true)) => (),
        _ => return Err(probe_failed()),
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

#[derive(Default)]
struct ClaudeProbe {
    stage: u8,
    sent: Option<Clock>,
    sample: Option<(Clock, Vec<Window>)>,
}

impl ControlProbe for ClaudeProbe {
    fn initial(&self) -> Vec<u8> {
        control("initialize", json!({"subtype":"initialize"}))
    }

    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        let message = strict_record(record, MAX_STATUS_BYTES)?;
        let reply = &message["response"];
        let result = &reply["response"];
        if message["type"] != "control_response"
            || reply["subtype"] != "success"
            || !result.is_object()
        {
            return Err(probe_failed());
        }
        match (self.stage, reply["request_id"].as_str()) {
            (0, Some("initialize")) => {
                self.stage = 1;
                self.sent = Some(Clock::now());
                Ok(Reply::Send(control(
                    "usage",
                    json!({"subtype":"get_usage","skip_behaviors":true}),
                )))
            }
            (1, Some("usage")) => {
                self.sample = Some((Clock::now(), claude_readings(result)?));
                self.stage = 2;
                Ok(Reply::Close)
            }
            _ => Err(probe_failed()),
        }
    }
}

const WORKSPACE_READY: &str = "workspace_routing_ready";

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
    quota: Option<Value>,
    step: CodexStep,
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

fn first_party_config(result: &Value) -> bool {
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

fn first_party_routing(route: &Value) -> bool {
    route["chatgptAccountId"]
        .as_str()
        .is_some_and(|id| !id.is_empty())
        && route["backendOrigin"] == "https://chatgpt.com"
        && route["accountRoutingOverride"] == "NO_CONSTRAINT"
}

impl ControlProbe for CodexProbe {
    fn initial(&self) -> Vec<u8> {
        let mut initialize = initialize_request(1);
        initialize["params"]["capabilities"] = json!({"experimentalApi":true});
        rpc(&[initialize])
    }

    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        let message = strict_record(record, MAX_STATUS_BYTES)?;
        use CodexStep::*;
        if matches!(self.step, Finished) {
            return Err(probe_failed());
        }
        if message.get("id").is_none() && message["method"] == "account/updated" {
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
                self.expected = 2;
                self.step = SignIn;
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
            ProbeConfig if first_party_config(result) => {
                Ok(self.config(Some(&self.task_cwd.clone()), TaskConfig))
            }
            TaskConfig if first_party_config(result) => Ok(self.account(Baseline)),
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
                codex_readings(result)?;
                self.quota = (result["accountId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
                    && result["accountId"] == self.routing["chatgptAccountId"])
                    .then(|| result.clone());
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
                }
                Ok(self.finish())
            }
            Finished => Err(probe_failed()),
        }
    }
}

#[derive(PartialEq, Eq)]
struct Executable {
    path: PathBuf,
    identity: filesystem::Identity,
    size: u64,
    modified: SystemTime,
}

impl Executable {
    fn open(path: PathBuf) -> std::io::Result<Self> {
        let file = filesystem::open(&path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || filesystem::alias(&metadata) {
            return Err(std::io::Error::other("expected a regular executable"));
        }
        Ok(Self {
            path,
            identity: filesystem::identity(&file)?,
            size: metadata.len(),
            modified: metadata.modified()?,
        })
    }

    async fn read(path: PathBuf, stop: &Stop, deadline: Instant) -> Result<Self> {
        crate::process::before_stop(
            crate::process::bounded_fs(
                "usage-executable",
                deadline,
                "The provider executable could not be verified.",
                move || Self::open(path).map_err(|_| unverified()),
            ),
            stop,
            deadline,
        )
        .await?
        .map_err(Into::into)
    }
}

pub(crate) struct Admission {
    snapshot: Snapshot,
    executable: Executable,
    store: Option<Store>,
}

impl Admission {
    /// Recheck the bound executable and store immediately before launch.
    pub(crate) async fn recheck(&self, stop: &Stop, deadline: Instant) -> Result<()> {
        if Executable::read(self.executable.path.clone(), stop, deadline).await? != self.executable
        {
            return Err(unverified().into());
        }
        if let Some(store) = &self.store {
            let store = store.clone();
            crate::process::before_stop(
                crate::process::bounded_fs(
                    "usage-store",
                    deadline,
                    "The provider credential store could not be verified.",
                    move || store.verify_launch_path().map_err(|_| unverified()),
                ),
                stop,
                deadline,
            )
            .await??;
        }
        Ok(())
    }

    pub(crate) fn readings(&self, guard: &Guard) -> Vec<Window> {
        self.snapshot.readings(guard, Clock::now())
    }
}

/// A guarded run reads fresh status under the restricted environment. Codex
/// exec and Claude quota responses currently lack the required native binding.
pub(crate) async fn preflight(
    provider: Provider,
    argv: &[OsString],
    probe_cwd: &Path,
    task_cwd: &Path,
    guard: &Guard,
    stop: &Stop,
    deadline: Instant,
) -> Result<Admission> {
    let executable = Executable::read(PathBuf::from(&argv[0]), stop, deadline).await?;
    match provider {
        Provider::Codex => {
            let mut probe = CodexProbe {
                expected: 1,
                task_cwd: config_path(task_cwd)?.to_owned(),
                ..Default::default()
            };
            let argv = command(argv, account_launch(provider, probe_cwd)?.argv());
            settle_probe(&argv, probe_cwd, &mut probe, stop, deadline).await?;
            if !matches!(probe.step, CodexStep::Finished) {
                return Err(probe_failed().into());
            }
            guard.admit(&[])?;
            // App Server's account cannot currently be attested by exec.
            Err(unverified().into())
        }
        Provider::Claude => {
            let store = Store::new(
                provider,
                provider.store(&restricted_environment(), task_cwd),
            );
            let original =
                claude_account_with(argv, task_cwd, stop, deadline, Some(&store), true).await?;
            let plan = claude_subscription_plan(original)?;
            if store.bound_path().is_none() {
                return Err(unverified().into());
            }
            let probe_argv = command(argv, claude_usage_launch().argv());
            let mut probe = ClaudeProbe::default();
            settle_probe(&probe_argv, task_cwd, &mut probe, stop, deadline).await?;
            let (received, windows) = probe.sample.take().ok_or_else(probe_failed)?;
            let sent = probe.sent.ok_or_else(probe_failed)?;
            // get_usage currently supplies neither generation binding nor
            // runtime freshness. Discard its percentages even on new CLIs.
            let snapshot = Snapshot::new(sent, received, None, windows);
            let admission = Admission {
                snapshot,
                executable,
                store: Some(store),
            };
            if guard.admit(&admission.readings(guard)).is_ok() {
                let current = claude_account_with(
                    argv,
                    task_cwd,
                    stop,
                    deadline,
                    admission.store.as_ref(),
                    true,
                )
                .await?;
                if claude_subscription_plan(current)? != plan {
                    return Err(unverified().into());
                }
            }
            Ok(admission)
        }
    }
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
        }});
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
            "../../../../../protocol/conformance/codex-workspace-routing-ready.json"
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
        assert!(probe.quota.is_none());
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
        let update = br#"{"method":"account/updated","params":{"reason":"workspaceRoutingReady","authMode":"chatgpt","planType":"plus"}}"#;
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
    fn bucket_consistency_and_exact_durations() {
        let session = json!({"usedPercent":85, "windowDurationMins":300, "resetsAt":1950000000});
        let view = json!({"limitId":"codex","primary":session});
        let mut result = json!({"rateLimits":view, "rateLimitsByLimitId":{"codex":view}});
        assert_eq!(codex_readings(&result).unwrap()[0].used_percent, 85.0);
        result["rateLimits"]["secondary"] = session;
        assert!(codex_readings(&result).is_err());
        result["rateLimits"]["secondary"] = Value::Null;
        result["rateLimits"]["primary"]["usedPercent"] = json!(20);
        assert!(codex_readings(&result).is_err());
        result["rateLimitsByLimitId"]["codex"]["limitId"] = json!("other");
        assert!(codex_readings(&result).is_err());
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
        assert!(strict_record(br#"{"field":1,"field":2}"#, 100).is_err());
    }
}
