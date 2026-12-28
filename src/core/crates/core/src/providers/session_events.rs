//! Bounded wire fields shared by the interactive provider adapters.

use crate::base::failure::Result;
use crate::session::authority::reports::Speaker;
use crate::session::{ProviderEvent, ProviderEvents};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::hash::{BuildHasher, RandomState};
use std::pin::Pin;

/// What the channel to the driver answers.
type Sent = std::result::Result<(), crate::base::failure::Failure>;

pub(crate) const TEXT: usize = 256 * 1024;
pub(super) const DATA: usize = 1024 * 1024;

/// Native UUIDs for the inputs that a provider can echo.
pub(super) struct PromptIds {
    scope: u64,
    next: u64,
}

impl Default for PromptIds {
    fn default() -> Self {
        Self {
            scope: RandomState::new().hash_one(()),
            next: 0,
        }
    }
}

impl PromptIds {
    /// Give each input its own native UUID for the provider's optional echo.
    pub(super) fn next(&mut self) -> String {
        self.next += 1;
        format!(
            "{:08x}-{:04x}-4{:03x}-8000-{:012x}",
            self.scope >> 32,
            (self.scope >> 16) & 0xffff,
            self.scope & 0xfff,
            self.next
        )
    }
}

#[derive(Default)]
pub(crate) struct TextPrefix {
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

impl TextPrefix {
    pub(crate) fn append(&mut self, text: &str) {
        if !self.truncated {
            let chunk = prefix(text, TEXT - self.text.len());
            self.text.push_str(chunk);
            self.truncated = chunk.len() < text.len();
        }
    }
}

pub(super) fn tool(id: &str, tool: &str, category: &str, status: &str) -> Value {
    json!({"call_id":id,"tool":tool,"category":category,"status":status})
}

pub(super) fn prefix(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(super) fn text_field(data: &mut Value, field: &str, text: &Value) {
    if let Some(text) = text.as_str() {
        let chunk = prefix(text, TEXT);
        data[field] = json!(chunk);
        if chunk.len() < text.len() {
            data["truncated"] = json!(true);
        }
    }
}

// Count the JSON string contents. The caller budgets its quotes separately.
pub(super) fn json_prefix(text: &str, budget: usize) -> (&str, usize) {
    let text = prefix(text, TEXT);
    let mut bytes = 0;
    for (index, ch) in text.char_indices() {
        let cost = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if bytes + cost > budget {
            return (&text[..index], bytes);
        }
        bytes += cost;
    }
    (text, bytes)
}

pub(super) fn tool_text(data: &mut Value, field: &str, text: &str, budget: &mut usize) {
    if let Some(available) = budget.checked_sub(2) {
        let (chunk, bytes) = json_prefix(text, available);
        *budget -= bytes + 2;
        data[field] = json!(chunk);
        if chunk.len() == text.len() {
            return;
        }
    }
    data["truncated"] = json!(true);
}

pub(super) fn tool_value(data: &mut Value, field: &str, value: &Value, budget: &mut usize) {
    struct Budget(usize);
    impl std::io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| std::io::Error::other("Tool data exceeds its wire budget"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut remaining = Budget(*budget);
    if serde_json::to_writer(&mut remaining, value).is_ok() {
        *budget = remaining.0;
        data[field] = value.clone();
    } else {
        data["truncated"] = json!(true);
    }
}

/// What the ledger reports about an execution. It may come after its turn.
pub(super) fn agent_update<'a>(
    events: &'a ProviderEvents,
    turn: u64,
    data: Value,
    follows: bool,
) -> Pin<Box<impl Future<Output = Sent> + 'a>> {
    Box::pin(events.send(ProviderEvent::Agent(turn, data, follows)))
}

/// Whose turn an event is, and of which sub-agent execution.
#[derive(Clone, Copy)]
pub(super) struct Voice<'a> {
    pub(super) turn: u64,
    pub(super) agent: Option<&'a Speaker>,
}

impl From<u64> for Voice<'_> {
    fn from(turn: u64) -> Self {
        Self { turn, agent: None }
    }
}

/// The state of an ended execution, from the status the CLI gives it.
pub(super) fn agent_outcome(status: &Value) -> &'static str {
    match status.as_str() {
        Some("completed") => "completed",
        Some("failed") => "failed",
        _ => "stopped",
    }
}

/// Send an event of the main agent's turn, or of a child execution, which may
/// come after that turn. Boxed: the channel's future is large, and every
/// emitting frame would hold it on its stack.
pub(super) fn emit<'a, 'v>(
    events: &'a ProviderEvents,
    voice: impl Into<Voice<'v>>,
    kind: &'static str,
    mut data: Value,
) -> Pin<Box<impl Future<Output = Sent> + 'a>> {
    let Voice { turn, agent } = voice.into();
    Box::pin(events.send(match agent {
        None => ProviderEvent::Event(turn, kind.to_owned(), data),
        Some(speaker) => {
            speaker.name(&mut data);
            ProviderEvent::Late(turn, kind, data)
        }
    }))
}

pub(super) async fn deltas<'a>(
    events: &ProviderEvents,
    voice: impl Into<Voice<'a>>,
    mut text: &str,
) -> Result<()> {
    let voice = voice.into();
    while !text.is_empty() {
        let chunk = prefix(text, TEXT);
        emit(events, voice, "answer_delta", json!({"text":chunk})).await?;
        text = &text[chunk.len()..];
    }
    Ok(())
}

