//! Dedicated host authentication operations for the installed provider.
use crate::install::compat::{HelpCache, Installation};
use crate::base::failure::{Error, Failure, Result};
use crate::rules::run_rules::table;
use crate::run::operation;
use crate::system::policy::LocalOnly;
use crate::system::process::{Stop, StopReason};
use crate::wire::protocol::{self, Writer};
use crate::providers::Provider;
use serde_json::{Map, Value, json};
use std::path::Path;
use tokio::time::{Duration, Instant};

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
pub(crate) enum Method {
    Browser,
    Device,
    Gui,
    Terminal,
    Code,
}

impl Method {
    fn name(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::Device => "device",
            Self::Gui => "gui",
            Self::Terminal => "terminal",
            Self::Code => "code",
        }
    }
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
    /// Sent with a status by an SDK that knows the sign-in details, else absent.
    include_identity: Option<bool>,
}

impl Method {
    /// The way a provider signs in by a code.
    pub(crate) fn by_code(provider: Provider) -> Self {
        match provider {
            Provider::Claude => Self::Code,
            Provider::Codex => Self::Device,
        }
    }

    /// The feature name of this way in the status table.
    pub(crate) fn feature(self) -> &'static str {
        match self {
            Self::Browser => "browser_sign_in",
            Self::Device => "device_sign_in",
            Self::Gui => "gui_sign_in",
            Self::Terminal => "terminal_sign_in",
            Self::Code => "code_sign_in",
        }
    }
}

impl Request {
    fn asks_identity(&self) -> bool {
        self.include_identity == Some(true)
    }

    /// Whether this sign-in shows a prompt that takes codes.
    pub(crate) fn reads_codes(&self, id: &Identity) -> bool {
        id.provider == Provider::Claude && self.method == Some(Method::Code)
    }

    pub(crate) fn parse(id: &Identity, frame: Map<String, Value>) -> Option<Self> {
        let keys = [
            "type",
            "auth_id",
            "provider",
            "action",
            "method",
            "deadline_seconds",
            "executable",
            "local_only", "require_local_only", // read by the stdin reader
            "include_identity",
        ];
        if !frame.keys().all(|key| keys.contains(&key.as_str())) {
            return None;
        }
        let method = match (id.action, frame.get("method")) {
            (Action::SignIn, Some(value)) => Some(match value.as_str()? {
                "browser" => Method::Browser,
                "device" => Method::Device,
                "gui" => Method::Gui,
                "terminal" => Method::Terminal,
                "code" => Method::Code,
                _ => return None,
            }),
            (Action::SignIn, None) | (_, Some(_)) => return None,
            (_, None) => None,
        };
        let include_identity = match (id.action, frame.get("include_identity")) {
            (_, None) => None,
            (Action::Status, Some(value)) => Some(value.as_bool()?),
            (_, Some(_)) => return None,
        };
        Some(Self {
            include_identity,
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
    Gui,
    Code(String),
    /// What became of a submitted code: the sentence of a refusal, if any.
    CodeAnswer(Option<&'static str>),
}

pub(crate) struct Event<'a> {
    identity: &'a Identity,
    writer: &'a Writer,
    stop: &'a Stop,
    method: Option<Method>,
    /// The SDK takes the sign-in details; an older one refuses unknown members.
    takes_details: bool,
    /// The app has been told that the CLI started its GUI sign-in.
    gui_started: std::sync::atomic::AtomicBool,
    finished: std::sync::atomic::AtomicBool,
}

impl Event<'_> {
    fn finish(&self, snapshot: Snapshot, cancellation: Option<&str>, error: Option<Failure>) {
        if self
            .finished
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let mut result = self.identity.envelope();
        result["status"] = json!(snapshot.status.name());
        result["plan"] = json!(snapshot.plan);
        result["cancellation"] = json!(cancellation);
        // Only a status that succeeded tells more than the plan.
        if self.takes_details && error.is_none() {
            let details = snapshot.details;
            if let Some(ends_at) = details.ends_at {
                result["sign_in_ends_at"] = json!(ends_at);
            }
            if let Some(email) = details.email {
                result["account_email"] = json!(email);
            }
        }
        let route = public::Route {
            provider: self.identity.provider,
            action: self.identity.action,
            method: self.method,
            gui_started: self.gui_started.load(std::sync::atomic::Ordering::Relaxed),
        };
        let error = error.map(|error| public::failure(&route, &snapshot.status, error));
        set_outcome(&mut result, error);
        self.writer.finish_auth(result);
    }

    fn emit(&self, progress: Progress, deadline: Instant) -> Result<()> {
        let gui = matches!(progress, Progress::Gui);
        if self.writer.auth_event(
            self.identity.envelope(),
            progress,
            self.stop.clone(),
            deadline,
        ) {
            if gui {
                self.gui_started
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            return Ok(());
        }
        crate::system::process::check_deadline(deadline)?;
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
            Self::Gui => ("gui_started", json!({})),
            Self::Started => ("started", json!({})),
            Self::Browser(url) => ("browser_challenge", json!({"url":url})),
            Self::Device(url, code) => ("device_challenge", json!({"url":url, "code":code})),
            Self::Code(url) => ("code_challenge", json!({"url":url})),
            Self::CodeAnswer(refusal) => (
                "code_answer",
                json!({"error_code":refusal.map(|_| "invalid_request"), "message":refusal}),
            ),
        };
        envelope["type"] = json!("auth_event");
        envelope["kind"] = json!(kind);
        envelope["data"] = data;
        envelope["sequence"] = json!(sequence);
        envelope
    }

    pub(crate) fn timeout_failure(&self) -> Failure {
        public::timeout(matches!(self, Self::Device(..)))
    }

    pub(crate) fn is_challenge(&self) -> bool {
        !matches!(self, Self::Started | Self::Gui | Self::CodeAnswer(_))
    }
}

#[derive(Default)]
struct Snapshot {
    status: Status,
    auth_source: Option<crate::account::auth::AuthSource>,
    plan: Option<&'static str>,
    details: crate::account::auth::SignInDetails,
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

    /// The provider inventory's name, which does not say "signed in" for both.
    fn inventory_name(&self) -> &'static str {
        match self {
            Self::Eligible => "signed_in",
            Self::Ineligible => "subscription_required",
            Self::Out | Self::Unknown => self.name(),
        }
    }
}

/// Create a private default store when nothing is at its path. Each provider
/// decides when to call it and maps the error to its own text.
fn create_missing_home(home: &Path) -> std::io::Result<()> {
    let absent = std::fs::symlink_metadata(home)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    if absent {
        crate::system::platform::create_private_directory(home).or_else(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                Ok(())
            } else {
                Err(error)
            }
        })?;
    }
    Ok(())
}

