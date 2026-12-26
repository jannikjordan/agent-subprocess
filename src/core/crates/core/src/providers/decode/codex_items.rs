//! The lifecycle of Codex turn items, shared by exec records and App Server.

use super::{invalid_record, nonempty_text};
use crate::base::failure::Failure;
use serde_json::{Map, Value};
use std::collections::HashMap;

#[derive(Default)]
pub(in crate::providers) struct CodexScope<'a> {
    pub(in crate::providers) thread: Option<&'a str>,
    pub(in crate::providers) turn: Option<&'a str>,
}

impl<'a> CodexScope<'a> {
    fn read(event: &'a Map<String, Value>) -> Result<Self, Failure> {
        Ok(Self {
            thread: event.get("thread_id").map(nonempty_text).transpose()?,
            turn: event.get("turn_id").map(nonempty_text).transpose()?,
        })
    }

    fn merge(self, other: Self) -> Result<Self, Failure> {
        fn same_id<'a>(
            first: Option<&'a str>,
            second: Option<&'a str>,
        ) -> Result<Option<&'a str>, Failure> {
            match (first, second) {
                (Some(first), Some(second)) if first != second => Err(Failure::protocol(
                    "Codex sent events for conflicting threads or turns.",
                )),
                _ => Ok(first.or(second)),
            }
        }
        Ok(Self {
            thread: same_id(self.thread, other.thread)?,
            turn: same_id(self.turn, other.turn)?,
        })
    }
}

pub(in crate::providers) enum CodexObservation<'a> {
    Other,
    TurnStarted,
    Item {
        id: &'a str,
        assistant: Option<AssistantItem<'a>>,
    },
}

pub(in crate::providers) struct AssistantItem<'a> {
    pub(in crate::providers) phase: Option<&'a str>,
    pub(in crate::providers) completed_text: Option<&'a str>,
}

pub(in crate::providers) struct AssistantCompletion {
    reported_phase: Option<String>,
    pub(in crate::providers) text: String,
    pub(in crate::providers) display: Option<String>,
}

pub(in crate::providers) enum CodexItem {
    Other,
    Assistant {
        phase: Option<String>,
        completion: Option<AssistantCompletion>,
    },
}

/// Both transports use the same item lifecycle. Exec learns IDs from records,
/// while App Server must supply both IDs from the acknowledged turn.
#[derive(Default)]
pub(in crate::providers) struct CodexAuthority {
    pub(in crate::providers) thread: Option<String>,
    pub(in crate::providers) turn: Option<String>,
    pub(in crate::providers) requires_scope: bool,
    pub(in crate::providers) turn_started: bool,
    pub(in crate::providers) has_phase: bool,
    pub(in crate::providers) items: HashMap<String, CodexItem>,
    pub(in crate::providers) item_bytes: usize,
}

impl CodexAuthority {
    pub(in crate::providers) fn acknowledged(thread: &str, turn: &str) -> Result<Self, Failure> {
        if thread.is_empty() || turn.is_empty() {
            return Err(Failure::protocol(
                "Codex acknowledged an empty thread or turn ID.",
            ));
        }
        Ok(Self {
            thread: Some(thread.to_owned()),
            turn: Some(turn.to_owned()),
            requires_scope: true,
            ..Self::default()
        })
    }

    pub(in crate::providers) fn observe(
        &mut self,
        scope: CodexScope<'_>,
        observation: CodexObservation<'_>,
        terminal: bool,
    ) -> Result<bool, Failure> {
        self.adopt_scope(scope)?;
        match observation {
            CodexObservation::TurnStarted => self.begin_turn(terminal),
            CodexObservation::Item { id, assistant } if !id.is_empty() => {
                self.record_item(id, assistant, terminal)
            }
            CodexObservation::Item { .. } => Err(invalid_record()),
            CodexObservation::Other => Ok(false),
        }
    }

    /// Hold every record to the thread and turn seen first.
    fn adopt_scope(&mut self, scope: CodexScope<'_>) -> Result<(), Failure> {
        if self.requires_scope && (scope.thread.is_none() || scope.turn.is_none()) {
            return Err(Failure::protocol(
                "Codex omitted the assistant item's turn scope.",
            ));
        }
        CodexScope {
            thread: self.thread.as_deref(),
            turn: self.turn.as_deref(),
        }
        .merge(CodexScope {
            thread: scope.thread,
            turn: scope.turn,
        })?;
        if self.thread.is_none() {
            self.thread = scope.thread.map(str::to_owned);
        }
        if self.turn.is_none() {
            self.turn = scope.turn.map(str::to_owned);
        }
        Ok(())
    }

