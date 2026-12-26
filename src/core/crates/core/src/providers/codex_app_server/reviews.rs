use super::rpc::Message;
use crate::wire::protocol::is_wire_id;
use crate::providers::session_events::prefix;
use crate::session::{ProviderEvent, approval};
use serde_json::{Value, json};
use std::collections::{HashMap, hash_map::Entry};

const REVIEW_LIMIT: usize = 1024;
const DRAIN_LIMIT: usize = REVIEW_LIMIT + 128;
const ACTION_BYTES: usize = 2 * 1024 * 1024;
const WARNING_BYTES: usize = 4096;
const STARTED: &str = "approval_review_started";
const COMPLETED: &str = "approval_review_completed";
pub(super) const WARNING: &str = "guardianWarning";

#[derive(Default)]
pub(super) struct Reviews {
    entries: HashMap<String, Review>,
    action_bytes: usize,
}

struct Review {
    number: usize,
    target: Option<String>,
    // Settled and suppressed reviews reserve their identities for the turn.
    start: Option<Start>,
}

struct Start {
    action: Value,
    bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Started,
    Completed,
}

impl Phase {
    pub(super) fn from_method(method: &str) -> Option<Self> {
        match method {
            "item/autoApprovalReview/started" => Some(Self::Started),
            "item/autoApprovalReview/completed" => Some(Self::Completed),
            _ => None,
        }
    }

    pub(super) fn keep_early(self, params: &Value, queued: &[Message]) -> bool {
        let Some(notice) = Notice::parse(self, params) else {
            return false;
        };
        // Include the provisional native turn so a foreign frame cannot suppress
        // a matching one. Keep conflicting actions for confirmed-turn validation.
        !queued.iter().any(|message| {
            matches!(message,
                Message::Notification { method, params: Some(old) }
                    if Self::from_method(method) == Some(self)
                        && old["turnId"] == params["turnId"]
                        && old["reviewId"] == notice.id
                        && old["targetItemId"].as_str() == notice.target
                        && &old["action"] == notice.action
                        && old["review"]["status"] == params["review"]["status"]
            )
        })
    }
}

struct Notice<'a> {
    id: &'a str,
    target: Option<&'a str>,
    action: &'a Value,
    status: Option<&'static str>,
}

