//! A Claude run whose prompt waits in the process that then answers it. With a
//! proof, the CLI first shows that everything is closed. With a usage guard,
//! it reports its sign-in and its usage, and the prompt follows only when both
//! match Claude's own record and the readings pass the guard.
//!
//! The usage reply carries no time. The time comes from `cachedUsageUtilization`
//! in `.claude.json`, an undocumented record. If it disappears or changes, the
//! readings are unavailable. Nothing read here reaches events, errors or logs.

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
    organization_id: String,
}

impl Login {
    fn read(ready: &Value) -> Option<Self> {
        let account = &ready["account"];
        let text = |name: &str| {
            account[name].as_str().filter(|text| !text.is_empty()).map(str::to_owned)
        };
        text("subscriptionType")?;
        (account["apiProvider"] == "firstParty")
            .then_some(Self {
                email: text("email")?,
                organization: text("organization")?,
                organization_id: ready["stored_login_organization_uuid"]
                    .as_str().filter(|id| !id.is_empty())?.to_owned(),
            })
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
        // Claude can be replacing the file. The caller reads it again.
        Self::read(path).unwrap_or_default()
    }

    fn read(path: &std::path::Path) -> Option<Self> {
        // A pipe or device would block the open.
        if !std::fs::metadata(path).ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path).ok()?.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    }

    fn names(&self, login: &Login) -> bool {
        let present = |name: &str| self.account[name].as_str().is_some_and(|id| !id.is_empty());
        present("accountUuid")
            && self.account["organizationUuid"] == login.organization_id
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
        let fetched = self.usage["fetchedAtMs"].as_u64()?;
        // The record names no organization. A reading from before Claude last
        // stored the profile can belong to the organization of an earlier login.
        if fetched < self.account["profileFetchedAt"].as_u64()? {
            return None;
        }
        let fetched = Duration::from_millis(fetched);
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
    ) -> crate::base::failure::Result<Snapshot> {
        let wanted = reported.iter().any(|window| {
            self.route.covers(window.kind) && self.guard.threshold(window.kind).is_some()
        });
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
            let snapshot = Snapshot::new(sent, now, sample, reported.clone(), &self.route);
            let settled = !wanted || !snapshot.readings(&self.guard, now).is_empty();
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
        snapshot.admit(&self.guard, &mut self.readings.lock().unwrap())
    }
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

    fn held_record(
        &mut self,
        record: &[u8],
        on_delivery: impl FnOnce() + Send + 'static,
    ) -> Result<Reply, Failure> {
        let message = strict_record(record, MAX_RECORD).map_err(|_| self.broken())?;
        if let Some(proof) = &self.proof
            && changes_the_session(&message)
        {
            return Err(proof.refuse("Claude changed its session before the prompt"));
        }
        if let Some(proof) = &self.proof {
            proof.lifecycle(&message, &self.prompt_id)?;
        }
        if !super::codec::is_activity(&message) {
            return Ok(Reply::Nothing);
        }
        if !self.asked.load(Ordering::Acquire) {
            return Err(self.broken());
        }
        let reply = &message["response"];
        let result = &reply["response"];
        if message["type"] != "control_response" || reply["subtype"] != "success" || !result.is_object() {
            return Err(self.broken());
        }
        match (self.stage, reply["request_id"].as_str()) {
            (Stage::Initialize, Some("initialize")) => {
                if let Some(proof) = &self.proof {
                    proof.initialized(result)?;
                }
                if matches!(self.hold, Some(Hold::Usage(_))) {
                    self.login = Some(Login::read(result).ok_or_else(unverified)?);
                }
                if self.proof.as_ref().is_some_and(Proof::asks_settings) {
                    Ok(self.ask(Stage::Settings, "settings", json!({"subtype":"get_settings"})))
                } else {
                    // A key is named in this answer, so it settles the sign-in.
                    if self.proof.is_some() {
                        self.verified.store(true, Ordering::Release);
                    }
                    self.after_proof(on_delivery)
                }
            }
            (Stage::Settings, Some("settings")) => {
                self.proof.as_ref().ok_or_else(probe_failed)?.settings(result)?;
                Ok(self.ask(Stage::Servers, "mcp", json!({"subtype":"mcp_status"})))
            }
            (Stage::Servers, Some("mcp")) => {
                self.proof.as_ref().ok_or_else(probe_failed)?.no_servers(result)?;
                self.after_proof(on_delivery)
            }
            (Stage::Usage, Some("usage")) => {
                let reported = claude_readings(result)?;
                self.stage = Stage::Admission;
                let release = self.release(reported, on_delivery)?;
                Ok(Reply::Prepare(self.revocable(release), Arc::clone(&self.delivered)))
            }
            _ => Err(self.broken()),
        }
    }

    /// What an answer that does not fit the exchange means.
    fn broken(&self) -> Failure {
        self.proof.as_ref().map_or_else(probe_failed, Proof::unproven)
    }

    /// The release of a proven prompt asks at every write whether it still holds.
    fn revocable(&self, release: Prepared) -> Prepared {
        if self.proof.is_none() {
            return release;
        }
        let phase = Arc::clone(&self.phase);
        let revoked = self.broken();
        Box::pin(async move {
            let mut released = release.await?;
            let mut gate = released.gate;
            released.gate = Box::new(move || {
                if phase.load(Ordering::Acquire) != RELEASED {
                    return Err(revoked.clone());
                }
                gate()
            });
            Ok(released)
        })
    }

    fn ask(&mut self, stage: Stage, id: &str, request: Value) -> Reply {
        self.stage = stage;
        let frame = line(&json!({
            "type":"control_request", "request_id":id, "request":request,
        }));
        if self.proof.is_none() {
            return Reply::Send(frame);
        }
        // An answer counts only after its own request was written.
        self.asked = Arc::default();
        Reply::SendGuarded(frame, Box::new(|| Ok(())), Arc::clone(&self.asked))
    }

    /// Ask for the usage, or release a prompt that only the proof held.
    fn after_proof(
        &mut self,
        on_delivery: impl FnOnce() + Send + 'static,
    ) -> Result<Reply, Failure> {
        if matches!(self.hold, Some(Hold::Usage(_))) {
            self.sent = Some(Clock::now());
            let request = json!({"subtype":"get_usage","skip_behaviors":true});
            return Ok(self.ask(Stage::Usage, "usage", request));
        }
        let Some(Hold::Gate(gate)) = self.hold.take() else {
            return Err(probe_failed());
        };
        self.stage = Stage::Admission;
        let prompt = std::mem::take(&mut self.prompt);
        let phase = Arc::clone(&self.phase);
        let release: Prepared = Box::pin(async move {
            phase.compare_exchange(HELD, RELEASED, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| probe_failed())?;
            Ok(crate::system::process::Released { data: prompt, gate, delivered: Box::new(on_delivery) })
        });
        Ok(Reply::Prepare(self.revocable(release), Arc::clone(&self.delivered)))
    }

    fn release(
        &mut self,
        reported: Vec<Window>,
        on_delivery: impl FnOnce() + Send + 'static,
    ) -> Result<Prepared, Failure> {
        let (login, sent) = self.login.take().zip(self.sent).ok_or_else(probe_failed)?;
        let Some(Hold::Usage(policy)) = &self.hold else {
            return Err(probe_failed());
        };
        let policy = Policy::clone(policy);
        let prompt = std::mem::take(&mut self.prompt);
        let (phase, verified) = (Arc::clone(&self.phase), Arc::clone(&self.verified));
        Ok(Box::pin(async move {
            let snapshot = policy.snapshot(&login, sent, reported, &verified).await?;
            policy.admit(&snapshot)?;
            phase.compare_exchange(HELD, RELEASED, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| probe_failed())?;
            let gate: InputGate = Box::new(move || policy.admit(&snapshot));
            Ok(crate::system::process::Released { data: prompt, gate, delivered: Box::new(on_delivery) })
        }))
    }

    fn released_record(
        &mut self,
        record: &[u8],
        provider_record: impl FnOnce(&[u8]) -> Result<Reply, Failure>,
    ) -> Result<Reply, Failure> {
        // With a key, whatever breaks the proof after the prompt says that the
        // sign-in can no longer be vouched for.
        let key = self.proof.as_ref().filter(|proof| proof.is_of_a_key());
        let broken = |failure: Failure| key.map_or(failure, |proof| proof.refuse(""));
        let invalid = || broken(Failure::protocol("Claude returned an invalid record."));
        // A proven run takes no repeated member.
        let message: Value = match self.proof {
            Some(_) => strict_record(record, MAX_RECORD).map_err(|_| invalid())?,
            None => serde_json::from_slice(record).map_err(|_| invalid())?,
        };
        if let Some(proof) = &self.proof
            && changes_the_session(&message)
        {
            return Err(proof.refuse("Claude changed its session after the prompt"));
        }
        // The decoder's closed list has no such record: it is judged here.
        if let Some(proof) = &self.proof
            && proof.lifecycle(&message, &self.prompt_id)?
        {
            return Ok(Reply::Nothing);
        }
        if !super::codec::is_activity(&message) {
            return if self.stage == Stage::Finished { Ok(Reply::Nothing) } else { provider_record(record) };
        }
        if self.stage == Stage::Finished || message["type"] == "control_response" {
            let failure = Failure::protocol("Claude continued after the guarded turn.");
            return Err(broken(if self.proof.is_some() { failure.contradicting() } else { failure }));
        }
        // The prompt is already sent. This stops a run that uses an API key,
        // it does not prevent it.
        if message["type"] == "system" && message["subtype"] == "init" {
            // One prompt gets one report. A second one vouches for no key.
            if key.is_some() && self.stage == Stage::Attested {
                return Err(invalid());
            }
            match &self.proof {
                Some(proof) => proof.report(&message)?,
                None if message["apiKeySource"] != "none" => return Err(unverified()),
                None => {}
            }
            self.stage = Stage::Attested;
        }
        // Nothing of a turn is passed on before its report was checked.
        let turn = matches!(
            message["type"].as_str(),
            Some("assistant" | "user" | "stream_event" | "tool_progress")
        );
        if let Some(proof) = &self.proof
            && turn
            && self.stage != Stage::Attested
        {
            return Err(proof.refuse("Claude sent turn data before its report"));
        }
        let answers = message["type"] == "assistant"
            || message["type"] == "result" && message["is_error"] == false;
        if answers && self.stage != Stage::Attested {
            let failure = unverified();
            return Err(broken(if self.proof.is_some() { failure.contradicting() } else { failure }));
        }
        let reply = provider_record(record)?;
        if message["type"] != "result" {
            return Ok(reply);
        }
        self.stage = Stage::Finished;
        Ok(Reply::Close)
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