    fn begin_turn(&mut self, terminal: bool) -> Result<bool, Failure> {
        if terminal
            || self.turn_started
            || self
                .items
                .values()
                .any(|item| matches!(item, CodexItem::Assistant { .. }))
        {
            return Err(Failure::protocol("Codex started another turn."));
        }
        self.turn_started = true;
        Ok(false)
    }

    /// Track one item through its lifecycle; true for an identical replay.
    fn record_item(
        &mut self,
        id: &str,
        assistant: Option<AssistantItem<'_>>,
        terminal: bool,
    ) -> Result<bool, Failure> {
        let existing = self.items.get(id);
        let mut item_bytes = self.item_bytes;
        let phase = match (existing, &assistant) {
            (Some(CodexItem::Assistant { phase, completion }), Some(item)) => {
                // A completion can inherit a phase for selection, but a
                // replay has to preserve the phase the completion reported.
                if let Some(completion) = completion {
                    if item.phase == completion.reported_phase.as_deref()
                        && item.completed_text == Some(completion.text.as_str())
                    {
                        return Ok(true);
                    }
                    return Err(Failure::protocol(
                        "Codex changed a completed assistant item.",
                    ));
                }
                item_bytes -= phase.as_ref().map_or(0, String::len);
                item.phase.or(phase.as_deref())
            }
            (Some(CodexItem::Other), Some(_)) | (Some(CodexItem::Assistant { .. }), None) => {
                return Err(Failure::protocol(
                    "Codex reused an item ID for another item type.",
                ));
            }
            (_, Some(item)) => item.phase,
            (_, None) => None,
        };
        if terminal && assistant.is_some() {
            return Err(Failure::protocol(
                "Codex sent an assistant item after the turn ended.",
            ));
        }
        // Empty assistant text must not make the identity ledger unbounded.
        if existing.is_none() {
            item_bytes += id.len() + std::mem::size_of::<(String, CodexItem)>();
        }
        let reported_phase = assistant
            .as_ref()
            .filter(|item| item.completed_text.is_some())
            .and_then(|item| item.phase);
        item_bytes += phase.map_or(0, str::len) + reported_phase.map_or(0, str::len);
        if item_bytes > crate::run::operation::MAX_ANSWER_BYTES {
            return Err(Failure::protocol(
                "Codex exceeded the assistant item metadata limit.",
            ));
        }
        self.has_phase |= phase.is_some();
        let item = match assistant {
            Some(item) => CodexItem::Assistant {
                phase: phase.map(str::to_owned),
                completion: item.completed_text.map(|text| AssistantCompletion {
                    reported_phase: reported_phase.map(str::to_owned),
                    text: text.to_owned(),
                    display: None,
                }),
            },
            None => CodexItem::Other,
        };
        self.items.insert(id.to_owned(), item);
        self.item_bytes = item_bytes;
        Ok(false)
    }

    fn final_candidates(&self) -> impl Iterator<Item = Option<&AssistantCompletion>> {
        self.items.values().filter_map(|item| match item {
            CodexItem::Assistant { phase, completion }
                if !self.has_phase || phase.as_deref() == Some("final_answer") =>
            {
                Some(completion.as_ref())
            }
            _ => None,
        })
    }

    pub(in crate::providers) fn final_completion(&self) -> Option<&AssistantCompletion> {
        let mut candidates = self.final_candidates().flatten();
        let answer = candidates.next()?;
        candidates.next().is_none().then_some(answer)
    }

    pub(in crate::providers) fn final_text(&self) -> Option<&str> {
        self.final_completion()
            .map(|completion| completion.text.as_str())
    }

    pub(in crate::providers) fn set_display(&mut self, id: &str, display: String) {
        let Some(CodexItem::Assistant {
            completion: Some(completion),
            ..
        }) = self.items.get_mut(id)
        else {
            return;
        };
        if display != completion.text {
            completion.display = Some(display);
        }
    }
}

/// App Server assistant items on one acknowledged turn, under the exec final-item rule.
pub(crate) struct CodexTurnAnswer(CodexAuthority);

impl CodexTurnAnswer {
    pub(crate) fn new(thread: &str, turn: &str) -> Result<Self, Failure> {
        CodexAuthority::acknowledged(thread, turn).map(Self)
    }

