//! Approval identities and reply validation shared by all session adapters.

pub(crate) mod filesystem;
mod scope;
pub(crate) use scope::{Evidence, Qualification, published_decision};

use super::{Command, Result, identifier, invalid};
use crate::base::failure::Failure;
use crate::system::platform::Platform;
use crate::wire::protocol::is_wire_id;
use serde_json::{Map, Value};
use tokio::sync::OwnedSemaphorePermit;

/// The `hello` feature of an approval event's `policy_decision` member.
pub(crate) const POLICY_DECISION: &str = "policy_decision";

/// The sub-agent that asked for an approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Owner {
    /// The core's ID, never the CLI's.
    pub agent_id: String,
    /// Its execution, when the app is shown sub-agents.
    pub execution: Option<u32>,
    /// The request settles with the execution, not with the user turn.
    pub detached: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Key {
    pub instance: u64,
    pub generation: u64,
    pub turn: u64,
    pub request: String,
    pub item: Option<String>,
    /// The sub-agent that asked, when the SDK accepts that.
    pub owner: Option<Owner>,
    /// Names the request in the ledger, which then decides what it may be
    /// granted.
    pub ticket: Option<u64>,
}

impl Key {
    pub fn detached(&self) -> bool {
        self.owner.as_ref().is_some_and(|owner| owner.detached)
    }

    pub fn same_native(&self, other: &Self) -> bool {
        self.generation == other.generation && self.request == other.request
    }
}

pub(crate) struct Request {
    pub evidence: Option<Evidence>,
    pub key: Key,
    // The adapter provides structured action data and marks missing evidence.
    pub preview: Value,
    pub credit: Option<OwnedSemaphorePermit>,
}

pub(crate) struct Reply {
    pub key: Key,
    pub decision: String,
    pub fields: Map<String, Value>,
    pub credit: Option<OwnedSemaphorePermit>,
}

pub(crate) struct Dispatch {
    pub reply: Reply,
    pub reason: &'static str,
    pub deadline: Option<tokio::time::Instant>,
}

