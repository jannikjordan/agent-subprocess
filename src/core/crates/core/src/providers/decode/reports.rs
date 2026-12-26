//! Task reports and capped answers: the text blocks of one Claude answer and
//! the records that change them.

use super::{Decoded, Decoder, EventKind};
use crate::base::failure::Failure;
use crate::run::operation::check_answer_bytes;
use crate::run::reports::{BlockId, Output as ReportOutput, Parser as ReportParser};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};

mod assistant;

pub(in crate::providers) type ClaudeSlot = (usize, usize);

#[derive(Default)]
pub(in crate::providers) struct ClaudeText {
    id: Option<BlockId>,
    source: String,
    shown: String,
    streamed: bool,
    completed: bool,
}

pub(in crate::providers) struct ClaudeOpen {
    index: Option<usize>,
    slot: Option<ClaudeSlot>,
    draft: Option<String>,
    ended: bool,
}

#[derive(Default)]
pub(in crate::providers) struct ClaudeEdit {
    replace: bool,
    record: ReportRecord,
}

#[derive(Clone, Copy)]
pub(in crate::providers) struct ClaudeCompletion {
    slot: ClaudeSlot,
    width: usize,
    text_count: usize,
}

pub(in crate::providers) struct CappedClaudeCompletion {
    message: Option<String>,
    width: usize,
    complete_text: bool,
    text: Vec<(usize, String)>,
}

pub(in crate::providers) struct ClaudeReports {
    parser: ReportParser,
    message: Option<String>,
    open: Option<ClaudeOpen>,
    pub(in crate::providers) messages: HashMap<String, usize>,
    completions: HashMap<[u8; 36], Option<ClaudeCompletion>>,
    capped_completions: HashMap<[u8; 36], CappedClaudeCompletion>,
    pub(in crate::providers) blocks: BTreeMap<ClaudeSlot, ClaudeText>,
    next_group: usize,
    frozen: bool,
    pub(in crate::providers) metadata_bytes: usize,
    source_bytes: usize,
}

impl ClaudeReports {
    pub(in crate::providers) fn new(parser: ReportParser) -> Self {
        Self {
            parser,
            message: None,
            open: None,
            messages: HashMap::new(),
            completions: HashMap::new(),
            capped_completions: HashMap::new(),
            blocks: BTreeMap::new(),
            next_group: 0,
            frozen: false,
            metadata_bytes: 0,
            source_bytes: 0,
        }
    }

    pub(in crate::providers) fn charge_metadata(&mut self, added: usize) -> Result<(), Failure> {
        self.metadata_bytes += added;
        if self.metadata_bytes > crate::run::operation::MAX_ANSWER_BYTES {
            return Err(Failure::protocol(
                "Claude exceeded the answer block metadata limit.",
            ));
        }
        Ok(())
    }

    pub(in crate::providers) fn slot(&mut self, id: Option<BlockId>) -> Result<ClaudeSlot, Failure> {
        let slot = if let Some(id) = &id {
            let group = match self.messages.get(&id.message) {
                Some(&group) => group,
                None => {
                    self.charge_metadata(
                        std::mem::size_of::<(String, usize)>() + id.message.len(),
                    )?;
                    let group = self.next_group;
                    self.next_group += 1;
                    self.messages.insert(id.message.clone(), group);
                    group
                }
            };
            (group, id.index)
        } else {
            let group = self.next_group;
            self.next_group += 1;
            (group, 0)
        };
        if !self.blocks.contains_key(&slot) {
            self.charge_metadata(
                std::mem::size_of::<(ClaudeSlot, ClaudeText)>()
                    + id.as_ref().map_or(0, |id| id.message.len()),
            )?;
            self.blocks.insert(
                slot,
                ClaudeText {
                    id,
                    ..ClaudeText::default()
                },
            );
        }
        Ok(slot)
    }

    pub(in crate::providers) fn charge_source(&mut self, added: usize, replaced: usize) -> Result<(), Failure> {
        let next = self.source_bytes - replaced + added;
        check_answer_bytes(next, crate::run::operation::MAX_ANSWER_BYTES)?;
        self.source_bytes = next;
        Ok(())
    }

    pub(in crate::providers) fn publish(&self, mut edit: ClaudeEdit, record: &mut ReportRecord) {
        if edit.replace {
            edit.record
                .events
                .retain(|part| matches!(part, ReportOutput::Report(_)));
            edit.record.events.push(ReportOutput::Snapshot(
                self.blocks
                    .values()
                    .map(|block| block.shown.as_str())
                    .collect(),
            ));
        }
        record.original_answer_bytes += edit.record.original_answer_bytes;
        record.events.append(&mut edit.record.events);
    }

    pub(in crate::providers) fn apply(&mut self, slot: ClaudeSlot, parts: Vec<ReportOutput>, edit: &mut ClaudeEdit) {
        let tail = self
            .blocks
            .last_key_value()
            .is_some_and(|(key, _)| *key == slot);
        let shown = &mut self.blocks.get_mut(&slot).expect("known block").shown;
        for part in parts {
            match part {
                ReportOutput::Delta(text) => {
                    shown.push_str(&text);
                    edit.replace |= !tail;
                    if !edit.replace {
                        edit.record.events.push(ReportOutput::Delta(text));
                    }
                }
                ReportOutput::Snapshot(text) if *shown != text => {
                    *shown = text;
                    edit.replace = true;
                }
                ReportOutput::Snapshot(_) => {}
                report => edit.record.events.push(report),
            }
        }
    }

