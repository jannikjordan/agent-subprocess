//! The App Server exchange that reads a Codex account and its quota.

use super::*;

const WORKSPACE_READY: &str = "workspaceRoutingReady";

fn readiness(message: &Value, plan: &str) -> bool {
    message["method"] == "account/updated"
        && message["params"]["reason"] == WORKSPACE_READY
        && message["params"]["authMode"] == "chatgpt"
        && message["params"]["planType"].as_str() == Some(plan)
}

#[derive(Clone, Copy, Default)]
pub(super) enum CodexStep {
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
pub(super) struct CodexProbe {
    pub(super) expected: i64,
    pub(super) task_cwd: String,
    pub(super) plan: String,
    pub(super) routing: Value,
    pub(super) notifications: Vec<Value>,
    pub(super) changed: bool,
    pub(super) retried_baseline: bool,
    pub(super) retried_quota: bool,
    pub(super) quota_sent: Option<Clock>,
    /// The readings and the clocks around them.
    pub(super) quota: Option<(Clock, Clock, Vec<Window>)>,
    /// The quota reply named the signed-in account.
    pub(super) named: bool,
    /// The account and its routing were the same before and after the quota.
    pub(super) bound: bool,
    pub(super) step: CodexStep,
    /// The home that App Server reports.
    pub(super) home: Option<String>,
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

    fn account_updated(&mut self, message: Value) -> std::result::Result<Reply, Failure> {
        use CodexStep::*;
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
        Ok(Reply::Nothing)
    }

    /// Take the reply to the request of the current step.
    fn answered(
        &mut self,
        result: &Value,
        object: &serde_json::Map<String, Value>,
    ) -> std::result::Result<Reply, Failure> {
        use CodexStep::*;
        match self.step {
            Initialize => Ok(self.initialized(result)),
            SignIn => self.signed_in(object),
            ManagedAuth if managed_auth(result) => Ok(self.config(None, ProbeConfig)),
            ManagedAuth => Err(subscription_required()),
            ProbeConfig if first_party_config(result) && same_login_as_exec(result) => {
                Ok(self.config(Some(&self.task_cwd.clone()), TaskConfig))
            }
            TaskConfig if first_party_config(result) && same_login_as_exec(result) => Ok(self.account(Baseline)),
            ProbeConfig | TaskConfig => Err(unverified()),
            Baseline => self.baseline(result, object),
            Quota => self.quota_read(result),
            ConfirmAccount => self.account_confirmed(result, object),
            ConfirmAuth => self.auth_confirmed(result),
            Finished => Err(probe_failed()),
        }
    }

    fn initialized(&mut self, result: &Value) -> Reply {
        self.home = result["codexHome"].as_str().map(str::to_owned);
        (self.expected, self.step) = (2, CodexStep::SignIn);
        Reply::Send(rpc(&[
            initialized_notification(),
            json!({"id":2,"method":"account/read","params":{"refreshToken":false}}),
        ]))
    }

    fn signed_in(
        &mut self,
        object: &serde_json::Map<String, Value>,
    ) -> std::result::Result<Reply, Failure> {
        self.plan = codex_account_plan(object)?;
        if self
            .notifications
            .iter()
            .any(|message| !readiness(message, &self.plan))
        {
            return Err(unverified());
        }
        self.notifications.clear();
        Ok(self.auth(CodexStep::ManagedAuth))
    }

    fn baseline(
        &mut self,
        result: &Value,
        object: &serde_json::Map<String, Value>,
    ) -> std::result::Result<Reply, Failure> {
        if codex_account_plan(object)? != self.plan {
            return Err(unverified());
        }
        if std::mem::take(&mut self.changed) {
            if self.retried_baseline {
                return Ok(self.finish());
            }
            self.retried_baseline = true;
            return Ok(self.account(CodexStep::Baseline));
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

    fn quota_read(&mut self, result: &Value) -> std::result::Result<Reply, Failure> {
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
        Ok(self.account(CodexStep::ConfirmAccount))
    }

    fn account_confirmed(
        &mut self,
        result: &Value,
        object: &serde_json::Map<String, Value>,
    ) -> std::result::Result<Reply, Failure> {
        if codex_account_plan(object)? != self.plan || result["workspaceRouting"] != self.routing {
            return Err(unverified());
        }
        Ok(self.auth(CodexStep::ConfirmAuth))
    }

    fn auth_confirmed(&mut self, result: &Value) -> std::result::Result<Reply, Failure> {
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
            return self.account_updated(message);
        }
        let result = &message["result"];
        let object = result.as_object().ok_or_else(probe_failed)?;
        if message["id"].as_i64() != Some(self.expected) || message.get("error").is_some() {
            return Err(probe_failed());
        }
        self.answered(result, object)
    }
}