pub(crate) enum Outcome {
    Applied(&'static str, String),
    PlanAccepted(&'static str),
    Gone,
    Replaced,
    Unwritable(&'static str),
}

pub(super) struct Pending {
    /// The card the app has: its ID, the turn it names and the place for its end.
    pub visible: Option<(String, u64, OwnedSemaphorePermit)>,
    pub request: Request,
    pub deadline: Option<tokio::time::Instant>,
    pub terminal: Option<&'static str>,
    pub answer: Option<(Command, Option<Reply>)>,
    pub in_flight: bool,
}

fn policy(
    kind: &Value,
) -> (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
) {
    match kind.as_str() {
        Some("tool") => (
            "deny",
            &["allow", "allow_for_session", "deny", "cancel"],
            &["tool", "input", "paths"],
        ),
        Some("question") => ("deny", &["answer", "deny"], &["questions"]),
        Some("plan_exit") => ("deny", &["accept", "deny"], &["plan", "next_modes"]),
        Some("command") => (
            "decline",
            &["accept", "accept_for_session", "decline", "cancel"],
            &[],
        ),
        Some("file_change") => (
            "decline",
            &["accept", "accept_for_session", "decline", "cancel"],
            &["changes", "grant_root"],
        ),
        Some("permissions") => ("deny", &["grant", "deny"], &["permissions"]),
        _ => ("deny", &[], &[]),
    }
}

fn strings(value: &Value, fields: &[&str]) -> bool {
    fields.iter().all(|field| value[field].is_string())
}

/// Validate the destination displayed for a Codex network approval.
pub(crate) fn valid_network_action(network: &Value) -> bool {
    network["host"].as_str().is_some_and(|host| {
        !host.is_empty() && !host.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    }) && matches!(
        network["protocol"].as_str(),
        Some("http" | "https" | "socks5Tcp" | "socks5Udp")
    )
}

fn complete_command_action(action: &Value) -> bool {
    if action["network"].is_null() {
        strings(action, &["command", "cwd"])
    } else {
        valid_network_action(&action["network"])
            && ["command", "cwd", "command_actions"]
                .iter()
                .all(|field| action.get(field).is_none())
    }
}

/// Check that the value is an array and every entry meets the predicate.
pub(crate) fn array(value: &Value, check: impl FnMut(&Value) -> bool) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(check))
}

fn optional(value: &Value, field: &str, check: impl FnOnce(&Value) -> bool) -> bool {
    value.get(field).is_none_or(check)
}

fn question_ids(questions: &Value) -> Option<std::collections::HashSet<&str>> {
    let source = questions.as_array().filter(|items| !items.is_empty())?;
    let ids: std::collections::HashSet<_> = source
        .iter()
        .map(|question| question["id"].as_str())
        .collect::<Option<_>>()?;
    (ids.len() == source.len()).then_some(ids)
}

// Every action member that the wire schema describes has the same type here,
// even when it is optional for this particular kind.
fn complete_action(action: &Value, required: &[&str]) -> bool {
    required.iter().all(|field| action.get(field).is_some())
        && action.as_object().is_some_and(|fields| {
            fields.iter().all(|(name, value)| match name.as_str() {
                "input" => true,
                "paths" => array(value, Value::is_string),
                "rule" => value["scope"] == "session" && value["text"].is_string(),
                "questions" => {
                    question_ids(value).is_some()
                        && array(value, |q| {
                            strings(q, &["question", "id"])
                                && q["multi_select"].is_boolean()
                                && optional(q, "header", Value::is_string)
                                && array(&q["options"], |o| {
                                    o["label"].is_string()
                                        && optional(o, "description", Value::is_string)
                                })
                        })
                }
                "next_modes" => {
                    array(value, |mode| {
                        matches!(mode.as_str(), Some("ask" | "accept_edits"))
                    }) && value.as_array().is_some_and(|modes| {
                        matches!(modes.as_slice(), [_] | [_, _]) && modes.first() != modes.get(1)
                    })
                }
                "reason" | "grant_root" => value.is_null() || value.is_string(),
                "command_actions" => value.is_array(),
                "network" => value.is_null() || valid_network_action(value),
                "changes" => {
                    value.as_array().is_some_and(|items| !items.is_empty())
                        && array(value, |change| {
                            strings(change, &["path", "diff"])
                                && match change["kind"].as_str() {
                                    Some("move") => change["move_path"]
                                        .as_str()
                                        .is_some_and(|path| !path.is_empty()),
                                    Some("update") => {
                                        change["diff"].as_str().is_some_and(|diff| !diff.is_empty())
                                    }
                                    Some("add" | "delete") => true,
                                    _ => false,
                                }
                                && optional(change, "move_path", Value::is_string)
                        })
                }
                "permissions" => value.is_object(),
                "plan" => value.as_str().is_some_and(|text| !text.trim().is_empty()),
                "tool" | "command" | "cwd" => value.is_string(),
                _ => true,
            })
        })
}

fn capped(value: &Value) -> bool {
    match value {
        Value::String(text) => text.len() > 256 * 1024,
        Value::Array(values) => values.iter().any(capped),
        Value::Object(values) => values
            .iter()
            .any(|(key, value)| key.len() > 256 * 1024 || capped(value)),
        _ => false,
    }
}

pub(crate) fn over_preview_cap(value: &Value) -> bool {
    capped(value) || value.to_string().len() > 1024 * 1024
}

impl Request {
    pub fn discard_action(&mut self) {
        self.evidence = None;
        self.preview = serde_json::json!({"kind":self.preview["kind"]});
    }

    pub fn normalize(&mut self) -> Result<()> {
        let (deny, allowed, required) = policy(&self.preview["kind"]);
        let action = &self.preview["action"];
        let malformed = || Failure::protocol("The provider sent an invalid approval.");
        let offered = self.preview["decisions"].as_array().ok_or_else(malformed)?;
        if allowed.is_empty() || !action.is_object() {
            return Err(malformed());
        }
        let truncated = self.preview["truncated"] == true || over_preview_cap(action);
        let complete = !truncated
            && self.preview["preview_complete"] == true
            && (self.preview["kind"] != "command" || complete_command_action(action))
            && complete_action(action, required);
        let mut decisions = Vec::new();
        for decision in offered.iter().filter_map(Value::as_str) {
            if allowed.contains(&decision)
                && (complete || decision == deny || decision == "cancel")
                && (decision != "accept_for_session" || !action["grant_root"].is_string())
                && (decision != "allow_for_session"
                    || (action["rule"]["scope"] == "session" && action["rule"]["text"].is_string()))
                && !decisions.contains(&decision)
            {
                decisions.push(decision);
            }
        }
        if decisions.is_empty() {
            decisions.push(deny);
        }
        let decisions = serde_json::json!(decisions);
        if truncated {
            self.preview["truncated"] = Value::Bool(true);
        }
        if !complete {
            self.preview["action"] = serde_json::json!({});
        }
        self.preview["decisions"] = decisions;
        self.preview["preview_complete"] = Value::Bool(complete);
        Ok(())
    }

