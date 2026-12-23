//! Quota admission for a Claude run in the process that then answers it. The
//! CLI reports its sign-in and its usage first, and the prompt follows only
//! when both match Claude's own record and the readings pass the guard.
//!
//! The usage reply carries no time. The time comes from `cachedUsageUtilization`
//! in `.claude.json`, an undocumented record. If it disappears or changes, the
//! readings are unavailable. Nothing read here reaches events, errors or logs.

use super::images::{line, user};
use crate::auth::Window;
use crate::auth::guard::{claude_readings, probe_failed, strict_record};
use crate::auth::unverified;
use crate::failure::Failure;
use crate::process::{InputGate, MAX_RECORD, Prepared, Reply, Stop, bounded_fs, check_deadline};
use crate::usage_headroom::{Clock, Guard, Route, Sample, Snapshot};
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::{Duration, UNIX_EPOCH};
use tokio::time::Instant;

/// Claude writes the record after it sent the reply, usually within 0.1 s.
const RECORD_WAIT: Duration = Duration::from_secs(1);
#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_RECORD_WAIT: Duration; }
const RECORD_POLL: Duration = Duration::from_millis(20);
const MAX_STATE_BYTES: u64 = 64 * 1_048_576;

const REDUCED_TRAFFIC: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
/// What `REDUCED_TRAFFIC` stands for, without the usage request it also stops.
/// https://code.claude.com/docs/en/env-vars
const OPT_OUTS: [&str; 4] = [
    "DISABLE_TELEMETRY",
    "DISABLE_ERROR_REPORTING",
    "DISABLE_AUTOUPDATER",
    "DISABLE_FEEDBACK_COMMAND",
];

/// The environment that lets the CLI refresh its usage.
pub(crate) fn environment(mut env: Vec<(OsString, OsString)>) -> Vec<(OsString, OsString)> {
    env.retain(|(key, _)| !key.eq_ignore_ascii_case(REDUCED_TRAFFIC));
    env.extend(OPT_OUTS.map(|name| (name.into(), "1".into())));
    env
}

/// The sign-in that the running CLI reports.
#[derive(Clone)]
struct Login {
    email: String,
    organization: String,
}

impl Login {
    fn read(ready: &Value) -> Option<Self> {
        let account = &ready["account"];
        let text = |name: &str| {
            account[name].as_str().filter(|text| !text.is_empty()).map(str::to_owned)
        };
        text("subscriptionType")?;
        (account["apiProvider"] == "firstParty")
            .then_some(Self { email: text("email")?, organization: text("organization")? })
    }
}

/// The only fields read from Claude's state file.
#[derive(Default, Deserialize)]
struct State {
    #[serde(default, rename = "oauthAccount")]
    account: Value,
    #[serde(default, rename = "cachedUsageUtilization")]
    usage: Value,
}

impl State {
    fn load(path: &std::path::Path) -> Self {
        let small = std::fs::metadata(path)
            .is_ok_and(|entry| entry.is_file() && entry.len() <= MAX_STATE_BYTES);
        // Claude can be replacing the file. The caller reads it again.
        small
            .then(|| std::fs::read(path).ok())
            .flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn names(&self, login: &Login) -> bool {
        let present = |name: &str| self.account[name].as_str().is_some_and(|id| !id.is_empty());
        present("accountUuid")
            && present("organizationUuid")
            && self.account["emailAddress"] == login.email
            && self.account["organizationName"] == login.organization
    }

    /// When Claude fetched exactly these windows for this account.
    fn fetched(&self, reported: &[Window]) -> Option<Sample> {
        if self.usage["accountUuid"] != self.account["accountUuid"] {
            return None;
        }
        let recorded = claude_readings(&json!({
            "rate_limits_available": true, "rate_limits": self.usage["utilization"],
        })).ok()?;
        let fetched = Duration::from_millis(self.usage["fetchedAtMs"].as_u64()?);
        (recorded == reported).then_some(Sample::Recorded(UNIX_EPOCH.checked_add(fetched)?))
    }
}

/// What decides a guarded run, apart from the CLI's own statements.
#[derive(Clone)]
pub(crate) struct Policy {
    pub(crate) guard: Guard,
    pub(crate) route: Route,
    /// Claude's `.claude.json`.
    pub(crate) state: PathBuf,
    /// The admitted or refusing readings, for the result.
    pub(crate) readings: Arc<Mutex<Vec<Window>>>,
    pub(crate) stop: Stop,
    pub(crate) deadline: Instant,
}

impl Policy {
    async fn snapshot(
        &self,
        login: &Login,
        sent: Clock,
        reported: Vec<Window>,
        verified: &AtomicBool,
    ) -> crate::failure::Result<Snapshot> {
        let mut windows = self.route.qualified(&self.guard, reported.clone())?;
        windows.retain(|window| self.guard.threshold(window.kind).is_some());
        #[cfg(test)]
        let wait = TEST_RECORD_WAIT.try_with(|wait| *wait).unwrap_or(RECORD_WAIT);
        #[cfg(not(test))]
        let wait = RECORD_WAIT;
        let until = Instant::now() + wait;
        loop {
            let path = self.state.clone();
            let (state, now) = bounded_fs(
                "claude-usage-record",
                self.deadline,
                "Claude's usage record could not be read.",
                move || Ok((State::load(&path), Clock::now())),
            ).await?;
            let named = state.names(login);
            verified.store(named, Ordering::Release);
            let sample = state.fetched(&reported).filter(|_| named);
            let snapshot = Snapshot::new(sent, now, sample, windows.clone());
            let settled = windows.is_empty() || !snapshot.readings(&self.guard, now).is_empty();
            if named && settled || Instant::now() >= until {
                return if named { Ok(snapshot) } else { Err(unverified().into()) };
            }
            tokio::time::sleep(RECORD_POLL).await;
        }
    }

