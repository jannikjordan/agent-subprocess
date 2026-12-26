//! A complete `assistant` record, matched against the blocks it was streamed as.

use super::{CappedClaudeCompletion, ClaudeCompletion, ClaudeEdit, ClaudeReports, ReportRecord, message_id};
use crate::base::failure::Failure;
use crate::providers::is_session_id;
use crate::run::operation::check_answer_bytes;
use crate::run::reports::{BlockId, Output as ReportOutput};
use serde_json::{Map, Value};

impl ClaudeReports {
    pub(in crate::providers) fn assistant(
        &mut self,
        event: &Map<String, Value>,
        record: &mut ReportRecord,
        remaining: usize,
        close_unmatched: bool,
    ) -> Result<(), Failure> {
        let mut edit = ClaudeEdit::default();
        let message = event.get("message").unwrap_or(&Value::Null);
        let Some(blocks) = message["content"].as_array() else {
            self.freeze(&mut edit);
            self.publish(edit, record);
            return Ok(());
        };
        let text_blocks = || {
            blocks.iter().enumerate().filter_map(|(index, block)| {
                block["text"]
                    .as_str()
                    .filter(|_| block["type"] == "text")
                    .map(|text| (index, text))
            })
        };
        let text_count = text_blocks().count();
        let complete_text = blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .count()
            == text_count;
        let id = message_id(message);
        let uuid = event
            .get("uuid")
            .and_then(Value::as_str)
            .filter(|uuid| is_session_id(uuid))
            .and_then(|uuid| <[u8; 36]>::try_from(uuid.as_bytes()).ok());
        let bytes = text_blocks().map(|(_, text)| text.len()).sum();
        if close_unmatched && let Some(uuid) = uuid {
            if let Some(prior) = self.capped_completions.get(&uuid) {
                if prior.complete_text == complete_text
                    && prior.message.as_deref() == id && prior.width == blocks.len()
                    && prior.text.len() == text_count
                    && prior.text.iter().zip(text_blocks()).all(|((stored_index, stored), (index, text))| {
                        *stored_index == index && stored == text
                    })
                {
                    return Ok(());
                }
                return Err(Failure::protocol("Claude changed a completed assistant record."));
            }
            check_answer_bytes(bytes, remaining)?;
            self.charge_metadata(
                std::mem::size_of::<([u8; 36], CappedClaudeCompletion)>()
                    + id.map_or(0, str::len) + bytes
                    + text_count * std::mem::size_of::<(usize, String)>(),
            )?;
            self.capped_completions.insert(uuid, CappedClaudeCompletion {
                message: id.map(str::to_owned),
                width: blocks.len(),
                complete_text,
                text: text_blocks().map(|(index, text)| (index, text.to_owned())).collect(),
            });
        }
        check_answer_bytes(bytes, remaining)?;
        edit.record.original_answer_bytes = bytes;
        if !complete_text {
            self.freeze(&mut edit);
        }
        let prior = uuid.and_then(|uuid| self.completions.get(&uuid).copied());
        if let Some(prior) = prior {
            let replay = prior.is_some_and(|prior| {
                complete_text
                    && id.and_then(|id| self.messages.get(id)) == Some(&prior.slot.0)
                    && blocks.len() == prior.width
                    && text_count == prior.text_count
                    && text_blocks().all(|(index, text)| {
                        let key = if blocks.len() == 1 {
                            prior.slot
                        } else {
                            (prior.slot.0, index)
                        };
                        self.blocks
                            .get(&key)
                            .is_some_and(|block| block.source == text)
                    })
            });
            self.freeze(&mut edit);
            if replay {
                self.publish(edit, record);
                return Ok(());
            }
        } else if !close_unmatched && let Some(uuid) = uuid {
            self.charge_metadata(std::mem::size_of::<([u8; 36], Option<ClaudeCompletion>)>())?;
            self.completions.insert(uuid, None);
        }
        if text_count == 0 {
            self.publish(edit, record);
            return Ok(());
        }
        let native_index = self
            .open
            .as_ref()
            .filter(|open| open.slot.is_some())
            .and_then(|open| open.index);
        let singleton = blocks.len() == 1;
        if close_unmatched && singleton && uuid.is_some() && id != self.message.as_deref()
            && let Some((group, (_, text))) = id.and_then(|id| self.messages.get(id).copied())
                .zip(text_blocks().next())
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
                let block = self.blocks.get_mut(&slot).expect("known block");
                block.source = text.to_owned();
                block.completed = true;
                self.apply(slot, vec![ReportOutput::Snapshot(text.to_owned())], &mut edit);
                self.publish(edit, record);
                return Ok(());
            }
        }
        let singleton_index_known = native_index.is_some()
            && self.message.as_deref() == id;
        let associated = complete_text
            && id.is_some()
            && self
                .message
                .as_deref()
                .is_none_or(|active| Some(active) == id)
            && uuid.is_some()
            && prior.is_none()
            && (!singleton || singleton_index_known)
            && (singleton
                || native_index.is_none_or(|index| text_blocks().any(|(i, _)| i == index)));
        if !associated {
            self.freeze(&mut edit);
            if close_unmatched {
                // Later deltas cannot amend a block preceding this snapshot.
                self.close(&mut edit);
            }
        }
        let mut completion = None;
        for (index, text) in text_blocks() {
            let block_id = id.filter(|_| associated).map(|message| BlockId {
                message: message.to_owned(),
                index: if singleton {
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
            let block = self.blocks.get_mut(&slot).expect("known block");
            block.source = text.to_owned();
            block.completed = true;
            self.apply(slot, parts, &mut edit);
            completion.get_or_insert(slot);
        }
        if associated {
            if !close_unmatched && let Some((uuid, slot)) = uuid.zip(completion) {
                self.completions.insert(
                    uuid,
                    Some(ClaudeCompletion {
                        slot,
                        width: blocks.len(),
                        text_count,
                    }),
                );
            }
            self.close(&mut edit);
        }
        self.publish(edit, record);
        Ok(())
    }
}