    pub fn refusal(&self) -> &'static str {
        policy(&self.preview["kind"]).0
    }

    pub fn denial(&self) -> Reply {
        self.reply(self.refusal(), None)
    }

    fn reply(&self, decision: &str, field: Option<(&str, &Value)>) -> Reply {
        Reply {
            key: self.key.clone(),
            decision: decision.to_owned(),
            fields: field
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.clone()))
                .collect(),
            credit: None,
        }
    }
}

pub(super) fn reply_id(frame: &Map<String, Value>) -> Result<&str> {
    if frame.contains_key("review_id") {
        return Err(rejected("field_not_allowed"));
    }
    frame
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|id| is_wire_id(id))
        .ok_or_else(invalid)
}

pub(super) fn rejected(reason: &'static str) -> Failure {
    Failure::invalid_request("The approval reply cannot be applied.").with_reason(reason)
}

impl Pending {
    pub fn validate_reply(&self, frame: &Map<String, Value>) -> Result<Reply> {
        validate_reply(&self.request.key, &self.request.preview, frame)
    }
}

/// The immutable decision scope retained until a native write settles.
pub(crate) struct Live {
    pub key: Key,
    request: Request,
    policy: Option<String>,
}

impl Live {
    /// Capture the native scope before a reply enters the control queue.
    pub fn with_policy(request: &Request, policy: Option<String>) -> Self {
        let mut copy = Request {
            evidence: request.evidence.clone(),
            key: request.key.clone(),
            preview: request.preview.clone(),
            credit: None,
        };
        if let Some(policy) = policy.as_deref() {
            copy.restrict_policy(policy);
        }
        if copy.normalize().is_err() {
            copy.discard_action();
        }
        Self {
            key: copy.key.clone(),
            request: copy,
            policy,
        }
    }

    /// Choose the adapter's native denial independently of offered grants.
    pub fn refusal(&self) -> &'static str {
        policy(&self.request.preview["kind"]).0
    }

    /// Apply the same decision validation at submission and native dispatch.
    pub fn accepts(&self, reply: &Reply) -> bool {
        if reply.key != self.key {
            return false;
        }
        if self.policy.as_deref().is_some_and(|policy| {
            policy_decision(policy, &self.request) != Some(reply.decision.as_str())
        }) {
            return false;
        }
        let mut frame = reply.fields.clone();
        frame.insert("decision".into(), Value::String(reply.decision.clone()));
        validate_reply(&self.key, &self.request.preview, &frame).is_ok_and(|validated| {
            validated.decision == reply.decision && validated.fields == reply.fields
        })
    }
}

fn validate_reply(key: &Key, preview: &Value, frame: &Map<String, Value>) -> Result<Reply> {
    let decision = identifier(frame.get("decision").ok_or_else(invalid)?)?;
    if !policy(&preview["kind"]).1.contains(&decision) {
        return Err(rejected("wrong_kind"));
    }
    if !preview["decisions"]
        .as_array()
        .is_some_and(|values| values.iter().any(|value| value == decision))
    {
        return Err(rejected("decision_not_offered"));
    }
    let permitted = match decision {
        "deny" | "decline" => Some("message"),
        "answer" => Some("answers"),
        "accept" if preview["kind"] == "plan_exit" => Some("next_mode"),
        _ => None,
    };
    for field in ["message", "answers", "next_mode"] {
        if permitted != Some(field) && frame.contains_key(field) {
            return Err(rejected("field_not_allowed"));
        }
    }
    match permitted {
        Some("next_mode")
            if !preview["action"]["next_modes"]
                .as_array()
                .is_some_and(|modes| {
                    frame
                        .get("next_mode")
                        .is_some_and(|mode| modes.contains(mode))
                }) =>
        {
            return Err(rejected("decision_not_offered"));
        }
        Some("message")
            if frame
                .get("message")
                .is_some_and(|message| !message.is_string()) =>
        {
            return Err(invalid());
        }
        Some("answers") => {
            let answers = frame
                .get("answers")
                .and_then(Value::as_object)
                .ok_or_else(invalid)?;
            let ids = question_ids(&preview["action"]["questions"]).ok_or_else(invalid)?;
            if answers.len() != ids.len()
                || answers
                    .iter()
                    .any(|(id, answer)| !ids.contains(id.as_str()) || !answer.is_string())
            {
                return Err(rejected("field_not_allowed"));
            }
        }
        _ => {}
    }
    let field = if decision == "grant" {
        // Only dispatch a copy of the exact scope the app approved.
        Some(("permissions", &preview["action"]["permissions"]))
    } else {
        permitted.and_then(|key| frame.get(key).map(|value| (key, value)))
    };
    Ok(Reply {
        key: key.clone(),
        decision: decision.to_owned(),
        fields: field
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.clone()))
            .collect(),
        credit: None,
    })
}