    pub(in crate::providers) fn flush(&mut self, edit: &mut ClaudeEdit) {
        let parts = self.parser.interrupt();
        if let Some(open) = &mut self.open
            && let Some(slot) = open.slot
        {
            let draft = open.draft.take().filter(|draft| !draft.is_empty());
            self.apply(slot, parts, edit);
            if let Some(draft) = draft {
                self.blocks
                    .get_mut(&slot)
                    .expect("known block")
                    .source
                    .push_str(&draft);
                self.apply(slot, vec![ReportOutput::Delta(draft)], edit);
            }
        }
    }

    pub(in crate::providers) fn close(&mut self, edit: &mut ClaudeEdit) {
        self.flush(edit);
        self.open = None;
    }

    pub(in crate::providers) fn freeze(&mut self, edit: &mut ClaudeEdit) {
        if !self.frozen {
            self.flush(edit);
            self.frozen = true;
        }
    }

    pub(in crate::providers) fn append(&mut self, text: &str, edit: &mut ClaudeEdit) -> Result<(), Failure> {
        if text.is_empty() {
            return Ok(());
        }
        self.charge_source(text.len(), 0)?;
        if let Some(open) = &mut self.open
            && let Some(slot) = open.slot
        {
            if let Some(draft) = &mut open.draft {
                draft.push_str(text);
                return Ok(());
            }
            let parts = self.parser.append(text)?;
            self.blocks
                .get_mut(&slot)
                .expect("known block")
                .source
                .push_str(text);
            self.apply(slot, parts, edit);
        }
        Ok(())
    }

    pub(in crate::providers) fn start_block(
        &mut self,
        index: Option<usize>,
        text: bool,
        edit: &mut ClaudeEdit,
    ) -> Result<(), Failure> {
        if self.open.as_ref().is_some_and(|open| !open.ended) {
            self.freeze(edit);
        }
        self.close(edit);
        let mut open = ClaudeOpen {
            index,
            slot: None,
            draft: None,
            ended: false,
        };
        if text {
            let id = self
                .message
                .clone()
                .zip(index)
                .map(|(message, index)| BlockId { message, index });
            if id.is_none() {
                self.freeze(edit);
            }
            let slot = self.slot(id.clone())?;
            self.blocks.get_mut(&slot).expect("known block").streamed = true;
            if !self.frozen {
                if self.blocks[&slot].source.is_empty() {
                    self.parser.begin(id);
                } else {
                    // A replay's deltas are provisional until its own completion arrives.
                    open.draft = Some(String::new());
                }
            }
            open.slot = Some(slot);
        }
        self.open = Some(open);
        Ok(())
    }

    pub(in crate::providers) fn stream(
        &mut self,
        event: &Map<String, Value>,
        record: &mut ReportRecord,
        remaining: usize,
    ) -> Result<(), Failure> {
        let mut edit = ClaudeEdit::default();
        let index = event
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        match event.get("type").and_then(Value::as_str) {
            Some("message_start" | "message_stop") => {
                if event["type"] == "message_start"
                    && self.open.as_ref().is_some_and(|open| !open.ended)
                {
                    self.freeze(&mut edit);
                }
                self.close(&mut edit);
                self.message = event
                    .get("message")
                    .filter(|_| event["type"] == "message_start")
                    .and_then(message_id)
                    .map(str::to_owned);
                if self.message.is_none() && event["type"] == "message_start" {
                    self.freeze(&mut edit);
                }
            }
            Some("content_block_start") => {
                let block = event.get("content_block").unwrap_or(&Value::Null);
                let is_text = block["type"] == "text";
                let initial = block["text"].as_str().filter(|_| is_text);
                let bytes = initial.map_or(0, str::len);
                check_answer_bytes(bytes, remaining)?;
                self.start_block(index, is_text, &mut edit)?;
                if let Some(text) = initial {
                    self.append(text, &mut edit)?;
                }
                edit.record.original_answer_bytes = bytes;
            }
            Some("content_block_delta")
                if let Some(delta) = event.get("delta")
                    && delta["type"] == "text_delta"
                    && let Some(text) = delta["text"].as_str() =>
            {
                if self.open.as_ref().is_some_and(|open| {
                    index.is_some() && open.index == index && open.slot.is_none()
                }) {
                    return Ok(());
                }
                check_answer_bytes(text.len(), remaining)?;
                if self
                    .open
                    .as_ref()
                    .is_none_or(|open| open.ended || open.slot.is_none() || open.index != index)
                {
                    self.freeze(&mut edit);
                    self.close(&mut edit);
                    let slot = self.slot(None)?;
                    self.open = Some(ClaudeOpen {
                        index,
                        slot: Some(slot),
                        draft: None,
                        ended: false,
                    });
                }
                self.append(text, &mut edit)?;
                edit.record.original_answer_bytes = text.len();
            }
            Some("content_block_stop") if let Some(open) = &mut self.open => {
                if index.is_some() && open.index == index {
                    open.ended = true;
                    if let Some(slot) = open.slot {
                        let parts = self.parser.complete()?;
                        self.apply(slot, parts, &mut edit);
                    }
                } else {
                    self.freeze(&mut edit);
                    self.close(&mut edit);
                }
            }
            _ => {}
        }
        self.publish(edit, record);
        Ok(())
    }

