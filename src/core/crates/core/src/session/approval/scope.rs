//! Retained native evidence. Decoding evidence never grants permission.

use super::filesystem::PathEvidence;
use super::{Key, Request, offered_refusal};
use serde_json::Value;

/// Absence is distinct from a native false, null or empty value.
#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) enum Proof<T> {
    #[default]
    Missing,
    Proven(T),
}

/// Closed action classes whose scope can be qualified by a provider bundle.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    CodexCommand,
    CodexPatch,
    ClaudeRead,
    ClaudeWrite,
    ClaudeEdit,
    Unknown,
}

/// Provider-decoded qualification, never populated from public reply JSON.
/// Missing is the default for every obligation. Adapters must qualify native target
/// interpretation, creation behavior and execution scope before supplying true.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Qualification {
    pub thread: Proof<String>,
    pub native_turn: Proof<String>,
    pub mode: Proof<String>,
    pub attestation: Proof<u64>,
    pub action_revision: Proof<u64>,
    pub closed_schema: Proof<bool>,
    pub local_execution: Proof<bool>,
    pub bounded_effects: Proof<bool>,
    pub paths: Vec<PathEvidence>,
}

impl Qualification {
    /// Every obligation holds for one closed native request with these targets.
    pub(crate) fn proven(
        thread: &str,
        native_turn: &str,
        mode: &str,
        generation: u64,
        turn: u64,
        paths: Vec<PathEvidence>,
    ) -> Self {
        Self {
            thread: Proof::Proven(thread.to_owned()),
            native_turn: Proof::Proven(native_turn.to_owned()),
            mode: Proof::Proven(mode.to_owned()),
            attestation: Proof::Proven(generation),
            action_revision: Proof::Proven(turn),
            closed_schema: Proof::Proven(true),
            local_execution: Proof::Proven(true),
            bounded_effects: Proof::Proven(true),
            paths,
        }
    }
}

/// Immutable observations, not a policy verdict. Provider qualification must
/// establish every proof before constructing a grantable record.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Evidence {
    key: Key,
    thread: Proof<String>,
    native_turn: Proof<String>,
    revision: u64,
    action: Action,
    native: Value,
    displayed_action: Value,
    mode: Proof<String>,
    attestation: Proof<u64>,
    action_revision: Proof<u64>,
    closed_schema: Proof<bool>,
    local_execution: Proof<bool>,
    bounded_effects: Proof<bool>,
    paths: Vec<PathEvidence>,
}

impl Evidence {
    /// Retain the original frame and explicit missing qualification proofs.
    pub(crate) fn decode(provider: &str, key: &Key, native: Value, preview: &Value) -> Self {
        let identity = |field: &str| {
            native[field]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| Proof::Proven(s.to_owned()))
                .unwrap_or(Proof::Missing)
        };
        let action = match (
            provider,
            preview["kind"].as_str(),
            preview["action"]["tool"].as_str(),
        ) {
            ("codex", Some("command"), _) => Action::CodexCommand,
            ("codex", Some("file_change"), _) => Action::CodexPatch,
            ("claude", Some("tool"), Some("Read")) => Action::ClaudeRead,
            ("claude", Some("tool"), Some("Write")) => Action::ClaudeWrite,
            ("claude", Some("tool"), Some("Edit")) => Action::ClaudeEdit,
            _ => Action::Unknown,
        };
        Self {
            key: key.clone(),
            thread: identity("threadId"),
            native_turn: identity("turnId"),
            revision: 1,
            action,
            displayed_action: preview["action"].clone(),
            native,
            mode: Proof::Missing,
            attestation: Proof::Missing,
            action_revision: Proof::Missing,
            closed_schema: Proof::Missing,
            local_execution: Proof::Missing,
            bounded_effects: Proof::Missing,
            paths: Vec::new(),
        }
    }

    /// Consume decoded evidence and attach immutable provider-native qualification.
    /// This does not bypass the evaluator or enable a provider policy cell.
    pub(crate) fn with_qualification(mut self, proof: Qualification) -> Self {
        self.thread = proof.thread;
        self.native_turn = proof.native_turn;
        self.mode = proof.mode;
        self.attestation = proof.attestation;
        self.action_revision = proof.action_revision;
        self.closed_schema = proof.closed_schema;
        self.local_execution = proof.local_execution;
        self.bounded_effects = proof.bounded_effects;
        self.paths = proof.paths;
        self
    }

    /// Bind the core-assigned operation instance before publication, once only.
    pub(super) fn bind_instance(&mut self, instance: u64) {
        if self.key.instance == 0 {
            self.key.instance = instance;
            self.revision = instance;
        }
    }
}

/// What a policy answers on a card it restricted: the grant left on it, else
/// its refusal. It reads only what the card shows; the reply is checked again.
pub(crate) fn published_decision(preview: &Value) -> Option<&str> {
    preview["decisions"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|choice| !["deny", "decline", "cancel"].contains(choice))
        .or_else(|| offered_refusal(preview))
}