impl Reply {
    pub(crate) fn plan_exit_mode(&self) -> Option<&'static str> {
        match (
            self.decision.as_str(),
            self.fields.get("next_mode")?.as_str()?,
        ) {
            ("accept", "ask") => Some("ask"),
            ("accept", "accept_edits") => Some("accept_edits"),
            _ => None,
        }
    }
}

#[test]
fn action_shapes_and_staged_decisions() {
    use serde_json::json;
    for (kind, approval, action, complete, expected) in [
        (
            "file_change",
            "accept",
            json!({"changes":[{"diff":"patch"}],"grant_root":null}),
            false,
            "decline",
        ),
        (
            "file_change",
            "accept",
            json!({"changes":[{"path":"old","kind":"move","diff":"","move_path":"new"}],"grant_root":null}),
            true,
            "accept",
        ),
        (
            "question",
            "answer",
            json!({"questions":[{"id":"q","question":"Pick","multi_select":false,"options":[{}]}]}),
            false,
            "deny",
        ),
        (
            "command",
            "accept",
            json!({"command":"read notes","cwd":"/work","network":{"host":"example.invalid"}}),
            false,
            "decline",
        ),
        (
            "command",
            "accept_for_session",
            json!({"network":{"host":"example.invalid","protocol":"https"}}),
            true,
            "accept_for_session",
        ),
        (
            "command",
            "accept",
            json!({"command":"read notes","cwd":"/work","network":{"host":"example.invalid","protocol":"https"}}),
            false,
            "decline",
        ),
        (
            "command",
            "accept",
            json!({"network":{"host":"example.invalid","protocol":"unexpected"}}),
            false,
            "decline",
        ),
        (
            "plan_exit",
            "accept",
            json!({"plan":"Review notes","next_modes":["ask"]}),
            true,
            "accept",
        ),
    ] {
        let mut request = test_request(kind, approval, action);
        request.normalize().unwrap();
        assert_eq!(request.preview["preview_complete"], complete, "{kind}");
        assert_eq!(request.preview["decisions"], json!([expected]));
    }
}

#[cfg(test)]
fn test_request(kind: &str, decision: &str, action: Value) -> Request {
    Request {
        evidence: None,
        key: Key {
            instance: 0,
            generation: 1,
            turn: 1,
            request: "native".into(),
            item: None,
            owner: None,
            ticket: None,
        },
        credit: None,
        preview: serde_json::json!({"kind":kind,"preview_complete":true,"decisions":[decision],"action":action}),
    }
}

#[test]
fn answers_cover_exactly_the_displayed_questions() {
    use serde_json::json;
    let question =
        |id| json!({"id":id,"question":"Pick","multi_select":false,"options":[{"label":"A"}]});
    let pending = test_pending(test_request(
        "question",
        "answer",
        json!({"questions":[question("one"),question("two")]}),
    ));
    for (answers, valid) in [
        (json!({}), false),
        (json!({"one":"A"}), false),
        (json!({"one":"A","unknown":"A"}), false),
        (json!({"one":"A","two":"A"}), true),
    ] {
        let frame = json!({"decision":"answer","answers":answers});
        assert_eq!(
            pending.validate_reply(frame.as_object().unwrap()).is_ok(),
            valid
        );
    }
}

#[cfg(test)]
fn test_pending(mut request: Request) -> Pending {
    request.normalize().unwrap();
    Pending {
        visible: None,
        request,
        deadline: None,
        terminal: None,
        answer: None,
        in_flight: false,
    }
}

