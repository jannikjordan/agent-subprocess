//! Configured one-turn answers: bound to one thread and turn, with the exec final-item rule.

use crate::failure::{Failure, Result};
use crate::operation::MAX_ANSWER_BYTES;
use crate::providers::CodexTurnAnswer;
use crate::providers::session_events::{deltas, emit};
use crate::session::ProviderEvents;
use serde_json::{Value, json};

pub(super) struct Answer {
    items: CodexTurnAnswer,
    deltas: bool,
    shown: Option<String>,
    bytes: usize,
}

impl Answer {
    pub fn new(thread: &str, turn: &str, deltas: bool) -> Result<Self> {
        Ok(Self {
            items: CodexTurnAnswer::new(thread, turn)?,
            deltas,
            shown: None,
            bytes: 0,
        })
    }

    /// Consume assistant notifications already bound to this thread and turn.
    /// Tool items return false so the shared projection still reports them.
    pub async fn notification(
        &mut self,
        turn: u64,
        method: &str,
        params: &Value,
        events: &ProviderEvents,
        terminal: bool,
    ) -> Result<bool> {
        match method {
            "item/agentMessage/delta" => {
                let item = params["itemId"]
                    .as_str()
                    .filter(|id| self.items.streaming(id));
                if let (true, Some(item), Some(text)) =
                    (self.deltas, item, params["delta"].as_str())
                {
                    if self.shown.as_deref() != Some(item) {
                        // A new message replaces the display instead of extending the last one.
                        if self.shown.is_some() {
                            emit(events, turn, "answer_snapshot", json!({"text":""})).await?;
                        }
                        self.shown = Some(item.to_owned());
                    }
                    deltas(events, turn, text).await?;
                }
                Ok(true)
            }
            "item/started" | "item/completed" => {
                let replay = self.items.observe(method, params, terminal)?;
                let assistant = params["item"]["type"] == "agentMessage";
                if assistant && method == "item/completed" && !replay {
                    self.bytes += params["item"]["text"].as_str().map_or(0, str::len);
                    if self.bytes > MAX_ANSWER_BYTES {
                        return Err(
                            Failure::protocol("Codex exceeded the assistant text limit.").into(),
                        );
                    }
                }
                Ok(assistant)
            }
            _ => Ok(false),
        }
    }

    /// Publish the authoritative final answer of a successfully completed turn.
    pub async fn complete(&self, turn: u64, events: &ProviderEvents) -> Result<()> {
        let text = self
            .items
            .final_text()
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| {
                Failure::protocol("Codex completed the turn without one final answer.")
            })?;
        emit(events, turn, "answer_snapshot", json!({"text":text})).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::ProviderEvent;

    fn item(
        method: &str,
        id: &str,
        kind: &str,
        phase: Option<&str>,
        text: &str,
    ) -> (String, Value) {
        let mut item = json!({"type":kind,"id":id,"text":text});
        if let Some(phase) = phase {
            item["phase"] = json!(phase);
        }
        (
            method.to_owned(),
            json!({"threadId":"t","turnId":"u","item":item}),
        )
    }

    fn delta(id: &str, text: &str) -> (String, Value) {
        (
            "item/agentMessage/delta".to_owned(),
            json!({"threadId":"t","turnId":"u","itemId":id,"delta":text}),
        )
    }

    /// Feed notifications to a delta-enabled answer and return the published text events.
    async fn project(frames: Vec<(String, Value)>) -> Vec<(String, String)> {
        let (events, mut received) = ProviderEvents::for_test();
        let mut answer = Answer::new("t", "u", true).unwrap();
        for (method, params) in frames {
            answer
                .notification(1, &method, &params, &events, false)
                .await
                .unwrap();
        }
        let mut published = Vec::new();
        while let Ok(ProviderEvent::Event(_, kind, data)) = received.try_recv() {
            published.push((kind, data["text"].as_str().unwrap().to_owned()));
        }
        published
    }

    fn texts(published: &[(String, String)]) -> Vec<(&str, &str)> {
        published
            .iter()
            .map(|(k, t)| (k.as_str(), t.as_str()))
            .collect()
    }

    #[tokio::test]
    async fn deltas_reset_at_a_message_boundary_and_keep_split_characters() {
        let published = project(vec![
            item("item/started", "a", "agentMessage", None, ""),
            delta("a", "Dra"),
            item("item/completed", "a", "agentMessage", None, "Draft"),
            item("item/started", "b", "agentMessage", None, ""),
            // One crab split across two deltas still arrives as one character.
            delta("b", "\u{1f980}"),
            delta("b", " ok"),
        ])
        .await;
        assert_eq!(
            texts(&published),
            [
                ("answer_delta", "Dra"),
                ("answer_snapshot", ""),
                ("answer_delta", "\u{1f980}"),
                ("answer_delta", " ok")
            ]
        );
    }

    #[tokio::test]
    async fn only_open_non_commentary_assistant_items_stream() {
        let published = project(vec![
            item("item/started", "c", "agentMessage", Some("commentary"), ""),
            delta("c", "thinking aloud"),
            item("item/started", "r", "reasoning", None, ""),
            delta("r", "reasoning text"),
            delta("unknown", "never started"),
            item(
                "item/started",
                "f",
                "agentMessage",
                Some("final_answer"),
                "",
            ),
            item(
                "item/completed",
                "f",
                "agentMessage",
                Some("final_answer"),
                "Done",
            ),
            delta("f", "late"),
        ])
        .await;
        assert!(published.is_empty(), "{published:?}");
    }

    #[tokio::test]
    async fn ordinary_configured_runs_never_forward_deltas() {
        let (events, mut received) = ProviderEvents::for_test();
        let mut answer = Answer::new("t", "u", false).unwrap();
        for (method, params) in [
            item("item/started", "a", "agentMessage", None, ""),
            delta("a", "x"),
        ] {
            assert!(
                answer
                    .notification(1, &method, &params, &events, false)
                    .await
                    .unwrap()
            );
        }
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn assistant_text_is_bounded_and_tool_items_pass_through() {
        let (events, _) = ProviderEvents::for_test();
        let mut answer = Answer::new("t", "u", false).unwrap();
        let (method, params) = item("item/completed", "tool", "commandExecution", None, "");
        assert!(
            !answer
                .notification(1, &method, &params, &events, false)
                .await
                .unwrap()
        );
        let large = "x".repeat(MAX_ANSWER_BYTES / 2 + 1);
        let (method, first) = item("item/completed", "a", "agentMessage", None, &large);
        assert!(
            answer
                .notification(1, &method, &first, &events, false)
                .await
                .is_ok()
        );
        // An identical replay is not charged twice.
        assert!(
            answer
                .notification(1, &method, &first, &events, false)
                .await
                .is_ok()
        );
        let (method, second) = item("item/completed", "b", "agentMessage", None, &large);
        assert!(
            answer
                .notification(1, &method, &second, &events, false)
                .await
                .is_err()
        );
    }
}