pub(crate) fn interruption(stop: &Stop) -> Failure {
    match stop.reason() {
        Some(StopReason::Invalid) => Failure::invalid_frame(),
        _ => Failure::cancelled(),
    }
}

pub(crate) async fn run(
    id: Identity,
    request: Option<Request>,
    writer: &Writer,
    stop: &Stop,
    start: Instant,
    codes: Codes,
    local_only: LocalOnly,
) {
    let events = Event {
        identity: &id,
        writer,
        stop,
        method: request.as_ref().and_then(|request| request.method),
        takes_details: request.as_ref().is_some_and(|request| request.include_identity.is_some()),
        gui_started: std::sync::atomic::AtomicBool::new(false),
        finished: std::sync::atomic::AtomicBool::new(false),
    };
    let mut snapshot = Snapshot::default();
    let mut cancellation = None;
    let gui = id.provider == Provider::Claude
        && request
            .as_ref()
            .is_some_and(|request| request.method == Some(Method::Gui));
    let takes_codes = request.as_ref().is_some_and(|request| request.reads_codes(&id));
    let deadline = request
        .as_ref()
        .map(|request| operation::deadline_after(request.seconds, start));
    let result = match request {
        Some(request) => {
            let deadline = deadline.expect("parsed requests have a deadline");
            match id.provider {
                Provider::Codex => {
                    codex::execute(
                        &id,
                        request,
                        &events,
                        deadline,
                        &mut snapshot,
                        (&mut cancellation, local_only),
                    )
                    .await
                }
                Provider::Claude => {
                    let given = (&codes, local_only);
                    claude::execute(&id, request, &events, deadline, &mut snapshot, given).await
                }
            }
        }
        None => Err(Failure::invalid_frame().into()),
    };
    let error = finish_error(
        result,
        gui,
        takes_codes,
        stop.reason(),
        deadline.is_some_and(|end| Instant::now() >= end),
    );
    let error = error.map(|error| if gui { error } else { legacy_failure(error) });
    events.finish(snapshot, cancellation, error);
}

