//! A complete `assistant` record, matched against the blocks it was streamed as.

use crate::providers::decode::TextMember;
use super::{CappedClaudeCompletion, ClaudeCompletion, ClaudeEdit, ClaudeReports, ClaudeSlot, ReportRecord, message_id};
use crate::base::failure::Failure;
use crate::providers::is_session_id;
use crate::run::operation::check_answer_bytes;
use crate::run::reports::{BlockId, Output as ReportOutput};
use serde_json::{Map, Value};

/// What one `assistant` record says, read in place so that the limits are
/// checked before anything is kept.
struct AssistantRecord<'a> {
    message: Option<&'a str>,
    uuid: Option<[u8; 36]>,
    blocks: &'a [Value],
    text_count: usize,
    /// Every text block has its text.
    complete_text: bool,
    bytes: usize,
}

/// The index and text of each text block that has its text.
fn texts(blocks: &[Value]) -> impl Iterator<Item = (usize, &str)> {
    blocks.iter().enumerate().filter_map(|(index, block)| {
        block
            .str_at("text")
            .filter(|_| block["type"] == "text")
            .map(|text| (index, text))
    })
}

impl<'a> AssistantRecord<'a> {
    /// None when the message has no content blocks.
    fn read(event: &'a Map<String, Value>) -> Option<Self> {
        let message = event.get("message").unwrap_or(&Value::Null);
        let blocks = message["content"].as_array()?;
        let text_count = texts(blocks).count();
        Some(Self {
            message: message_id(message),
            uuid: event
                .str_at("uuid")
                .filter(|uuid| is_session_id(uuid))
                .and_then(|uuid| <[u8; 36]>::try_from(uuid.as_bytes()).ok()),
            blocks,
            text_count,
            complete_text: blocks.iter().filter(|block| block["type"] == "text").count()
                == text_count,
            bytes: texts(blocks).map(|(_, text)| text.len()).sum(),
        })
    }

    fn texts(&self) -> impl Iterator<Item = (usize, &'a str)> {
        texts(self.blocks)
    }
}

impl ClaudeReports {
    pub(super) fn assistant(
        &mut self,
        event: &Map<String, Value>,
        record: &mut ReportRecord,
        remaining: usize,
        close_unmatched: bool,
    ) -> Result<(), Failure> {
        let mut edit = ClaudeEdit::default();
        let Some(seen) = AssistantRecord::read(event) else {
            self.freeze(&mut edit);
            self.publish(edit, record);
            return Ok(());
        };
        if close_unmatched
            && let Some(uuid) = seen.uuid
            && self.is_capped_replay(uuid, &seen, remaining)?
        {
            return Ok(());
        }
        check_answer_bytes(seen.bytes, remaining)?;
        edit.record.original_answer_bytes = seen.bytes;
        if !seen.complete_text {
            self.freeze(&mut edit);
        }
        let prior = seen.uuid.and_then(|uuid| self.completions.get(&uuid).copied());
        if let Some(prior) = prior {
            let replay = prior.is_some_and(|prior| self.repeats(prior, &seen));
            self.freeze(&mut edit);
            if replay {
                self.publish(edit, record);
                return Ok(());
            }
        } else if !close_unmatched && let Some(uuid) = seen.uuid {
            self.charge_metadata(std::mem::size_of::<([u8; 36], Option<ClaudeCompletion>)>())?;
            self.completions.insert(uuid, None);
        }
        if seen.text_count == 0 {
            self.publish(edit, record);
            return Ok(());
        }
        let native_index = self
            .open
            .as_ref()
            .filter(|open| open.slot.is_some())
            .and_then(|open| open.index);
        if close_unmatched && seen.blocks.len() == 1 && seen.uuid.is_some() && seen.message != self.message.as_deref()
            && let Some((group, (_, text))) = seen.message
                .and_then(|id| self.messages.get(id).copied())
                .zip(seen.texts().next())
        {
            let mut candidates = self.blocks.range((group, 0)..=(group, usize::MAX))
                .filter(|(_, block)| block.streamed && !block.completed);
            let candidate = candidates.next().map(|(&slot, block)| (slot, block.source.len()));
            if candidates.next().is_some() {
                // There is no native block index on this singleton.
                return Ok(());
            }
            if let Some((slot, previous_bytes)) = candidate {
                // This snapshot completes a closed message. Keep the active
                // message's parser and draft open for its next stream record.
                self.charge_source(text.len(), previous_bytes)?;
                self.complete_block(slot, text, vec![ReportOutput::Snapshot(text.to_owned())], &mut edit);
                self.publish(edit, record);
                return Ok(());
            }
        }
        let associated = prior.is_none() && self.belongs_to_stream(&seen, native_index);
        if !associated {
            self.freeze(&mut edit);
            if close_unmatched {
                // Later deltas cannot amend a block preceding this snapshot.
                self.close(&mut edit);
            }
        }
        let completion = self.replace_blocks(&seen, associated, native_index, &mut edit)?;
        if associated {
            if !close_unmatched && let Some((uuid, slot)) = seen.uuid.zip(completion) {
                self.completions.insert(
                    uuid,
                    Some(ClaudeCompletion {
                        slot,
                        width: seen.blocks.len(),
                        text_count: seen.text_count,
                    }),
                );
            }
            self.close(&mut edit);
        }
        self.publish(edit, record);
        Ok(())
    }