#[test]
fn permission_dispatch_carries_only_the_complete_preview_scope() {
    use serde_json::json;
    let options = json!({"decision":"grant","permissions":{"network":{"enabled":true}}});
    for (length, grantable) in [(12, true), (256 * 1024 + 1, false)] {
        let scope = json!({"fileSystem":{"read":["p".repeat(length)]}});
        let pending = test_pending(test_request(
            "permissions",
            "grant",
            json!({"permissions":scope}),
        ));
        let reply = pending.validate_reply(options.as_object().unwrap());
        if grantable {
            assert_eq!(reply.unwrap().fields["permissions"], scope);
        } else {
            assert!(reply.is_err());
            assert_eq!(pending.request.preview["action"], json!({}));
            assert!(pending.request.denial().fields.is_empty());
        }
    }
}

#[test]
fn incomplete_previews_strip_approval_decisions() {
    use serde_json::json;
    for (action, truncated) in [
        (
            json!({"changes":[{"path":"notes.txt","kind":"update"}],"grant_root":null}),
            false,
        ),
        (
            json!({"changes":[{"path":"notes.txt","kind":"move","diff":"A patch"}],"grant_root":null}),
            false,
        ),
        (
            json!({"changes":[{"path":"notes.txt","kind":"update","diff":"x".repeat(256 * 1024 + 1)}],"grant_root":null}),
            true,
        ),
    ] {
        let mut request = Request {
            evidence: None,
            key: Key {
                instance: 0,
                generation: 1,
                turn: 1,
                request: "native".into(),
                item: Some("item".into()),
                owner: None,
                ticket: None,
            },
            credit: None,
            preview: json!({"kind":"file_change","preview_complete":true,
                "decisions":["accept","accept_for_session","decline","cancel"],"action":action}),
        };
        request.normalize().unwrap();
        assert_eq!(request.preview["preview_complete"], false);
        assert_eq!(request.preview["decisions"], json!(["decline", "cancel"]));
        assert_eq!(request.preview["truncated"] == true, truncated);
    }
}

/// Refuse unqualified policy cells before discovery or provider startup, for
/// the system a request would run on.
pub(crate) fn check_policy(
    platform: Option<Platform>,
    value: Option<&Value>,
    operation: &str,
    provider: &str,
    mode: &str,
    retention: &str,
) -> Result<Option<String>> {
    use crate::rules::run_rules::*;
    let Some(value) = value else { return Ok(None) };
    let policy = value
        .as_str()
        .filter(|x| POLICY_VALUES.contains(x))
        .ok_or_else(|| Failure::invalid_request(POLICY_INVALID))?;
    if !POLICY_MODES.contains(&mode) {
        return Err(Failure::unsupported(POLICY_ELEVATED));
    }
    let os = platform.map_or("unknown", Platform::name);
    if !POLICY_EVIDENCE.contains(&(operation, provider, os, mode, retention, policy))
        || crate::base::hooks::evidence_off(provider, policy)
    {
        return Err(Failure::unsupported(
            policy_unavailable(operation, provider, os, mode, retention, policy),
        ));
    }
    Ok(Some(policy.to_owned()))
}

/// The policy a selection names, as `check_policy` reads it. A string subclass
/// is no policy.
pub(crate) fn policy_value(setting: &crate::rules::check::setting::Setting) -> Option<Value> {
    (!setting.is_null()).then(|| setting.exact().map_or(Value::Null, Value::from))
}

/// `check_policy`, where a confined test fixture may use a disabled cell.
pub(crate) fn check_policy_or_fixture(
    platform: Option<Platform>,
    value: Option<&Value>,
    operation: &str,
    provider: &str,
    mode: &str,
    retention: &str,
    fixture: impl FnOnce() -> bool,
) -> Result<Option<String>> {
    check_policy(platform, value, operation, provider, mode, retention).or_else(|failure| {
        let os = platform.map_or("unknown", Platform::name);
        let value = value.and_then(Value::as_str);
        let disabled = value.is_some_and(|value| {
            failure.message
                == crate::rules::run_rules::policy_unavailable(
                    operation, provider, os, mode, retention, value,
                )
        });
        if disabled && fixture() {
            Ok(value.map(str::to_owned))
        } else {
            Err(failure)
        }
    })
}

/// Select only an offered refusal, never an invented cancellation.
pub(crate) fn offered_refusal(preview: &Value) -> Option<&'static str> {
    ["deny", "decline", "cancel"].into_iter().find(|choice| {
        preview["decisions"]
            .as_array()
            .is_some_and(|items| items.iter().any(|x| x == choice))
    })
}