    /// Observe `item/started` or `item/completed`; true for an identical replay.
    pub(crate) fn observe(
        &mut self,
        method: &str,
        params: &Value,
        terminal: bool,
    ) -> Result<bool, Failure> {
        let completed = match method {
            "item/started" => false,
            "item/completed" => true,
            _ => return Ok(false),
        };
        let scope_field = |key| params.get(key).map(nonempty_text).transpose();
        let scope = CodexScope {
            thread: scope_field("threadId")?,
            turn: scope_field("turnId")?,
        };
        let item = params["item"].as_object().ok_or_else(invalid_record)?;
        let assistant = if item.get("type").and_then(Value::as_str) == Some("agentMessage") {
            Some(AssistantItem {
                phase: match item.get("phase") {
                    None | Some(Value::Null) => None,
                    Some(phase)
                        if matches!(phase.as_str(), Some("commentary" | "final_answer")) =>
                    {
                        phase.as_str()
                    }
                    Some(_) => return Err(invalid_record()),
                },
                completed_text: if completed {
                    Some(
                        item.get("text")
                            .and_then(Value::as_str)
                            .ok_or_else(invalid_record)?,
                    )
                } else {
                    None
                },
            })
        } else {
            None
        };
        let observation = match item.get("id") {
            Some(id) => CodexObservation::Item {
                id: nonempty_text(id)?,
                assistant,
            },
            None if assistant.is_none() => CodexObservation::Other,
            None => return Err(invalid_record()),
        };
        self.0.observe(scope, observation, terminal)
    }

    /// Validate a delta and return it if the assistant item can stream to callers.
    pub(crate) fn delta<'a>(
        &self,
        params: &'a Value,
        terminal: bool,
    ) -> Result<Option<(&'a str, &'a str)>, Failure> {
        let id = nonempty_text(&params["itemId"])?;
        let text = params["delta"].as_str().ok_or_else(invalid_record)?;
        if terminal {
            return Err(invalid_record());
        }
        match self.0.items.get(id) {
            Some(CodexItem::Assistant {
                phase,
                completion: None,
            }) => Ok((phase.as_deref() != Some("commentary")).then_some((id, text))),
            Some(CodexItem::Assistant { .. }) => Ok(None),
            _ => Err(Failure::protocol(
                "Codex sent a delta without a matching assistant item.",
            )),
        }
    }

    pub(crate) fn final_text(&self) -> Result<Option<&str>, Failure> {
        if self.0.items.values().any(|item| {
            matches!(
                item,
                CodexItem::Assistant {
                    completion: None,
                    ..
                }
            )
        }) {
            return Err(Failure::protocol(
                "Codex completed the turn with an unfinished assistant item.",
            ));
        }
        let mut candidates = self.0.final_candidates();
        match (candidates.next(), candidates.next()) {
            (None, _) => Ok(None),
            (Some(Some(answer)), None) => Ok(Some(&answer.text)),
            _ => Err(Failure::protocol(
                "Codex completed the turn with an incomplete or ambiguous final answer.",
            )),
        }
    }
}

pub(in crate::providers) fn observe_codex_exec(
    authority: &mut CodexAuthority,
    kind: &str,
    event: &Map<String, Value>,
    terminal: bool,
    turn_scope_from_start: bool,
) -> Result<bool, Failure> {
    let mut scope = CodexScope::read(event)?;
    let observation = match kind {
        "turn.started" => CodexObservation::TurnStarted,
        "item.started" | "item.updated" | "item.completed" => {
            let item = event
                .get("item")
                .and_then(Value::as_object)
                .ok_or_else(invalid_record)?;
            scope = scope.merge(CodexScope::read(item)?)?;
            let assistant = if item.get("type").and_then(Value::as_str) == Some("agent_message") {
                Some(AssistantItem {
                    phase: item.get("phase").map(nonempty_text).transpose()?,
                    completed_text: if kind == "item.completed" {
                        Some(
                            item.get("text")
                                .and_then(Value::as_str)
                                .ok_or_else(invalid_record)?,
                        )
                    } else {
                        None
                    },
                })
            } else {
                None
            };
            match item.get("id") {
                Some(id) => CodexObservation::Item {
                    id: nonempty_text(id)?,
                    assistant,
                },
                None if assistant.is_none() => CodexObservation::Other,
                None => return Err(invalid_record()),
            }
        }
        _ => CodexObservation::Other,
    };
    if turn_scope_from_start && kind != "turn.started"
        && scope.turn.is_some() && authority.turn.is_none()
    {
        return Err(Failure::protocol(
            "Codex supplied a turn ID that was absent from turn.started.",
        ));
    }
    authority.observe(scope, observation, terminal)
}