    pub(in crate::providers) fn interrupt(&mut self) -> Vec<ReportOutput> {
        let mut record = ReportRecord::default();
        let mut edit = ClaudeEdit::default();
        self.close(&mut edit);
        self.publish(edit, &mut record);
        record.events
    }
}

pub(in crate::providers) fn message_id(message: &Value) -> Option<&str> {
    message["id"].as_str().filter(|id| !id.is_empty())
}

pub(in crate::providers) enum ReportAdapter {
    Claude(Box<ClaudeReports>),
    Codex(Box<ReportParser>),
}

/// The ordered updates and source bytes accepted for one native record.
#[derive(Default)]
pub(crate) struct ReportRecord {
    pub(crate) original_answer_bytes: usize,
    pub(crate) events: Vec<ReportOutput>,
}

impl Decoder {
    pub(in crate::providers) fn capped_claude_answer(
        &mut self,
        kind: &str,
        event: &Map<String, Value>,
        remaining: usize,
    ) -> Result<(), Failure> {
        if !self.claude_invocation_record(event, event.get("session_id").and_then(Value::as_str)) {
            return Ok(());
        }
        let answer = self.capped_answer.as_mut().expect("capped Claude run");
        let record = &mut self.report_record;
        if self.terminal {
            if kind == "result" && self.turn_cutoff {
                record.events.extend(answer.interrupt());
            }
            return Ok(());
        }
        if event.get("error").is_some_and(|error| !error.is_null()) {
            return Ok(());
        }
        match kind {
            "stream_event" if let Some(stream) = event.get("event").and_then(Value::as_object) => {
                answer.stream(stream, record, remaining)?;
            }
            "assistant" if event.get("message").is_some_and(|message| message["model"] != "<synthetic>") => {
                answer.assistant(event, record, remaining, true)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(in crate::providers) fn report_event(
        &mut self,
        kind: &str,
        event: &Map<String, Value>,
        decoded: Decoded,
        remaining: usize,
    ) -> Result<Decoded, Failure> {
        let record = &mut self.report_record;
        match self.reports.as_mut().expect("report route") {
            ReportAdapter::Claude(claude) => {
                if kind == "result" {
                    if let Some((EventKind::AnswerSnapshot, raw)) = &decoded {
                        check_answer_bytes(raw.len(), remaining)?;
                        record.original_answer_bytes += raw.len();
                    }
                    record.events.extend(claude.interrupt());
                    if let Some((EventKind::AnswerSnapshot, raw)) = decoded {
                        let text = if claude.frozen {
                            raw
                        } else {
                            claude.parser.strip_aggregate(
                                &raw,
                                claude
                                    .blocks
                                    .values()
                                    .map(|block| (block.id.as_ref(), block.source.as_str())),
                            )
                        };
                        self.text = Some(text.clone());
                        record.events.push(ReportOutput::Snapshot(text));
                    }
                    return Ok(None);
                }
                if !self.terminal && event.get("error").is_none_or(Value::is_null) {
                    match kind {
                        "stream_event"
                            if let Some(stream) = event.get("event").and_then(Value::as_object) =>
                        {
                            claude.stream(stream, record, remaining)?
                        }
                        "assistant" => claude.assistant(event, record, remaining, false)?,
                        _ => {}
                    }
                }
                Ok(decoded.filter(|(kind, _)| *kind != EventKind::AnswerDelta))
            }
            ReportAdapter::Codex(parser) => {
                let bytes = event
                    .get("item")
                    .filter(|item| kind == "item.completed" && item["type"] == "agent_message")
                    .and_then(|item| item["text"].as_str())
                    .map_or(0, str::len);
                check_answer_bytes(bytes, remaining)?;
                let decoded = if let Some((EventKind::AnswerSnapshot, raw)) = decoded {
                    // CodexAuthority already checked the ID, scope and completion.
                    let id = event["item"]["id"]
                        .as_str()
                        .expect("checked assistant item ID");
                    let block = BlockId {
                        message: id.to_owned(),
                        index: 0,
                    };
                    let parts = parser.replace(Some(block), &raw)?;
                    let authority = self.codex_authority.as_mut().expect("report authority");
                    for part in &parts {
                        if let ReportOutput::Snapshot(display) = part {
                            authority.set_display(id, display.clone());
                            self.text = Some(display.clone());
                        }
                    }
                    record.events.extend(parts);
                    None
                } else {
                    decoded
                };
                record.original_answer_bytes += bytes;
                Ok(decoded)
            }
        }
    }
}
