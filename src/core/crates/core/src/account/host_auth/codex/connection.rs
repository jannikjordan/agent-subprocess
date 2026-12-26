//! The account requests and login notifications of one App Server connection.

use super::{
    CANCEL_GRACE, EARLY_LIMIT, Exchange, LOGOUT_POLL_INTERVAL, SNAPSHOT_GRACE,
    account_method_missing, failed,
};
use crate::account::host_auth::{Method, Progress, Snapshot, Status};
use crate::base::failure::{Failure, Result};
use crate::providers::codex_app_server::rpc::{self, Message, Received, RequestId};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::time::Duration;
use tokio::io::AsyncBufRead;
use tokio::time::{Instant, sleep, timeout_at};

pub(super) struct Connection<R> {
    pub(super) reader: rpc::Reader<R>,
    pub(super) writer: rpc::Writer,
    pub(super) early: VecDeque<(String, Completion)>,
}

pub(super) enum ReplyFor {
    Login(Method),
    Logout,
    Other,
}

impl<R: AsyncBufRead + Unpin> Connection<R> {
    async fn receive(&mut self) -> Result<Message> {
        loop {
            match rpc::receive(&mut self.reader, &mut self.writer, &[])
                .await
                .map_err(|_| failed())?
            {
                Some(Received::Message(frame)) => return Ok(frame),
                Some(Received::UnsupportedRequest { .. }) => {}
                None => return Err(failed().into()),
            }
        }
    }

    async fn reply(&mut self, expected: &RequestId, request: ReplyFor) -> Result<Value> {
        let login = match request {
            ReplyFor::Login(method) => Some(method),
            _ => None,
        };
        let mut account_updated = false;
        loop {
            match self.receive().await? {
                Message::Response { id, result } if &id == expected => return Ok(result),
                Message::Error { id, error } if &id == expected => {
                    let failure = if error.code == -32601 {
                        if !account_updated
                            && (matches!(request, ReplyFor::Logout)
                                || (login.is_some() && self.early.is_empty()))
                        {
                            Failure::new("auth_method_missing", account_method_missing().message)
                        } else {
                            account_method_missing()
                        }
                    } else if matches!(request, ReplyFor::Logout) {
                        logout_failed(&error)
                    } else if login == Some(Method::Device)
                        && error.code == -32600
                        && error
                            .message
                            .to_ascii_lowercase()
                            .contains("device code login is not enabled")
                    {
                        Failure::new(
                            "auth_device_disabled",
                            "Enable device code authorization for Codex in ChatGPT Settings > Security.",
                        )
                    } else if login == Some(Method::Browser)
                        && error.code == -32603
                        && error.message
                            == "failed to start login server: Port 127.0.0.1:1457 is already in use"
                    {
                        Failure::new(
                            "auth_port_conflict",
                            "Codex's browser callback port is in use.",
                        )
                    } else {
                        failed()
                    };
                    return Err(failure.into());
                }
                Message::Notification { method, .. } if method == "account/updated" => {
                    account_updated = true;
                }
                Message::Notification { method, params } if login.is_some() => {
                    if let Some((id, success)) = completed(&method, params.as_ref()) {
                        if self.early.len() == EARLY_LIMIT {
                            return Err(failed().into());
                        }
                        self.early.push_back((id.to_owned(), success));
                    }
                }
                Message::Response { .. } | Message::Error { .. } => return Err(failed().into()),
                _ => {}
            }
        }
    }

    pub(super) async fn snapshot(&mut self) -> Result<Snapshot> {
        let id = self
            .writer
            .request("account/read", json!({"refreshToken":false}))
            .map_err(|_| failed())?;
        let data = self.reply(&id, ReplyFor::Other).await?;
        parse_snapshot(&data).ok_or_else(|| failed().into())
    }

    pub(super) async fn sign_out(&mut self, op: &Exchange<'_>, snapshot: &mut Snapshot) -> Result<()> {
        op.check()?;
        let id = self
            .writer
            .request_without_params("account/logout")
            .map_err(|_| failed())?;
        let reply = op.until(self.reply(&id, ReplyFor::Logout)).await??;
        if !reply.as_object().is_some_and(Map::is_empty) {
            return Err(failed().into());
        }

        // Confirm the account even if its status lags the logout reply.
        let verify = async {
            loop {
                let current = self.snapshot().await?;
                if current.status == Status::Out {
                    *snapshot = current;
                    return Ok(());
                }
                sleep(LOGOUT_POLL_INTERVAL).await;
            }
        };
        op.until(timeout_at(Instant::now() + SNAPSHOT_GRACE, verify))
            .await?
            .map_err(|_| failed())?
    }

