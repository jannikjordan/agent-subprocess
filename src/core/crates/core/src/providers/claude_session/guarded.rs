//! A Claude run whose prompt waits in the process that then answers it. With a
//! proof, the CLI first shows that everything is closed. With a usage guard,
//! it reports its sign-in and its usage, and the prompt follows only when both
//! match Claude's own record and the readings pass the guard.
//!
//! The usage reply carries no time. The time comes from `cachedUsageUtilization`
//! in `.claude.json`, an undocumented record. If it disappears or changes, the
//! readings are unavailable. Nothing read here reaches events, errors or logs.

use super::codec;
use super::images::{line, user};
use super::proof::Proof;
use crate::providers::decode::starts_background_work;
use crate::account::auth::Window;
use crate::account::auth::guard::{claude_readings, probe_failed, strict_record};
use crate::account::auth::unverified;
use crate::base::failure::Failure;
use crate::system::process::{InputGate, MAX_RECORD, Prepared, Reply, Stop, bounded_fs, check_deadline};
use crate::rules::usage_headroom::{Clock, Guard, Route, Sample, Snapshot};
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::{Duration, UNIX_EPOCH};
use tokio::time::Instant;

mod account;
mod compact;
mod held;
mod policy;
mod released;

use account::{Login, State};
pub(crate) use compact::Verdict;
pub(crate) use policy::Policy;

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

const HELD: u8 = 0;
const RELEASED: u8 = 1;
const EXPIRED: u8 = 2;

/// What decides the release besides the proof.
pub(crate) enum Hold {
    /// The usage guard.
    Usage(Box<Policy>),
    /// No usage guard: only what the run checks at every write.
    Gate(InputGate),
    /// No prompt at all: the input is closed after the proof.
    Nothing,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Initialize,
    Settings,
    Servers,
    Usage,
    Admission,
    Attested,
    Finished,
}

pub(crate) struct GuardedTurn {
    /// None once the gate was taken for the release.
    hold: Option<Hold>,
    proof: Option<Proof>,
    /// Set where the prompt is the command of `compact()`.
    compaction: Option<Verdict>,
    prompt: Vec<u8>,
    prompt_id: String,
    stage: Stage,
    login: Option<Login>,
    sent: Option<Clock>,
    /// Held until the admission or the wait limit decides, whichever is first.
    phase: Arc<AtomicU8>,
    verified: Arc<AtomicBool>,
    delivered: Arc<AtomicBool>,
    /// Whether the open request of a proof was written completely.
    asked: Arc<AtomicBool>,
}

impl GuardedTurn {
    pub(crate) fn new(hold: Hold, proof: Option<Proof>, prompt: &str) -> Self {
        let id = crate::providers::session_events::PromptIds::default().next();
        // Without a proof no request has to be tracked.
        let asked = Arc::new(AtomicBool::new(proof.is_none()));
        Self {
            hold: Some(hold),
            proof,
            compaction: None,
            prompt: line(&user(&id, true, &json!([{"type":"text","text":prompt}]))),
            prompt_id: id,
            stage: Stage::Initialize,
            login: None,
            sent: None,
            phase: Arc::new(AtomicU8::new(HELD)),
            verified: Arc::default(),
            delivered: Arc::default(),
            asked,
        }
    }

    /// Watch for the compaction of the resumed `session`.
    pub(crate) fn compacting(mut self, session: &str) -> Self {
        // The CLI runs a command only from plain text; as a content block the
        // same words go to the model, which is why an ordinary prompt is one.
        let command = crate::rules::compact::COMMAND.to_owned();
        self.prompt = line(&super::codec::user(command, Some(session), &self.prompt_id));
        self.compaction = Some(Verdict::new(session));
        self
    }

    pub(crate) fn compaction(&self) -> Option<&Verdict> {
        self.compaction.as_ref()
    }

    pub(crate) fn start() -> Vec<u8> {
        line(&super::codec::control("initialize", "initialize"))
    }

    /// The flag to set once the opening request is written completely.
    pub(crate) fn opening(&self) -> Option<Arc<AtomicBool>> {
        self.proof.is_some().then(|| Arc::clone(&self.asked))
    }

    /// The CLI has the whole prompt.
    pub(crate) fn released(&self) -> bool {
        self.delivered.load(Ordering::Acquire)
    }

    /// Claude's statements and its record named one subscription account, or
    /// its statement named the API key.
    pub(crate) fn verified(&self) -> bool {
        self.verified.load(Ordering::Acquire)
    }