pub(super) fn file_changes(data: &mut Value, changes: Vec<Value>, remaining: &mut usize) {
    *remaining = remaining.saturating_sub(r#"{"changes":[]}"#.len());
    let mut retained = Vec::new();
    let mut paths = Vec::new();
    let mut combined = TextPrefix::default();
    for mut change in changes {
        let Value::String(diff) = std::mem::replace(&mut change["diff"], json!("")) else {
            return;
        };
        let bytes = change.to_string().len() + usize::from(!retained.is_empty());
        if bytes > *remaining {
            data["truncated"] = json!(true);
            continue;
        }
        *remaining -= bytes;
        paths.push(change["path"].clone());
        if let Some(destination) = change.get("move_path") {
            paths.push(destination.clone());
        }
        if !combined.text.is_empty() && !combined.text.ends_with('\n') {
            combined.append("\n");
        }
        combined.append(&diff);
        retained.push((change, diff));
    }
    let typed = allocate_patch_diffs(retained, remaining, data);
    data["input"] = json!({"changes":typed});
    data["paths"] = json!(paths);
    tool_text(data, "diff", &combined.text, remaining);
    if combined.truncated {
        data["truncated"] = json!(true);
    }
}

fn allocate_patch_diffs(
    mut changes: Vec<(Value, String)>,
    remaining: &mut usize,
    data: &mut Value,
) -> Vec<Value> {
    // Budget all identities first, then fit complete diffs from smallest to largest.
    // The remaining bytes go to prefixes in provider order, which the wire preserves.
    let mut complete = changes
        .iter()
        .enumerate()
        .filter(|(_, (_, diff))| diff.len() <= TEXT)
        .map(|(index, (_, diff))| (json_prefix(diff, usize::MAX).1, index))
        .collect::<Vec<_>>();
    complete.sort_unstable();
    for (bytes, index) in complete {
        if bytes > *remaining {
            break;
        }
        *remaining -= bytes;
        let (change, diff) = &mut changes[index];
        change["diff"] = Value::String(std::mem::take(diff));
    }

    changes
        .into_iter()
        .map(|(mut change, diff)| {
            if !diff.is_empty() {
                let (chunk, bytes) = json_prefix(&diff, *remaining);
                *remaining -= bytes;
                change["diff"] = json!(chunk);
                data["truncated"] = json!(true);
            }
            change
        })
        .collect()
}

pub(super) fn plan<'a>(items: impl IntoIterator<Item = (&'a str, &'a str)>) -> Value {
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut bytes = 0;
    for (text, status) in items {
        let chunk = prefix(text, TEXT);
        let entry = json!({"text":chunk,"status":status});
        bytes += entry.to_string().len() + 1;
        if bytes > DATA {
            truncated = true;
            break;
        }
        truncated |= chunk.len() < text.len();
        entries.push(entry);
    }
    json!({"entries":entries,"truncated":truncated})
}

pub(super) const EXACT_HISTORY_IDS: usize = 256;
const HISTORY_WORDS: usize = 512;

// Remember retired identities even after their active payloads have been dropped.
pub(super) enum IdHistory {
    Exact(HashSet<String>),
    Filtered(IdFilter),
}

impl Default for IdHistory {
    fn default() -> Self {
        Self::Exact(HashSet::new())
    }
}

impl IdHistory {
    pub(super) fn may_contain(&self, id: &str) -> bool {
        match self {
            Self::Exact(ids) => ids.contains(id),
            Self::Filtered(filter) => filter.may_contain(id),
        }
    }

    pub(super) fn remember(&mut self, id: &str) {
        match self {
            Self::Exact(ids) if ids.contains(id) => {}
            Self::Exact(ids) if ids.len() < EXACT_HISTORY_IDS => {
                ids.insert(id.to_owned());
            }
            Self::Exact(ids) => {
                let mut filter = IdFilter::new();
                for previous in ids.drain() {
                    filter.insert(&previous);
                }
                filter.insert(id);
                *self = Self::Filtered(filter);
            }
            Self::Filtered(filter) => filter.insert(id),
        }
    }
}

// The Bloom filter never forgets an ID. Collisions can suppress a valid fallback,
// but cannot allow an incomplete stream to be reported as complete.
pub(super) struct IdFilter {
    pub(super) words: Box<[u64; HISTORY_WORDS]>,
    hash: RandomState,
}

impl IdFilter {
    pub(super) fn new() -> Self {
        #[cfg(debug_assertions)]
        let word = if crate::base::hooks::enabled(crate::base::hooks::SATURATE_ID_FILTER) {
            u64::MAX
        } else {
            0
        };
        #[cfg(not(debug_assertions))]
        let word = 0;
        Self {
            words: Box::new([word; HISTORY_WORDS]),
            hash: RandomState::new(),
        }
    }

    pub(super) fn locations(&self, id: &str) -> [(usize, u64); 3] {
        let hash = self.hash.hash_one(id);
        [0, 16, 32].map(|shift| {
            let bit = ((hash >> shift) as usize) % (HISTORY_WORDS * 64);
            (bit / 64, 1 << (bit % 64))
        })
    }

    fn may_contain(&self, id: &str) -> bool {
        self.locations(id)
            .into_iter()
            .all(|(word, mask)| self.words[word] & mask != 0)
    }

    fn insert(&mut self, id: &str) {
        for (word, mask) in self.locations(id) {
            self.words[word] |= mask;
        }
    }
}