    fn admit(&self, snapshot: &Snapshot) -> Result<(), Failure> {
        if self.stop.is_set() {
            return Err(Failure::cancelled());
        }
        check_deadline(self.deadline)?;
        let mut readings = self.readings.lock().unwrap();
        *readings = snapshot.readings(&self.guard, Clock::now());
        self.guard.admit(&readings)
    }
}

const HELD: u8 = 0;
const RELEASED: u8 = 1;
const EXPIRED: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Initialize,
    Usage,
    Admission,
    Attested,
    Finished,
}

pub(crate) struct GuardedTurn {
    policy: Policy,
    prompt: Vec<u8>,
    stage: Stage,
    login: Option<Login>,
    sent: Option<Clock>,
    /// Held until the admission or the wait limit decides, whichever is first.
    phase: Arc<AtomicU8>,
    verified: Arc<AtomicBool>,
    delivered: Arc<AtomicBool>,
}

impl GuardedTurn {
    pub(crate) fn new(policy: Policy, prompt: &str) -> Self {
        let id = super::codec::PromptIds::default().next();
        Self {
            policy,
            prompt: line(&user(&id, true, &json!([{"type":"text","text":prompt}]))),
            stage: Stage::Initialize,
            login: None,
            sent: None,
            phase: Arc::new(AtomicU8::new(HELD)),
            verified: Arc::default(),
            delivered: Arc::default(),
        }
    }

    pub(crate) fn start() -> Vec<u8> {
        line(&super::codec::control("initialize", "initialize"))
    }

    pub(crate) fn released(&self) -> bool {
        self.phase.load(Ordering::Acquire) == RELEASED
    }

    /// Claude's statements and its record named one subscription account.
    pub(crate) fn verified(&self) -> bool {
        self.verified.load(Ordering::Acquire)
    }

    pub(crate) fn expired(&self) -> bool {
        self.phase.load(Ordering::Acquire) == EXPIRED
    }