impl<'a> Notice<'a> {
    fn parse(phase: Phase, params: &'a Value) -> Option<Self> {
        let id = params["reviewId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 128)?;
        params["turnId"].as_str().filter(|id| is_wire_id(id))?;
        let target = match &params["targetItemId"] {
            Value::Null => None,
            Value::String(id) if is_wire_id(id) => Some(id.as_str()),
            _ => return None,
        };
        params["startedAtMs"].as_i64()?;
        let action = &params["action"];
        if !valid_action(action) {
            return None;
        }
        let status = match (phase, params["review"]["status"].as_str()) {
            (Phase::Started, Some("inProgress")) => None,
            (Phase::Completed, Some(status)) => {
                params["completedAtMs"].as_i64()?;
                if params["decisionSource"] != "agent" {
                    return None;
                }
                Some(match status {
                    "approved" => "approved",
                    "denied" => "denied",
                    "aborted" => "aborted",
                    "timedOut" => "timed_out",
                    _ => return None,
                })
            }
            _ => return None,
        };
        Some(Self {
            id,
            target,
            action,
            status,
        })
    }
}

// Compare the entire validated action, including every field that can
// distinguish targets sharing a native item ID.
fn valid_action(action: &Value) -> bool {
    let kind = action["type"].as_str();
    let source = || matches!(action["source"].as_str(), Some("shell" | "unifiedExec"));
    let strings = |value: &Value| approval::array(value, Value::is_string);
    let (required, optional): (&[&str], &[&str]) = match kind {
        Some("command") if source() => (&["source", "command", "cwd"], &[]),
        Some("execve") if source() && strings(&action["argv"]) => {
            (&["source", "program", "cwd"], &[])
        }
        Some("writeStdin") => (&["approvalId", "processId", "stdin", "cwd"], &[]),
        Some("applyPatch") if strings(&action["files"]) => (&["cwd"], &[]),
        Some("networkAccess")
            if approval::valid_network_action(action)
                && action["port"]
                    .as_u64()
                    .is_some_and(|port| u16::try_from(port).is_ok()) =>
        {
            (&["target", "host", "protocol"], &[])
        }
        Some("mcpToolCall") => (
            &["server", "toolName"],
            &["connectorId", "connectorName", "toolTitle"],
        ),
        Some("requestPermissions")
            if super::approvals::valid_permissions(&action["permissions"]) =>
        {
            (&[], &["reason"])
        }
        _ => return false,
    };
    required.iter().all(|key| action[*key].is_string())
        && action.as_object().is_some_and(|fields| {
            fields.iter().all(|(key, value)| {
                required.contains(&key.as_str())
                    || (optional.contains(&key.as_str()) && (value.is_null() || value.is_string()))
                    || matches!(
                        (kind, key.as_str()),
                        (_, "type")
                            | (Some("execve"), "argv")
                            | (Some("applyPatch"), "files")
                            | (Some("networkAccess"), "port")
                            | (Some("requestPermissions"), "permissions")
                    )
            })
        })
}

impl Reviews {
    // The adapter supplies the confirmed native thread and turn. The ledger
    // releases action bytes on completion and retains identities for replay checks.
    pub(super) fn project(
        &mut self,
        generation: u64,
        turn: u64,
        phase: Phase,
        params: &Value,
    ) -> Option<ProviderEvent> {
        let count = self.entries.len();
        if count == DRAIN_LIMIT {
            return None;
        }
        let Notice {
            id,
            target,
            action,
            status,
        } = Notice::parse(phase, params)?;
        let number = match self.entries.entry(id.to_owned()) {
            Entry::Occupied(entry) => {
                let review = entry.into_mut();
                if status.is_none() || review.target.as_deref() != target {
                    return None;
                }
                let start = review
                    .start
                    .as_ref()
                    .filter(|start| &start.action == action)?;
                self.action_bytes -= start.bytes;
                review.start = None;
                review.number
            }
            Entry::Vacant(entry) => {
                let number = count + 1;
                if count >= REVIEW_LIMIT {
                    // Reserve space to count distinct verdicts during interrupt
                    // drain. Exhaustion closes the session at a known cutoff.
                    status?;
                    entry.insert(Review {
                        number,
                        target: target.map(str::to_owned),
                        start: None,
                    });
                    return Some(ProviderEvent::DroppedRequiredEvent(
                        turn,
                        COMPLETED,
                        number == DRAIN_LIMIT,
                    ));
                }
                let start = if status.is_none() {
                    let bytes = action.to_string().len();
                    if self.action_bytes + bytes <= ACTION_BYTES {
                        self.action_bytes += bytes;
                        Some(Start {
                            action: action.clone(),
                            bytes,
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                let publish = status.is_some() || start.is_some();
                // An over-budget start must keep its binding so nobody can
                // present a completion for that ID as a standalone verdict.
                entry.insert(Review {
                    number,
                    target: target.map(str::to_owned),
                    start,
                });
                if !publish {
                    return None;
                }
                number
            }
        };
        let mut data =
            json!({"review_id":format!("{generation}:{turn}:{number}"),"call_id":target});
        let kind = if let Some(status) = status {
            data["status"] = json!(status);
            COMPLETED
        } else {
            STARTED
        };
        Some(ProviderEvent::Event(turn, kind.into(), data))
    }
}

pub(super) fn warning(params: &Value) -> Option<Value> {
    let message = params["message"].as_str()?;
    Some(json!({"reason":"guardian_warning", "message":prefix(message, WARNING_BYTES)}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_history_counts_distinct_drained_verdicts_until_explicit_cutoff() {
        let mut reviews = Reviews::default();
        let mut params = json!({
            "reviewId":"first", "turnId":"turn-1", "review":{"status":"inProgress"},
            "action":{"type":"command","command":"printf notes","source":"shell","cwd":"/work"},
            "startedAtMs":1,
        });
        assert!(reviews.project(1, 1, Phase::Started, &params).is_some());
        params["review"]["status"] = json!("denied");
        params["completedAtMs"] = json!(2);
        params["decisionSource"] = json!("agent");
        for id in 1..DRAIN_LIMIT {
            params["reviewId"] = json!(id.to_string());
            let event = reviews.project(1, 1, Phase::Completed, &params);
            if id < REVIEW_LIMIT {
                assert!(matches!(event, Some(ProviderEvent::Event(..))));
            } else {
                assert!(
                    matches!(event, Some(ProviderEvent::DroppedRequiredEvent(1, COMPLETED, stop))
                    if stop == (id + 1 == DRAIN_LIMIT))
                );
                assert!(reviews.project(1, 1, Phase::Completed, &params).is_none());
            }
        }
        assert_eq!(reviews.entries.len(), DRAIN_LIMIT);
        params["reviewId"] = json!("past-cutoff");
        assert!(reviews.project(1, 1, Phase::Completed, &params).is_none());
    }
}