    pub(super) async fn sign_in(
        &mut self,
        op: &Exchange<'_>,
        snapshot: &mut Snapshot,
        cancellation: &mut Option<&'static str>,
    ) -> Result<()> {
        let method = op.method.ok_or_else(failed)?;
        let variant = match method {
            Method::Browser => "chatgpt",
            Method::Device => "chatgptDeviceCode",
            Method::Terminal | Method::Gui => return Err(failed().into()),
        };
        op.check()?;
        let request = self
            .writer
            .request("account/login/start", json!({"type":variant}))
            .map_err(|_| failed())?;
        let mut login = None;
        let mut settled = false;
        let result = async {
            let response = op
                .until(self.reply(&request, ReplyFor::Login(method)))
                .await??;
            login = login_id(response.get("loginId")).map(str::to_owned);
            let id = login.as_deref().ok_or_else(failed)?;
            if response["type"] != variant {
                return Err(failed().into());
            }
            let progress = challenge(method, &response).ok_or_else(failed)?;
            op.check()?;
            (op.emit)(progress)?;
            let completion = op.until(self.completion(id)).await??;
            match completion {
                Completion::Success => {}
                Completion::Superseded => {
                    settled = true;
                    return Err(Failure::new(
                        "auth_superseded",
                        "The Codex account changed before sign-in completed.",
                    )
                    .into());
                }
                Completion::Failed => {
                    settled = true;
                    return Err(failed().into());
                }
                Completion::Invalid => return Err(failed().into()),
            }
            *snapshot = op.until(self.snapshot()).await??;
            settled = true;
            if snapshot.status != Status::Eligible {
                return Err(Failure::new(
                    "auth_flow_failed",
                    "Codex did not verify an eligible ChatGPT account after sign-in.",
                )
                .into());
            }
            Ok(())
        }
        .await;
        if result.is_err()
            && !settled
            && (login.is_some() || op.stop.is_set() || Instant::now() >= op.deadline)
        {
            let budget = Instant::now() + CANCEL_GRACE;
            if login.is_none() {
                let late = (Instant::now() + Duration::from_secs(1)).min(budget);
                if let Ok(Ok(response)) =
                    timeout_at(late, self.reply(&request, ReplyFor::Login(method))).await
                {
                    login = login_id(response.get("loginId")).map(str::to_owned);
                }
            }
            *cancellation = Some(match login {
                Some(id) => timeout_at(budget, self.cancel(&id))
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or("missing_acknowledgment"),
                None => "missing_attempt",
            });
        }
        result
    }

    pub(super) async fn completion(&mut self, expected: &str) -> Result<Completion> {
        if let Some((_, completion)) = self.early.drain(..).find(|(id, _)| id == expected) {
            return Ok(completion);
        }
        loop {
            if let Message::Notification { method, params } = self.receive().await?
                && let Some((id, completion)) = completed(&method, params.as_ref())
                && id == expected
            {
                return Ok(completion);
            }
        }
    }

    async fn cancel(&mut self, login: &str) -> Option<&'static str> {
        let id = self
            .writer
            .request("account/login/cancel", json!({"loginId":login}))
            .ok()?;
        let reply = self.reply(&id, ReplyFor::Other).await.ok()?;
        if reply.as_object()?.len() != 1 {
            return None;
        }
        match reply["status"].as_str()? {
            "canceled" => Some("accepted"),
            "notFound" => Some("missing_attempt"),
            _ => None,
        }
    }
}

pub(super) fn login_id(value: Option<&Value>) -> Option<&str> {
    let value = value?.as_str()?;
    crate::providers::is_session_id(value).then_some(value)
}

pub(super) enum Completion {
    Success,
    Failed,
    Superseded,
    Invalid,
}

pub(super) fn completed<'a>(method: &str, params: Option<&'a Value>) -> Option<(&'a str, Completion)> {
    if method != "account/login/completed" {
        return None;
    }
    let params = params?;
    let id = login_id(params.get("loginId"))?;
    let completion = match params["success"].as_bool() {
        Some(true) => Completion::Success,
        Some(false) if params["error"] == "account changed before sign-in completed" => {
            Completion::Superseded
        }
        Some(false) => Completion::Failed,
        None => Completion::Invalid,
    };
    Some((id, completion))
}