    /// Give up on a prompt that is still held. Returns whether it was.
    pub(crate) fn expire(&self) -> bool {
        self.phase.compare_exchange(HELD, EXPIRED, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    /// Handle one record. `released` runs when the prompt is about to be sent.
    pub(crate) fn record(
        &mut self,
        record: &[u8],
        released: impl FnOnce() + Send + 'static,
        provider_record: impl FnOnce(&[u8]) -> Result<Reply, Failure>,
    ) -> Result<Reply, Failure> {
        if self.delivered.load(Ordering::Acquire) {
            return self.released_record(record, provider_record);
        }
        let message = strict_record(record, MAX_RECORD)?;
        if !super::codec::is_activity(&message) {
            return Ok(Reply::Nothing);
        }
        let reply = &message["response"];
        let result = &reply["response"];
        if message["type"] != "control_response" || reply["subtype"] != "success" || !result.is_object() {
            return Err(probe_failed());
        }
        match (self.stage, reply["request_id"].as_str()) {
            (Stage::Initialize, Some("initialize")) => {
                self.login = Some(Login::read(result).ok_or_else(unverified)?);
                self.sent = Some(Clock::now());
                self.stage = Stage::Usage;
                Ok(Reply::Send(line(&json!({
                    "type":"control_request", "request_id":"usage",
                    "request":{"subtype":"get_usage","skip_behaviors":true},
                }))))
            }
            (Stage::Usage, Some("usage")) => {
                let reported = claude_readings(result)?;
                self.stage = Stage::Admission;
                Ok(Reply::Prepare(self.release(reported, released)?, Arc::clone(&self.delivered)))
            }
            _ => Err(probe_failed()),
        }
    }

    fn release(
        &mut self,
        reported: Vec<Window>,
        released: impl FnOnce() + Send + 'static,
    ) -> Result<Prepared, Failure> {
        let (login, sent) = self.login.take().zip(self.sent).ok_or_else(probe_failed)?;
        let policy = self.policy.clone();
        let prompt = std::mem::take(&mut self.prompt);
        let (phase, verified) = (Arc::clone(&self.phase), Arc::clone(&self.verified));
        Ok(Box::pin(async move {
            let snapshot = policy.snapshot(&login, sent, reported, &verified).await?;
            policy.admit(&snapshot)?;
            phase.compare_exchange(HELD, RELEASED, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| probe_failed())?;
            released();
            let gate: InputGate = Box::new(move || policy.admit(&snapshot));
            Ok((prompt, gate))
        }))
    }

    fn released_record(
        &mut self,
        record: &[u8],
        provider_record: impl FnOnce(&[u8]) -> Result<Reply, Failure>,
    ) -> Result<Reply, Failure> {
        let message: Value = serde_json::from_slice(record)
            .map_err(|_| Failure::protocol("Claude returned an invalid record."))?;
        if !super::codec::is_activity(&message) {
            return if self.stage == Stage::Finished { Ok(Reply::Nothing) } else { provider_record(record) };
        }
        if self.stage == Stage::Finished || message["type"] == "control_response" {
            return Err(Failure::protocol("Claude continued after the guarded turn."));
        }
        // The prompt is already sent. This stops a run that uses an API key,
        // it does not prevent it.
        if message["type"] == "system" && message["subtype"] == "init" {
            if message["apiKeySource"] != "none" {
                return Err(unverified());
            }
            self.stage = Stage::Attested;
        }
        let answers = message["type"] == "assistant"
            || message["type"] == "result" && message["is_error"] == false;
        if answers && self.stage != Stage::Attested {
            return Err(unverified());
        }
        let reply = provider_record(record)?;
        if message["type"] != "result" {
            return Ok(reply);
        }
        self.stage = Stage::Finished;
        Ok(Reply::Close)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::LimitKind;

    const RESET: &str = "2030-01-01T00:00:00Z";

    fn state() -> Value {
        json!({
            "oauthAccount":{"accountUuid":"synthetic-account","organizationUuid":"synthetic-organization",
                "emailAddress":"user@example.test","organizationName":"Synthetic"},
            "cachedUsageUtilization":{"accountUuid":"synthetic-account","fetchedAtMs":1_800_000_000_000_u64,
                "utilization":{"seven_day":{"utilization":5,"resets_at":RESET}}},
        })
    }

    fn login() -> Login {
        Login { email: "user@example.test".into(), organization: "Synthetic".into() }
    }

    fn parse(value: Value) -> State {
        serde_json::from_value(value).unwrap()
    }

    fn weekly(used_percent: f64) -> Vec<Window> {
        vec![Window { kind: LimitKind::Weekly, used_percent, resets_at: Some(
            crate::time::from_iso(&json!(RESET)).unwrap()) }]
    }

    #[test]
    fn the_record_must_name_the_reported_account_and_organization() {
        assert!(parse(state()).names(&login()));
        for (field, value) in [
            ("accountUuid", Value::Null),
            ("organizationUuid", json!("")),
            ("emailAddress", json!("other@example.test")),
            ("organizationName", json!("Other")),
            ("organizationName", Value::Null),
        ] {
            let mut state = state();
            state["oauthAccount"][field] = value;
            assert!(!parse(state).names(&login()), "{field}");
        }
        assert!(!State::default().names(&login()));
    }

    #[test]
    fn only_a_matching_record_dates_the_readings() {
        assert!(matches!(parse(state()).fetched(&weekly(5.0)), Some(Sample::Recorded(at))
            if at == UNIX_EPOCH + Duration::from_secs(1_800_000_000)));
        assert!(parse(state()).fetched(&weekly(6.0)).is_none());
        for (field, value) in [
            ("accountUuid", json!("other-account")),
            ("fetchedAtMs", Value::Null),
            ("fetchedAtMs", json!("1800000000000")),
            ("utilization", Value::Null),
        ] {
            let mut state = state();
            state["cachedUsageUtilization"][field] = value;
            assert!(parse(state).fetched(&weekly(5.0)).is_none(), "{field}");
        }
        assert!(State::default().fetched(&[]).is_none());
    }

    #[test]
    fn the_sign_in_must_be_a_complete_first_party_subscription() {
        let ready = json!({"account":{"email":"user@example.test","organization":"Synthetic",
            "subscriptionType":"max","apiProvider":"firstParty"}});
        assert!(Login::read(&ready).is_some());
        for (field, value) in [
            ("apiProvider", json!("bedrock")), ("email", Value::Null),
            ("organization", json!("")), ("subscriptionType", Value::Null),
        ] {
            let mut ready = ready.clone();
            ready["account"][field] = value;
            assert!(Login::read(&ready).is_none(), "{field}");
        }
    }

    #[test]
    fn only_the_combined_traffic_switch_is_replaced() {
        let env = environment(vec![
            ("DO_NOT_TRACK".into(), "1".into()),
            (REDUCED_TRAFFIC.into(), "1".into()),
        ]);
        let names: Vec<_> = env.iter().map(|(key, _)| key.to_str().unwrap()).collect();
        assert_eq!(names, ["DO_NOT_TRACK", "DISABLE_TELEMETRY", "DISABLE_ERROR_REPORTING",
            "DISABLE_AUTOUPDATER", "DISABLE_FEEDBACK_COMMAND"]);
        assert!(env.iter().all(|(_, value)| value == "1"));
    }
}