/// Sole action eligibility evaluator, reused at publication, reply validation
/// and native write. Public JSON never supplies native qualification proof.
pub(super) fn evaluate(request: &Request) -> Option<&'static str> {
    let evidence = request.evidence.as_ref()?;
    let preview = &request.preview;
    if PathEvidence::revalidate_all(&evidence.paths).is_err()
        || evidence.key != request.key
        || evidence.revision == 0
        || !matches!(evidence.action_revision, Proof::Proven(r) if r > 0)
        || !matches!(&evidence.thread, Proof::Proven(s) if !s.is_empty())
        || !matches!(&evidence.native_turn, Proof::Proven(s) if !s.is_empty())
        || request.key.item.as_ref().is_none_or(|s| s.is_empty())
        || !matches!(&evidence.mode, Proof::Proven(s) if matches!(s.as_str(), "ask" | "accept_edits" | "plan"))
        || !matches!(evidence.attestation, Proof::Proven(g) if g == request.key.generation)
        || evidence.closed_schema != Proof::Proven(true)
        || evidence.local_execution != Proof::Proven(true)
        || evidence.bounded_effects != Proof::Proven(true)
        || preview["action"] != evidence.displayed_action
        || preview["preview_complete"] != true
        || preview["truncated"] == true
        || super::over_preview_cap(&preview["action"])
        || offered_refusal(preview).is_none()
    {
        return None;
    }
    let action = preview["action"].as_object()?;
    let closed = |keys: &[&str]| action.keys().all(|key| keys.contains(&key.as_str()));
    let choice = match (&evidence.action, preview["kind"].as_str()) {
        (Action::CodexCommand, Some("command"))
            if closed(&["command", "cwd", "reason", "command_actions"])
                && action
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                && action
                    .get("cwd")
                    .and_then(Value::as_str)
                    .is_some_and(|s| std::path::Path::new(s).is_absolute()) =>
        {
            "accept"
        }
        (Action::CodexPatch, Some("file_change"))
            if closed(&["changes", "grant_root", "reason"])
                && action.get("grant_root") == Some(&Value::Null)
                && super::complete_action(&preview["action"], &["changes", "grant_root"]) =>
        {
            "accept"
        }
        (Action::ClaudeRead | Action::ClaudeWrite | Action::ClaudeEdit, Some("tool"))
            if closed(&["tool", "input", "paths"])
                && action.get("input").is_some_and(Value::is_object)
                && action
                    .get("paths")
                    .is_some_and(|v| super::array(v, Value::is_string)) =>
        {
            "allow"
        }
        _ => return None,
    };
    preview["decisions"]
        .as_array()?
        .iter()
        .any(|v| v == choice)
        .then_some(choice)
}

