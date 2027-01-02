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

    /// The way behind a feature name of the status table.
    pub(crate) fn of_feature(name: &str) -> Option<Self> {
        [Self::Browser, Self::Device, Self::Gui, Self::Terminal, Self::Code]
            .into_iter()
            .find(|method| method.feature() == name)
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
mod events;
pub(crate) use events::{Event, Progress};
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
pub(crate) struct Detection {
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
pub(crate) async fn select<'a, T>(
    provider: Provider,
    executable: Option<&[String]>,
    cwd: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
    (detected, local_only, feature): (&mut Detection, LocalOnly, &str),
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
        operation::discovery_candidates(provider, platform)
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
            let (version, failure) = installation.auth_version(minimum(provider), feature).await?;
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
            Err(error) if stop.is_set() || executable.is_some() || account_wide(&error) => {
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

/// A refusal that ends the search and is what the app is told.
fn account_wide(error: &Error) -> bool {
    matches!(error, Error::Fail(failure) if failure.is_account_wide())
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

    /// An earlier CLI that does not qualify must not hide why no other one can.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refusal_of_the_account_ends_the_search_and_is_the_answer() {
        use std::os::unix::fs::PermissionsExt;
        use crate::system::process;
        process::start_test_spawner();
        let root = crate::system::platform::TemporaryDirectory::new().unwrap();
        // Too old, and it puts the file there before the next CLI is asked.
        let script = root.path().join("script");
        std::fs::write(&script, "#!/bin/sh\necho 'codex-cli 0.1.0'\n: > \"$CODEX_HOME/.env\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let old = root.path().join("old");
        process::copy_program(&script, &old);
        let candidates = vec![old.clone(), old];
        let mut environment = crate::providers::child_environment();
        environment.push(("CODEX_HOME".into(), root.path().into()));
        let (_handle, stop) = process::stop_channel();
        let mut detected = Detection::default();
        let local_only = LocalOnly::On(crate::system::policy::Source::Client);
        let search = select(
            Provider::Codex,
            None,
            root.path(),
            &stop,
            Instant::now() + Duration::from_secs(8),
            (&mut detected, local_only, "host authentication"),
            async |_, _| Ok(()),
        );
        let search = operation::TEST_DISCOVERY_CANDIDATES.scope(candidates, search);
        let error = process::CHILD_ENVIRONMENT.scope(environment, search).await.unwrap_err().into_failure();
        assert_eq!(error.code, "local_only_refused", "{error:?}");
        assert!(error.message.contains("`.env`"), "{error:?}");
    }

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