/// The sole choice a standing policy can submit for an immutable preview.
pub(crate) fn policy_decision<'a>(policy: &str, request: &'a Request) -> Option<&'a str> {
    (policy == "auto_approve")
        .then(|| scope::evaluate(request))
        .flatten()
        .or_else(|| offered_refusal(&request.preview))
}

impl Request {
    /// Bind native evidence to the allocated operation instance.
    pub(crate) fn bind_instance(&mut self, instance: u64) {
        self.key.instance = instance;
        if let Some(evidence) = &mut self.evidence {
            evidence.bind_instance(instance);
        }
    }

    /// Filter choices using the retained original native-scope verdict.
    pub(crate) fn restrict_policy(&mut self, policy: &str) {
        let eligible = (policy == "auto_approve")
            .then(|| scope::evaluate(self))
            .flatten();
        let declinable = policy == "auto_approve"
            && self.preview["kind"] == "command"
            && self.preview["action"]["network"].is_null();
        if let Some(choices) = self.preview["decisions"].as_array_mut() {
            choices.retain(|x| {
                matches!(x.as_str(), Some("deny" | "decline" | "cancel")) || x.as_str() == eligible
            });
            // Codex accepts `decline` for every command but does not always offer it, and
            // `cancel` would end the run for one refused command.
            // https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/app-server/src/bespoke_event_handling.rs
            if declinable && !choices.iter().any(|x| x == "decline") {
                choices.insert(0, "decline".into());
            }
        }
    }
}

#[test]
fn auto_approve_declines_a_refused_command_instead_of_ending_the_run() {
    use serde_json::json;
    let command = json!({"command":"echo test","cwd":std::env::temp_dir()});
    let network = json!({"network":{"host":"example.invalid","protocol":"https"}});
    for (kind, action, offered, approve, deny) in [
        ("command", &command, json!(["accept", "cancel"]), json!(["decline", "cancel"]), json!(["cancel"])),
        ("command", &command, json!(["accept", "decline", "cancel"]), json!(["decline", "cancel"]), json!(["decline", "cancel"])),
        ("command", &command, json!(["accept"]), json!(["decline"]), json!([])),
        ("command", &network, json!(["accept", "cancel"]), json!(["cancel"]), json!(["cancel"])),
        ("file_change", &json!({"changes":[]}), json!(["accept", "cancel"]), json!(["cancel"]), json!(["cancel"])),
    ] {
        for (policy, expected) in [("auto_approve", approve), ("auto_deny", deny)] {
            let mut request = test_request(kind, "accept", action.clone());
            request.preview["decisions"] = offered.clone();
            // The policy is applied when a card is made and again when it is published.
            for _ in 0..2 {
                request.restrict_policy(policy);
                assert_eq!(request.preview["decisions"], expected, "{kind} {offered} {policy}");
            }
        }
    }
}

#[test]
fn policy_requires_one_use_scope_at_submission_and_native_write() {
    use serde_json::json;
    for (kind, action, positive) in [
        (
            "command",
            json!({"command":"echo test","cwd":std::env::temp_dir()}),
            "accept",
        ),
        (
            "file_change",
            json!({"changes":[{"path":"a","kind":"update","diff":"patch"}],"grant_root":null}),
            "accept",
        ),
        (
            "tool",
            json!({"tool":"Read","input":{"path":"a"},"paths":["a"]}),
            "allow",
        ),
    ] {
        let refusal = if kind == "tool" { "deny" } else { "decline" };
        let preview = json!({"kind":kind,"preview_complete":true,"decisions":[positive,refusal],"action":action});
        let mut qualified = test_request(kind, positive, action.clone());
        qualified.key.item = Some("i".into());
        qualified.preview = preview.clone();
        scope::qualify(&mut qualified);
        assert_eq!(policy_decision("auto_approve", &qualified), Some(positive));
        assert_eq!(policy_decision("auto_deny", &qualified), Some(refusal));
        for variant in [
            "normal",
            "network",
            "root",
            "unknown",
            "hidden",
            "truncated",
            "incomplete",
            "accept_only",
        ] {
            let mut request = test_request(kind, positive, action.clone());
            request.key.item = Some("i".into());
            request.preview = preview.clone();
            scope::qualify(&mut request);
            match variant {
                "network" => {
                    request.preview["action"]["network"] =
                        json!({"host":"example.invalid","protocol":"https"})
                }
                "root" => request.preview["action"]["grant_root"] = json!("/root"),
                "unknown" => request.preview["action"]["extra"] = json!(true),
                "hidden" => request.evidence = None,
                "truncated" => request.preview["truncated"] = json!(true),
                "incomplete" => request.preview["preview_complete"] = json!(false),
                "accept_only" => request.preview["decisions"] = json!([positive]),
                _ => {}
            }
            for policy in ["auto_approve", "auto_deny"] {
                let mut copy = Request {
                    evidence: request.evidence.clone(),
                    key: request.key.clone(),
                    preview: request.preview.clone(),
                    credit: None,
                };
                let live = Live::with_policy(&copy, Some(policy.to_owned()));
                copy.restrict_policy(policy);
                let reply = copy.reply(positive, None);
                assert_eq!(
                    live.accepts(&reply),
                    variant == "normal" && policy == "auto_approve",
                    "{kind}/{variant}/{policy}"
                );
                if variant == "normal" && policy == "auto_approve" {
                    let mut stale = copy.reply(positive, None);
                    stale.key.turn += 1;
                    assert!(!live.accepts(&stale));
                }
            }
        }
    }
}

