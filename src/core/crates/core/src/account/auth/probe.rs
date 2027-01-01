//! The account and model reads of a CLI: control messages over stdin, without
//! a prompt.

use crate::system::process::StartGate;
use super::*;
use super::screen::screened;
use crate::account::local_only::{admit_start, codex_start};
use crate::providers::{restrict_codex_launch, restrict_launch};
use crate::system::policy::LocalOnly;

fn control(request_id: &str, request: Value) -> Vec<u8> {
    rpc(&[json!({ "type": "control_request", "request_id": request_id, "request": request })])
}

/// A control-message probe: the first stdin message and a record handler.
pub(super) trait ControlProbe {
    fn initial(&self) -> Vec<u8>;
    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure>;
    /// What the CLI's last words say about why it ended.
    fn diagnose(&self, _stderr: &str) -> Option<Failure> {
        None
    }
}

pub(super) struct ClaudeUsageRead {
    pub(super) size: usize,
    pub(super) initialized: bool,
    pub(super) limits: Vec<Window>,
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

pub(super) struct CodexAccountRead {
    pub(super) size: usize,
    pub(super) initialized: bool,
    pub(super) include_usage: bool,
    pub(super) api_key: bool,
    /// The account reply arrived.
    pub(super) answered: bool,
    pub(super) plan: Option<String>,
    pub(super) limits: Vec<Window>,
    /// The home that App Server reports.
    pub(super) home: Option<String>,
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
            self.home = result.get("codexHome").and_then(Value::as_str).map(str::to_owned);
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
        self.answered = true;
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
pub(super) async fn run_control_probe(
    (argv, gate): (&[OsString], StartGate),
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
    let exit = run_child((invocation, gate), &mut reply, stop, deadline, None)
        .await?
        .complete()?;
    let code = exit.code;
    let rejection = rejection.or_else(|| (code != 0).then(|| probe.diagnose(&exit.stderr)).flatten());
    match rejection {
        Some(failure) => Err(failure.into()),
        None => Ok(code),
    }
}

pub(super) struct CatalogProbe {
    pub(super) provider: Provider,
    pub(super) bytes: usize,
    pub(super) request_id: u64,
    pub(super) catalog: crate::rules::model_catalog::CodexCatalog,
    /// Claude's rows. Codex rows stay in `catalog`, which also resolves names.
    pub(super) models: Option<Vec<crate::rules::model_catalog::Model>>,
    pub(super) complete: bool,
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
        if self.complete {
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
            self.complete = true;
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
            self.complete = true;
            return Ok(Reply::Close);
        };
        self.request_id += 1;
        frames.push(json!({"id": self.request_id, "method": "model/list", "params": CodexCatalog::params(cursor.as_deref(), false)}));
        Ok(Reply::Send(rpc(&frames)))
    }
}

#[cfg(test)]
pub(crate) async fn inventory_models(
    provider: Provider,
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<Vec<crate::rules::model_catalog::Model>> {
    models_of(provider, argv, cwd, LocalOnly::Off, stop, deadline).await
}

/// The models the CLI lists, read without a thread or prompt.
pub(crate) async fn models_of(
    provider: Provider,
    argv: &[OsString],
    cwd: &Path,
    local_only: LocalOnly,
    stop: &Stop,
    deadline: Instant,
) -> Result<Vec<crate::rules::model_catalog::Model>> {
    let probe = read_catalog(provider, argv, cwd, local_only, stop, deadline).await?;
    Ok(match provider {
        Provider::Codex => probe.catalog.inventory(),
        Provider::Claude => probe.models.ok_or_else(crate::rules::model_catalog::unavailable)?,
    })
}

/// The ID that a Codex family name stands for, from the catalog of this CLI.
pub(crate) async fn codex_family_id(
    argv: &[OsString],
    cwd: &Path,
    (family, effort): (&str, Option<&str>),
    (stop, deadline, local_only): (&Stop, Instant, LocalOnly),
) -> Result<String> {
    let probe = read_catalog(Provider::Codex, argv, cwd, local_only, stop, deadline).await?;
    Ok(probe.catalog.resolve(family, effort)?)
}

/// Read the whole catalog over the account launch, without a thread or prompt.
async fn read_catalog(
    provider: Provider,
    argv: &[OsString],
    cwd: &Path,
    local_only: LocalOnly,
    stop: &Stop,
    deadline: Instant,
) -> Result<CatalogProbe> {
    let (launch, start) = match provider {
        Provider::Codex => (account_launch(provider, cwd, local_only)?, codex_start(local_only)),
        Provider::Claude => {
            let mut launch = claude_usage_launch();
            restrict_launch(&mut launch, local_only);
            (launch, admit_start(local_only, "Claude models", cwd, stop, deadline).await?)
        }
    };
    let argv = command(argv, launch.argv());
    let mut probe = CatalogProbe {
        provider, bytes: 0, request_id: 1, catalog: Default::default(), models: None, complete: false,
    };
    let budget = deadline.min(Instant::now() + std::time::Duration::from_secs(5));
    // Claude's probe is no App Server.
    let screen = if provider == Provider::Codex { local_only } else { LocalOnly::Off };
    let mut screened = screened(&mut probe, screen);
    let read = run_control_probe((&argv, start), cwd, &mut screened, hook_label!("account"), stop, budget);
    match read.await {
        Ok(0) if probe.complete => Ok(probe),
        Err(error) if error.code().is_some_and(crate::rules::local_only::is_refusal) => Err(error),
        Err(error) if is_cancelled(&error) || (error.code() == Some("timeout") && budget == deadline) => Err(error),
        _ => Err(crate::rules::model_catalog::unavailable().into()),
    }
}

pub(super) fn is_cancelled(error: &Error) -> bool {
    error.code() == Some("cancelled")
}

pub(super) fn claude_usage_launch() -> Launch {
    claude_launch(
        Permission::PromptOnly,
        // No prompt is ever sent, so no model or effort is named.
        None,
        None,
        "stream-json",
        Session::Ephemeral,
    )
}

/// What reading the account status launches.
pub fn account_launch(
    provider: Provider,
    cwd: &Path,
    local_only: LocalOnly,
) -> std::result::Result<Launch, Failure> {
    Ok(match provider {
        Provider::Codex => {
            let mut launch = codex_account_launch(config_path(cwd)?);
            restrict_codex_launch(&mut launch, local_only);
            launch
        }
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