pub(super) fn challenge(method: Method, answer: &Value) -> Option<Progress> {
    match method {
        Method::Browser => {
            let url = answer["authUrl"].as_str()?;
            browser_url(url).then(|| Progress::Browser(url.into()))
        }
        Method::Device => {
            let url = answer["verificationUrl"].as_str()?;
            let code = answer["userCode"].as_str()?;
            (url == "https://auth.openai.com/codex/device"
                && (4..=32).contains(&code.len())
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
            .then(|| Progress::Device(url.into(), code.into()))
        }
        Method::Terminal | Method::Gui => None,
    }
}

pub(super) fn browser_url(value: &str) -> bool {
    if value.len() > 4096
        || value
            .bytes()
            .any(|byte| !byte.is_ascii_graphic() || b"#\\".contains(&byte))
    {
        return false;
    }
    let Some(query) = value.strip_prefix("https://auth.openai.com/oauth/authorize?") else {
        return false;
    };
    let mut keys = std::collections::HashSet::new();
    let mut redirect = false;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || !keys.insert(key)
            || !valid_query_value(value)
        {
            return false;
        }
        if key == "redirect_uri" {
            redirect = matches!(
                value.replace("%3a", "%3A").replace("%2f", "%2F").as_str(),
                "http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback"
                    | "http%3A%2F%2F127.0.0.1%3A1457%2Fauth%2Fcallback"
            );
        }
    }
    redirect
}

fn valid_query_value(value: &str) -> bool {
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'%' => {
                let decoded = bytes
                    .next()
                    .and_then(|byte| char::from(byte).to_digit(16))
                    .zip(bytes.next().and_then(|byte| char::from(byte).to_digit(16)))
                    .map(|(high, low)| high * 16 + low);
                if !decoded.is_some_and(|byte| {
                    (32..127).contains(&byte) && !b"%#\\".contains(&(byte as u8))
                }) {
                    return false;
                }
            }
            byte if byte.is_ascii_alphanumeric() || b"-._~+".contains(&byte) => {}
            _ => return false,
        }
    }
    true
}

pub(super) fn parse_snapshot(data: &Value) -> Option<Snapshot> {
    use crate::account::auth::AuthSource;
    let required = data["requiresOpenaiAuth"].as_bool()?;
    let account = data.get("account")?;
    let status = match (required, account.is_null()) {
        (true, true) => Status::Out,
        (false, true) => Status::Unknown,
        (false, false) => return None,
        (true, false) => match account["type"].as_str()? {
            "apiKey" | "amazonBedrock" | "gcp" => Status::Ineligible,
            "chatgpt" => {
                let plan = account["planType"].as_str()?;
                if !(1..=64).contains(&plan.len())
                    || !plan.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                    })
                {
                    return None;
                }
                let public_plan = crate::account::auth::public_codex_plan(plan);
                let status = if crate::account::auth::codex_account_plan(data.as_object()?).is_ok() {
                    Status::Eligible
                } else {
                    Status::Ineligible
                };
                return Some(Snapshot {
                    auth_source: (status == Status::Eligible).then_some(AuthSource::Subscription),
                    status,
                    plan: public_plan,
                });
            }
            _ => return None,
        },
    };
    Some(Snapshot {
        status,
        plan: None,
        auth_source: crate::account::auth::codex_api_key(data.as_object()?).then_some(AuthSource::ApiKey),
    })
}

fn logout_failed(error: &rpc::RemoteError) -> Failure {
    let message = match error.code {
        -32600
            if error.message
                == "Configured external authentication is owned by the app-server host and cannot be changed through account RPCs." =>
        {
            "Codex logout failed because the App Server host owns the configured authentication."
        }
        -32600 => "The Codex App Server rejected the logout request (JSON-RPC error -32600).",
        -32603 => {
            let detail = error.message.strip_prefix("logout failed: ").unwrap_or("");
            // Only emit fixed descriptions. Native error chains can contain credentials.
            let reason = detail.split_once(": ").map_or(detail, |(reason, _)| reason);
            match reason {
                "failed to delete auth from keyring" => {
                    "Codex logout failed to delete auth from the keyring."
                }
                "failed to delete auth from encrypted auth storage" => {
                    "Codex logout failed to delete auth from encrypted storage."
                }
                "failed to load CLI auth from keyring" => {
                    "Codex logout failed to load auth from the keyring."
                }
                "failed to load CLI auth from encrypted auth storage" => {
                    "Codex logout failed to load auth from encrypted storage."
                }
                "failed to deserialize CLI auth from file"
                | "failed to deserialize CLI auth from keyring"
                | "failed to deserialize CLI auth from encrypted auth storage" => {
                    "Codex logout failed to parse stored authentication."
                }
                "Permission denied (os error 13)" | "Operation not permitted (os error 1)" => {
                    "Codex logout was denied access to the authentication store."
                }
                _ => "The Codex App Server could not complete logout (JSON-RPC error -32603).",
            }
        }
        _ => return failed(),
    };
    Failure::new("auth_flow_failed", message)
}