#[test]
fn interactive_policy_cells_match_qualification_and_run_cells_follow_evidence() {
    use serde_json::json;
    let os = crate::system::platform::current().map_or("unknown", |os| os.name());
    for provider in ["claude", "codex"] {
        for operation in ["run", "interactive"] {
            for mode in ["ask", "accept_edits", "plan", "auto_review", "full_access"] {
                for retention in ["ephemeral", "persistent", "resume"] {
                    for policy in ["auto_approve", "auto_deny"] {
                        let enabled = if operation == "interactive" {
                            matches!(os, "darwin" | "linux" | "win32")
                                && (mode, retention, policy) == ("ask", "ephemeral", "auto_deny")
                        } else {
                            crate::rules::run_rules::POLICY_EVIDENCE
                                .contains(&(operation, provider, os, mode, retention, policy))
                        };
                        if enabled {
                            assert_eq!(
                                check_policy(
                                    crate::system::platform::current(),
                                    Some(&json!(policy)),
                                    operation,
                                    provider,
                                    mode,
                                    retention
                                )
                                .unwrap(),
                                Some(policy.to_owned())
                            );
                            continue;
                        }
                        let failure = check_policy(
                            crate::system::platform::current(),
                            Some(&json!(policy)),
                            operation,
                            provider,
                            mode,
                            retention,
                        )
                        .unwrap_err();
                        assert_eq!(failure.code, "unsupported_setting");
                        assert_eq!(
                            failure.message,
                            if matches!(mode, "auto_review" | "full_access") {
                                crate::rules::run_rules::POLICY_ELEVATED
                            } else {
                                crate::rules::run_rules::policy_unavailable(
                                    operation,
                                    provider,
                                    os,
                                    mode,
                                    retention,
                                    policy,
                                )
                            }
                        );
                    }
                }
            }
        }
    }
    for invalid in [json!(null), json!(false), json!("allow"), json!([])] {
        assert_eq!(
            check_policy(None, Some(&invalid), "interactive", "codex", "ask", "persistent")
                .unwrap_err()
                .code,
            "invalid_request"
        );
    }
}

/// Reuse the confined fake-CLI evidence hook without qualifying installed CLIs.
/// An `open_session` and its `check` both ask here.
pub(crate) fn policy_fixture(_frame: &Map<String, Value>) -> bool {
    #[cfg(debug_assertions)]
    if let Some(argv) = _frame.get("executable").and_then(Value::as_array)
        && let [binary, scenario] = argv.as_slice()
        && let (Some(binary), Some(scenario)) = (binary.as_str(), scenario.as_str())
        && crate::base::hooks::get("AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI").as_deref()
            == Some(std::ffi::OsStr::new(binary))
        && let Some(root) = crate::base::hooks::get(crate::base::hooks::CONFINE)
        && std::path::Path::new(scenario).parent() == Some(std::path::Path::new(&root))
    {
        return true;
    }
    crate::session::one_turn::fixture_enabled()
}

#[cfg(test)]
pub(crate) fn qualify_test(request: &mut Request) {
    request.key.item = Some("test-item".into());
    scope::qualify(request);
}