    /// Whether a capped run already took this record; a changed one fails. A
    /// new record is remembered.
    fn is_capped_replay(
        &mut self,
        uuid: [u8; 36],
        seen: &AssistantRecord<'_>,
        remaining: usize,
    ) -> Result<bool, Failure> {
        if let Some(prior) = self.capped_completions.get(&uuid) {
            if prior.complete_text == seen.complete_text
                && prior.message.as_deref() == seen.message && prior.width == seen.blocks.len()
                && prior.text.len() == seen.text_count
                && prior.text.iter().zip(seen.texts()).all(|((stored_index, stored), (index, text))| {
                    *stored_index == index && stored == text
                })
            {
                return Ok(true);
            }
            return Err(Failure::protocol("Claude changed a completed assistant record."));
        }
        check_answer_bytes(seen.bytes, remaining)?;
        self.charge_metadata(
            std::mem::size_of::<([u8; 36], CappedClaudeCompletion)>()
                + seen.message.map_or(0, str::len) + seen.bytes
                + seen.text_count * std::mem::size_of::<(usize, String)>(),
        )?;
        self.capped_completions.insert(uuid, CappedClaudeCompletion {
            message: seen.message.map(str::to_owned),
            width: seen.blocks.len(),
            complete_text: seen.complete_text,
            text: seen.texts().map(|(index, text)| (index, text.to_owned())).collect(),
        });
        Ok(false)
    }

    /// Whether the record says again what `prior` completed.
    fn repeats(&self, prior: ClaudeCompletion, seen: &AssistantRecord<'_>) -> bool {
        seen.complete_text
            && seen.message.and_then(|id| self.messages.get(id)) == Some(&prior.slot.0)
            && seen.blocks.len() == prior.width
            && seen.text_count == prior.text_count
            && seen.texts().all(|(index, text)| {
                let key = if seen.blocks.len() == 1 {
                    prior.slot
                } else {
                    (prior.slot.0, index)
                };
                self.blocks
                    .get(&key)
                    .is_some_and(|block| block.source == text)
            })
    }

    /// Whether the record's blocks are the ones the current stream message opened.
    fn belongs_to_stream(&self, seen: &AssistantRecord<'_>, native_index: Option<usize>) -> bool {
        let singleton = seen.blocks.len() == 1;
        let singleton_index_known = native_index.is_some()
            && self.message.as_deref() == seen.message;
        seen.complete_text
            && seen.message.is_some()
            && self
                .message
                .as_deref()
                .is_none_or(|active| Some(active) == seen.message)
            && seen.uuid.is_some()
            && (!singleton || singleton_index_known)
            && (singleton
                || native_index.is_none_or(|index| seen.texts().any(|(i, _)| i == index)))
    }

    /// Give every text block its final text; returns the first block's slot.
    fn replace_blocks(
        &mut self,
        seen: &AssistantRecord<'_>,
        associated: bool,
        native_index: Option<usize>,
        edit: &mut ClaudeEdit,
    ) -> Result<Option<ClaudeSlot>, Failure> {
        let mut completion = None;
        for (index, text) in seen.texts() {
            let block_id = seen.message.filter(|_| associated).map(|message| BlockId {
                message: message.to_owned(),
                index: if seen.blocks.len() == 1 {
                    native_index.expect("associated singleton")
                } else {
                    index
                },
            });
            let slot = self.slot(block_id.clone())?;
            let draft = self
                .open
                .as_mut()
                .filter(|open| open.slot == Some(slot))
                .and_then(|open| open.draft.take());
            self.charge_source(
                text.len(),
                self.blocks[&slot].source.len() + draft.as_ref().map_or(0, String::len),
            )?;
            let parts = if !self.frozen {
                self.parser.replace(block_id, text)?
            } else {
                vec![ReportOutput::Snapshot(text.to_owned())]
            };
            self.complete_block(slot, text, parts, edit);
            completion.get_or_insert(slot);
        }
        Ok(completion)
    }
}