fn finish_error(
    result: Result<()>,
    gui: bool,
    takes_codes: bool,
    reason: Option<StopReason>,
    expired: bool,
) -> Option<Failure> {
    match (result, reason) {
        (Err(error), _) if (gui || takes_codes) && error.code() == Some("auth_cleanup_unsafe") => {
            Some(error.into_failure())
        }
        (_, Some(reason)) if gui => Some(match reason {
            StopReason::Invalid => Failure::invalid_frame(),
            _ => Failure::cancelled(),
        }),
        (_, None) if gui && expired => Some(Failure::timeout()),
        (_, Some(StopReason::Invalid)) => Some(Failure::invalid_frame()),
        (Err(error), _) => Some(error.into_failure()),
        (Ok(()), Some(_)) => Some(Failure::cancelled()),
        (Ok(()), None) => None,
    }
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

mod address;
mod admitted;
mod claude;
mod codex;
pub(crate) mod public;

mod codes;
pub(crate) use codes::Codes;

/// The reasons of a failed CLI detection, then those only the GUI route has.
pub(crate) const DETECTION_REASONS: [&str; 4] =
    ["cli_missing", "cli_too_old", "auth_check_failed", "unsupported_setting"];
pub(crate) const GUI_REASONS: [&str; 3] =
    ["unqualified_platform", "desktop_unavailable", "unsupported_provider"];

/// The error code a sign-in request gets for the reason its GUI route is closed.
pub(crate) fn gui_failure_code(reason: &str) -> &str {
    match reason {
        "desktop_unavailable" => "auth_terminal_required",
        "unsupported_provider" => "unsupported_setting",
        other => other,
    }
}

pub(crate) fn minimum(provider: Provider) -> [u32; 3] {
    match provider {
        Provider::Claude => [2, 1, 351],
        Provider::Codex => [0, 178, 0],
    }
}

#[derive(Default)]
struct Detection {
    executable: Option<String>,
    version: Option<String>,
}

impl Detection {
    fn apply(self, info: &mut operation::ProviderInfo, error: Option<Error>) {
        info.error = error.map(Error::into_failure);
        info.executable = self.executable;
        info.version = self.version;
    }
}

/// Keep trying discovery candidates until one passes the version and operation probes.
/// Retain the first detected candidate's facts if every candidate fails.
async fn select<'a, T>(
    provider: Provider,
    executable: Option<&[String]>,
    cwd: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
    (detected, local_only): (&mut Detection, LocalOnly),
    mut qualify: impl AsyncFnMut(Installation<'a>, Instant) -> Result<T>,
) -> Result<T> {
    let platform = operation::check_platform()?;
    operation::check_executable(executable)?;
    let candidates = if let Some(argv) = executable {
        if argv.len() != 1 {
            return Err(Failure::unsupported(
                "Authentication requires an executable without argument prefixes.",
            )
            .into());
        }
        vec![Path::new(&argv[0]).to_path_buf()]
    } else {
        crate::install::discovery::host_candidates(provider, platform)
    };
    let mut first = None;
    for binary in candidates {
        crate::system::process::check_deadline(deadline)?;
        if stop.is_set() {
            return Err(interruption(stop).into());
        }
        let candidate_deadline = if executable.is_some() {
            deadline
        } else {
            deadline.min(Instant::now() + Duration::from_secs(5))
        };
        let mut facts = Detection::default();
        let result = async {
            let binary = crate::system::platform::resolve(&binary)?;
            facts.executable = Some(binary.to_string_lossy().into_owned());
            if platform == crate::system::platform::Platform::Win32
                && !binary
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            {
                return Err(Failure::native_launcher_required().into());
            }
            let installation = Installation::new(
                provider,
                vec![binary.into_os_string()],
                cwd,
                stop,
                candidate_deadline,
                HelpCache::default(),
            )
            .local_only(local_only);
            let (version, failure) = installation.auth_version(minimum(provider)).await?;
            facts.version = version;
            if let Some(failure) = failure {
                return Err(failure.into());
            }
            qualify(installation, candidate_deadline).await
        }
        .await;
        // A resolved launcher can still yield NotFound when its interpreter is missing.
        let result = result.map_err(|error| {
            if facts.executable.is_some()
                && matches!(&error, Error::Os(os) if os.kind() == std::io::ErrorKind::NotFound)
            {
                return Failure::new("provider_error", "The detected CLI could not be started.")
                    .into();
            }
            error
        });
        match result {
            Ok(value) => {
                *detected = facts;
                return Ok(value);
            }
            Err(error) if stop.is_set() || executable.is_some() => {
                *detected = facts;
                return Err(error);
            }
            Err(Error::Os(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                if first.is_none() {
                    *detected = facts;
                    first = Some(error);
                }
            }
        }
        // Never start another candidate while the preceding probe may still be alive.
        crate::system::process::settle_orphans(deadline).await?;
    }
    Err(first.unwrap_or_else(|| {
        Failure::cli_missing()
        .into()
    }))
}

/// The sign-in routes that rest on the CLI probe; the others refuse on their own.
pub(crate) fn probe_routes(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::Codex => &["auth_status", "sign_out", "device_sign_in"],
        Provider::Claude => &["auth_status", "sign_out", "terminal_sign_in", "code_sign_in"],
    }
}

pub(crate) fn inventory_facts(info: &operation::ProviderInfo) -> Value {
    let [a, b, c] = minimum(info.provider);
    let code = info.error.as_ref().map(|error| error.code);
    let reason = match code {
        None => None,
        Some(code) => Some(
            DETECTION_REASONS.into_iter().find(|reason| *reason == code).unwrap_or("auth_check_failed"),
        ),
    };
    json!({"auth": {
        "reason": reason,
        "minimum_version": format!("{a}.{b}.{c}"),
    }, "gui_sign_in": {"reason": info.gui_sign_in_reason}})
}

pub(crate) fn legacy_failure(error: Failure) -> Failure {
    if matches!(error.code, "cli_too_old" | "auth_check_failed") {
        Failure::unsupported(error.message)
    } else {
        error
    }
}

pub(crate) async fn inventory(
    sign_in: bool,
    gui_facts: bool,
    info: &mut operation::ProviderInfo,
    executable: Option<&[String]>,
    local_only: LocalOnly,
    stop: &Stop,
    deadline: Instant,
) {
    match info.provider {
        Provider::Codex => codex::inventory(info, (executable, local_only), stop, deadline).await,
        Provider::Claude => claude::inventory(sign_in, gui_facts, info, (executable, local_only), stop, deadline).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_status_takes_include_identity() {
        for (action, value, expected) in [
            ("status", None, Some(None)),
            ("status", Some(json!(false)), Some(Some(false))),
            ("status", Some(json!(true)), Some(Some(true))),
            ("status", Some(json!("true")), None),
            ("status", Some(json!(null)), None),
            ("sign_out", Some(json!(true)), None),
            ("sign_in", Some(json!(false)), None),
        ] {
            let mut frame = json!({
                "type": "auth", "auth_id": "a", "provider": "claude", "action": action,
                "deadline_seconds": 10,
            });
            if action == "sign_in" {
                frame["method"] = json!("gui");
            }
            if let Some(value) = value {
                frame["include_identity"] = value;
            }
            let frame = frame.as_object().unwrap().clone();
            let id = Identity::parse(frame.clone()).unwrap();
            let parsed = Request::parse(&id, frame).map(|request| request.include_identity);
            assert_eq!(parsed, expected, "{action}");
        }
    }

    #[test]
    fn gui_auth_cleanup_protocol_and_cancel_win_in_order() {
        for (error, stop, expired, expected) in [
            (
                "auth_cleanup_unsafe",
                Some(StopReason::Invalid),
                true,
                "auth_cleanup_unsafe",
            ),
            (
                "auth_cleanup_unsafe",
                Some(StopReason::Cancel),
                true,
                "auth_cleanup_unsafe",
            ),
            (
                "auth_flow_failed",
                Some(StopReason::Invalid),
                true,
                "invalid_request",
            ),
            (
                "auth_flow_failed",
                Some(StopReason::Cancel),
                true,
                "cancelled",
            ),
            (
                "auth_check_failed",
                Some(StopReason::Eof),
                false,
                "cancelled",
            ),
            ("subscription_required", None, true, "timeout"),
            ("cli_too_old", None, false, "cli_too_old"),
        ] {
            let failure = finish_error(
                Err(Failure::new(error, "synthetic").into()),
                true,
                false,
                stop,
                expired,
            );
            assert_eq!(failure.unwrap().code, expected);
        }
        assert!(finish_error(Ok(()), true, false, None, false).is_none());
    }

    #[test]
    fn unsafe_cleanup_wins_on_the_code_route_and_not_on_the_terminal_route() {
        for (takes_codes, expected) in [(true, "auth_cleanup_unsafe"), (false, "invalid_request")] {
            let result = Err(Failure::new("auth_cleanup_unsafe", "synthetic").into());
            let stop = Some(StopReason::Invalid);
            let failure = finish_error(result, false, takes_codes, stop, true);
            assert_eq!(failure.unwrap().code, expected);
        }
    }

    #[test]
    fn auth_inventory_facts_require_an_explicit_auth_opt_in() {
        for (fields, expected) in [
            (r#","operation":"auth""#, Some(false)),
            (
                r#","operation":"auth","operation_facts_v1":true"#,
                Some(true),
            ),
            (r#","operation":"run","operation_facts_v1":true"#, None),
            (r#","operation":"auth","operation_facts_v1":"true""#, None),
        ] {
            let frame = format!(
                r#"{{"type":"list_providers","include_usage":false,"deadline_seconds":1{fields}}}"#
            );
            let actual = match protocol::parse_frame(frame.as_bytes(), true) {
                protocol::Inbound::Inventory(request) => Some(request.operation_facts_v1),
                protocol::Inbound::InvalidInventory => None,
                frame => panic!("unexpected inventory frame: {frame:?}"),
            };
            assert_eq!(actual, expected);
        }
    }
}