#[cfg(test)]
pub(super) fn qualify(request: &mut Request) {
    let provider = if request.preview["kind"] == "tool" {
        "claude"
    } else {
        "codex"
    };
    let mut e = Evidence::decode(
        provider,
        &request.key,
        serde_json::json!({"threadId":"t","turnId":"u"}),
        &request.preview,
    );
    e.thread = Proof::Proven("t".into());
    e.native_turn = Proof::Proven("u".into());
    e.mode = Proof::Proven("ask".into());
    e.attestation = Proof::Proven(request.key.generation);
    e.action_revision = Proof::Proven(1);
    e.closed_schema = Proof::Proven(true);
    e.local_execution = Proof::Proven(true);
    e.bounded_effects = Proof::Proven(true);
    request.evidence = Some(e);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn qualified() -> Request {
        let mut r = super::super::test_request(
            "tool",
            "allow",
            json!({"tool":"Read","input":{"file_path":"/workspace/a"},"paths":["/workspace/a"]}),
        );
        r.key.item = Some("i".into());
        r.preview["decisions"] = json!(["allow", "allow_for_session", "deny"]);
        qualify(&mut r);
        r
    }

    #[test]
    fn production_construction_defaults_missing_and_rechecks_held_native_write() {
        use super::super::filesystem::Workspace;
        use crate::system::platform::TemporaryDirectory;
        let temp = TemporaryDirectory::for_test();
        let workspace = Workspace::retain(temp.path()).unwrap();
        let path = temp.path().join("file");
        std::fs::write(&path, "old").unwrap();
        let mut r = qualified();
        r.preview["action"]["input"]["file_path"] = json!(path);
        r.preview["action"]["paths"] = json!([path]);
        let native = serde_json::json!({"native":"retained"});
        let decoded = Evidence::decode("claude", &r.key, native.clone(), &r.preview);
        r.evidence = Some(decoded.clone().with_qualification(Qualification::default()));
        assert_eq!(evaluate(&r), None);
        r.evidence = Some(decoded.with_qualification(Qualification {
            thread: Proof::Proven("thread".into()),
            native_turn: Proof::Proven("turn".into()),
            mode: Proof::Proven("ask".into()),
            attestation: Proof::Proven(r.key.generation),
            action_revision: Proof::Proven(2),
            closed_schema: Proof::Proven(true),
            local_execution: Proof::Proven(true),
            bounded_effects: Proof::Proven(true),
            paths: vec![workspace.resolve(&path).unwrap()],
        }));
        assert_eq!(r.evidence.as_ref().unwrap().native, native);
        assert_eq!(evaluate(&r), Some("allow"));
        let live = super::super::Live::with_policy(&r, Some("auto_approve".into()));
        let reply = r.reply("allow", None);
        assert!(
            live.accepts(&reply),
            "preview={} eligibility={:?}",
            live.request.preview,
            evaluate(&live.request)
        );
        std::fs::write(&path, "changed").unwrap();
        assert_eq!(evaluate(&r), None);
        assert!(!live.accepts(&reply));
        r.restrict_policy("auto_approve");
        assert!(
            !r.preview["decisions"]
                .as_array()
                .unwrap()
                .contains(&json!("allow"))
        );
    }

    #[test]
    fn every_scope_guard_removes_positive_at_all_three_boundaries() {
        for guard in [
            "missing",
            "instance",
            "generation",
            "turn",
            "request",
            "item",
            "thread",
            "native_turn",
            "revision",
            "action_revision",
            "mode",
            "attestation",
            "schema",
            "local",
            "effects",
            "action",
            "kind",
            "truncated",
            "incomplete",
            "refusal",
            "choice",
            "tool",
            "field",
            "oversized",
        ] {
            let mut r = qualified();
            assert_eq!(evaluate(&r), Some("allow"));
            match guard {
                "missing" => r.evidence = None,
                "instance" => r.key.instance += 1,
                "generation" => r.key.generation += 1,
                "turn" => r.key.turn += 1,
                "request" => r.key.request.push('x'),
                "item" => {
                    r.key.item = None;
                    r.evidence.as_mut().unwrap().key.item = None;
                }
                "thread" => r.evidence.as_mut().unwrap().thread = Proof::Missing,
                "native_turn" => r.evidence.as_mut().unwrap().native_turn = Proof::Missing,
                "action_revision" => r.evidence.as_mut().unwrap().action_revision = Proof::Missing,
                "revision" => r.evidence.as_mut().unwrap().revision = 0,
                "mode" => r.evidence.as_mut().unwrap().mode = Proof::Proven("full_access".into()),
                "attestation" => r.evidence.as_mut().unwrap().attestation = Proof::Missing,
                "schema" => r.evidence.as_mut().unwrap().closed_schema = Proof::Missing,
                "local" => r.evidence.as_mut().unwrap().local_execution = Proof::Proven(false),
                "effects" => r.evidence.as_mut().unwrap().bounded_effects = Proof::Missing,
                "action" => r.preview["action"]["input"]["file_path"] = json!("/outside/a"),
                "kind" => r.preview["kind"] = json!("plan_exit"),
                "truncated" => r.preview["truncated"] = json!(true),
                "incomplete" => r.preview["preview_complete"] = json!(false),
                "refusal" => r.preview["decisions"] = json!(["allow"]),
                "choice" => r.preview["decisions"] = json!(["allow_for_session", "deny"]),
                "tool" => r.evidence.as_mut().unwrap().action = Action::Unknown,
                "field" => {
                    r.preview["action"]["extra_authority"] = json!(true);
                    r.evidence.as_mut().unwrap().displayed_action = r.preview["action"].clone();
                }
                "oversized" => {
                    r.preview["action"]["input"]["content"] = json!("x".repeat(256 * 1024 + 1));
                    r.evidence.as_mut().unwrap().displayed_action = r.preview["action"].clone();
                }
                _ => unreachable!(),
            }
            assert_eq!(evaluate(&r), None, "{guard}");
            let live = super::super::Live::with_policy(&r, Some("auto_approve".into()));
            let reply = r.reply("allow", None);
            assert!(!live.accepts(&reply), "write/{guard}");
            r.restrict_policy("auto_approve");
            assert!(
                !r.preview["decisions"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("allow")),
                "offer/{guard}"
            );
            assert!(
                super::super::test_pending(r)
                    .validate_reply(json!({"decision":"allow"}).as_object().unwrap())
                    .is_err(),
                "submit/{guard}"
            );
        }
    }

    #[test]
    fn unknown_tools_and_unqualified_native_frames_never_supply_proof() {
        for tool in [
            "Read",
            "Write",
            "Edit",
            "Bash",
            "WebFetch",
            "Task",
            "NotebookEdit",
            "mcp__read",
            "read",
            "Unknown",
        ] {
            let mut r = qualified();
            r.preview["action"]["tool"] = json!(tool);
            r.evidence = Some(Evidence::decode(
                "claude",
                &r.key,
                json!({"threadId":"t","turnId":"u","qualified":true,"_automatic_scope":true}),
                &r.preview,
            ));
            assert_eq!(evaluate(&r), None, "{tool}");
        }
    }
}