    pub(crate) fn guards_usage(&self) -> bool {
        matches!(self.hold, Some(Hold::Usage(_)))
    }

    pub(crate) fn expired(&self) -> bool {
        self.phase.load(Ordering::Acquire) == EXPIRED
    }

    /// Give up on a prompt that is still held. Returns whether it was. A proven
    /// release can be taken back until the last byte is handed over.
    pub(crate) fn expire(&self) -> bool {
        if self.proof.is_some() {
            return !self.released() && self.phase.swap(EXPIRED, Ordering::AcqRel) != EXPIRED;
        }
        self.phase.compare_exchange(HELD, EXPIRED, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    /// Handle one record. `on_delivery` runs once the whole prompt is sent.
    pub(crate) fn record(
        &mut self,
        record: &[u8],
        on_delivery: impl FnOnce() + Send + 'static,
        provider_record: impl FnOnce(&[u8]) -> Result<Reply, Failure>,
    ) -> Result<Reply, Failure> {
        if self.delivered.load(Ordering::Acquire) {
            return self.released_record(record, provider_record);
        }
        let reply = self.held_record(record, on_delivery);
        if reply.is_err() && self.proof.is_some() {
            self.phase.store(EXPIRED, Ordering::Release);
        }
        reply
    }
}

/// A record that says the session is no longer the one that was asked for.
fn changes_the_session(message: &Value) -> bool {
    message["type"] == "system"
        && (message.get("permissionMode").is_some_and(|mode| mode != "dontAsk")
            || message.as_object().is_some_and(starts_background_work))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::auth::LimitKind;

    const RESET: &str = "2030-01-01T00:00:00Z";

    fn state() -> Value {
        json!({
            "oauthAccount":{"accountUuid":"synthetic-account","organizationUuid":"synthetic-organization",
                "emailAddress":"user@example.test","organizationName":"Synthetic",
                "profileFetchedAt":1_700_000_000_000_u64},
            "cachedUsageUtilization":{"accountUuid":"synthetic-account","fetchedAtMs":1_800_000_000_000_u64,
                "utilization":{"seven_day":{"utilization":5,"resets_at":RESET}}},
        })
    }

    fn login() -> Login {
        Login {
            email: "user@example.test".into(),
            organization: "Synthetic".into(),
            organization_id: "synthetic-organization".into(),
        }
    }

    fn parse(value: Value) -> State {
        serde_json::from_value(value).unwrap()
    }

    fn weekly(used_percent: f64) -> Vec<Window> {
        vec![Window { kind: LimitKind::Weekly, used_percent, resets_at: Some(
            crate::base::time::from_iso(&json!(RESET)).unwrap()) }]
    }

    #[test]
    fn the_record_must_name_the_reported_account_and_organization() {
        assert!(parse(state()).names(&login()));
        for (field, value) in [
            ("accountUuid", Value::Null),
            ("organizationUuid", json!("")),
            ("organizationUuid", json!("other-organization")),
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
        for profile in [json!(1_800_000_000_001_u64), Value::Null] {
            let mut state = state();
            state["oauthAccount"]["profileFetchedAt"] = profile;
            assert!(parse(state).fetched(&weekly(5.0)).is_none());
        }
        assert!(State::default().fetched(&[]).is_none());
    }

    #[test]
    fn the_sign_in_must_be_a_complete_first_party_subscription() {
        let ready = json!({"account":{"email":"user@example.test","organization":"Synthetic",
            "subscriptionType":"max","apiProvider":"firstParty"},
            "stored_login_organization_uuid":"synthetic-organization"});
        assert!(Login::read(&ready).is_some());
        let mut unnamed = ready.clone();
        unnamed["stored_login_organization_uuid"] = Value::Null;
        assert!(Login::read(&unnamed).is_none());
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

    #[test]
    fn an_oversized_state_file_is_not_parsed() {
        let root = crate::system::platform::TemporaryDirectory::for_test();
        let path = root.path().join("state.json");
        std::fs::write(&path, state().to_string()).unwrap();
        assert!(State::load(&path).names(&login()));
        // Trailing blanks keep the document valid.
        let mut bytes = state().to_string().into_bytes();
        bytes.resize(usize::try_from(MAX_STATE_BYTES).unwrap() + 1, b' ');
        std::fs::write(&path, bytes).unwrap();
        assert!(!State::load(&path).names(&login()));
    }
}
