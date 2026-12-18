//! Dedicated host authentication operations for the installed provider.
use crate::failure::{Failure, Result};
use crate::operation;
use crate::process::{Stop, StopReason};
use crate::protocol::{self, Writer};
use crate::providers::Provider;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Status,
    SignIn,
    SignOut,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::SignIn => "sign_in",
            Self::SignOut => "sign_out",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Browser,
    Device,
    Terminal,
}

#[derive(Debug)]
pub struct Identity {
    id: String,
    provider: Provider,
    action: Action,
}

impl Identity {
    pub(crate) fn parse(frame: Map<String, Value>) -> Option<Self> {
        let id = frame.get("auth_id")?.as_str()?;
        let provider = Provider::parse(frame.get("provider")?.as_str()?)?;
        let action = match frame.get("action")?.as_str()? {
            "status" => Action::Status,
            "sign_in" => Action::SignIn,
            "sign_out" => Action::SignOut,
            _ => return None,
        };
        protocol::is_wire_id(id).then(|| Self {
            id: id.into(),
            provider,
            action,
        })
    }

    fn envelope(&self) -> Value {
        json!({"auth_id":self.id, "provider":self.provider.name(), "action":self.action.name()})
    }
}

#[derive(Debug)]
pub struct Request {
    seconds: f64,
    executable: Option<Vec<String>>,
    method: Option<Method>,
}

impl Request {
    pub(crate) fn parse(id: &Identity, frame: Map<String, Value>) -> Option<Self> {
        let keys = [
            "type",
            "auth_id",
            "provider",
            "action",
            "method",
            "deadline_seconds",
            "executable",
        ];
        if !frame.keys().all(|key| keys.contains(&key.as_str())) {
            return None;
        }
        let method = match (id.action, frame.get("method")) {
            (Action::SignIn, Some(value)) => Some(match value.as_str()? {
                "browser" => Method::Browser,
                "device" => Method::Device,
                "terminal" => Method::Terminal,
                _ => return None,
            }),
            (Action::SignIn, None) | (_, Some(_)) => return None,
            (_, None) => None,
        };
        Some(Self {
            seconds: protocol::deadline(&frame).ok()?,
            executable: protocol::executable(frame.get("executable")).ok()?,
            method,
        })
    }
}

/// Sensitive progress has one encoder and no debug or generic serialization.
pub(crate) enum Progress {
    Started,
    Browser(String),
    Device(String, String),
    Terminal,
}

pub(crate) struct Event<'a> {
    identity: &'a Identity,
    writer: &'a Writer,
    stop: &'a Stop,
}

impl Event<'_> {
    fn emit(&self, progress: Progress, deadline: Instant) -> Result<()> {
        if self.writer.auth_event(
            self.identity.envelope(),
            progress,
            self.stop.clone(),
            deadline,
        ) {
            return Ok(());
        }
        crate::process::check_deadline(deadline)?;
        if self.stop.is_set() {
            return Err(interruption(self.stop).into());
        }
        Err(Failure::new(
            "auth_flow_failed",
            "The sign-in challenge could not be delivered.",
        )
        .into())
    }
}

impl Progress {
    pub(crate) fn encode(self, mut envelope: Value, sequence: u64) -> Value {
        let (kind, data) = match self {
            Self::Terminal => ("terminal_started", json!({})),
            Self::Started => ("started", json!({})),
            Self::Browser(url) => ("browser_challenge", json!({"url":url})),
            Self::Device(url, code) => ("device_challenge", json!({"url":url, "code":code})),
        };
        envelope["type"] = json!("auth_event");
        envelope["kind"] = json!(kind);
        envelope["data"] = data;
        envelope["sequence"] = json!(sequence);
        envelope
    }

    pub(crate) fn timeout_failure(&self) -> Failure {
        auth_timeout(matches!(self, Self::Device(..)))
    }

    pub(crate) fn is_challenge(&self) -> bool {
        !matches!(self, Self::Started)
    }
}

#[derive(Default)]
struct Snapshot {
    status: Status,
    plan: Option<&'static str>,
}

#[derive(Default, Debug, PartialEq, Eq)]
enum Status {
    Out,
    Eligible,
    Ineligible,
    #[default]
    Unknown,
}

impl Status {
    fn name(&self) -> &'static str {
        match self {
            Self::Out => "signed_out",
            Self::Eligible => "signed_in_eligible",
            Self::Ineligible => "signed_in_ineligible",
            Self::Unknown => "unknown",
        }
    }
}

pub(crate) fn interruption(stop: &Stop) -> Failure {
    match stop.reason() {
        Some(StopReason::Invalid) => Failure::invalid_frame(),
        _ => Failure::cancelled(),
    }
}

fn auth_timeout(device: bool) -> Failure {
    if device {
        return Failure::new(
            "timeout",
            "The authentication operation exceeded its deadline. If the verification page reported an error, check that device code authorization is enabled in ChatGPT Settings > Security.",
        );
    }
    Failure::timeout()
}

pub(crate) async fn run(
    id: Identity,
    request: Option<Request>,
    writer: &Writer,
    stop: &Stop,
    start: Instant,
) {
    let events = Event {
        identity: &id,
        writer,
        stop,
    };
    let mut snapshot = Snapshot::default();
    let mut cancellation = None;
    let device = id.provider == Provider::Codex
        && request
            .as_ref()
            .is_some_and(|request| request.method == Some(Method::Device));
    let result = match request {
        Some(request) => {
            let deadline = operation::deadline_after(request.seconds, start);
            match id.provider {
                Provider::Codex => {
                    codex::execute(
                        &id,
                        request,
                        &events,
                        deadline,
                        &mut snapshot,
                        &mut cancellation,
                    )
                    .await
                }
                Provider::Claude => {
                    claude::execute(&id, request, &events, deadline, &mut snapshot).await
                }
            }
        }
        None => Err(Failure::invalid_frame().into()),
    };
    let error = match (result, stop.reason()) {
        (_, Some(StopReason::Invalid)) => Some(interruption(stop)),
        (Err(error), _) => Some(error.into_failure()),
        (Ok(()), Some(_)) => Some(interruption(stop)),
        (Ok(()), None) => None,
    };
    let mut result = id.envelope();
    result["status"] = json!(snapshot.status.name());
    result["plan"] = json!(snapshot.plan);
    result["cancellation"] = json!(cancellation);
    let error = error.map(|error| {
        if device && error.code == "timeout" {
            auth_timeout(true)
        } else {
            error
        }
    });
    set_outcome(&mut result, error);
    writer.finish_auth(result);
}

pub(crate) fn set_outcome(result: &mut Value, error: Option<Failure>) {
    result["outcome"] = json!(match error.as_ref().map(|error| error.code) {
        None => "succeeded",
        Some("cancelled") => "cancelled",
        Some("timeout") => "timed_out",
        _ => "failed",
    });
    result["error"] = error.map_or(Value::Null, |error| error.to_json());
}

mod claude;
mod codex;

pub(crate) async fn inventory(
    info: &mut operation::ProviderInfo,
    executable: Option<&[String]>,
    stop: &Stop,
    deadline: Instant,
) {
    match info.provider {
        Provider::Codex => codex::inventory(info, executable, stop, deadline).await,
        Provider::Claude => claude::inventory(info, executable, stop, deadline).await,
    }
}
