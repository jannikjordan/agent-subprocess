//! Extract provisional reports from identified primary answer blocks.

use crate::base::exact_json::{ExactValue, Payload, Scalar, ScalarKind};
use crate::base::failure::Failure;
use serde::ser::{Serialize, SerializeStruct, Serializer};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const PREFIX: &str = "@@report ";
const MAX_TYPES: usize = 16;
const MAX_FIELDS: usize = 16;
const MAX_NAME_BYTES: usize = 64;
const MAX_STRING_BYTES: usize = 1024;
const MAX_MARKER_BYTES: usize = 4096;
const MAX_OCCURRENCES: usize = 4096;

type Members = HashMap<String, ExactValue>;
type Fields = BTreeMap<String, ScalarKind>;

pub(crate) struct ReportSpec(BTreeMap<String, Fields>);

impl ReportSpec {
    /// Compile the raw opt-in value before a provider is selected.
    pub(crate) fn read(input: &[u8]) -> Result<Self, Failure> {
        Self::compile(input).ok_or_else(|| {
            Failure::new(
                "invalid_request",
                "The task report specification is invalid.",
            )
        })
    }

    fn definitions(&self) -> String {
        let definitions: BTreeMap<_, BTreeMap<_, _>> = self
            .0
            .iter()
            .map(|(name, fields)| {
                let fields = fields
                    .iter()
                    .map(|(key, kind)| {
                        (
                            key,
                            match kind {
                                ScalarKind::String => "string",
                                ScalarKind::Number => "number",
                                ScalarKind::Integer => "integer",
                                ScalarKind::Boolean => "boolean",
                                ScalarKind::Null => unreachable!("checked report field type"),
                            },
                        )
                    })
                    .collect();
                (name, fields)
            })
            .collect();
        serde_json::to_string(&definitions).expect("serializable report definitions")
    }

    /// Render only the validated identifiers and field types into the fixed instruction.
    pub(crate) fn instruction(&self) -> String {
        format!(
            "You may report a completed milestone in your primary answer. Put each report on \
             its own line outside code fences, starting in column one with {PREFIX}followed by \
             one JSON object with exactly name and fields. Use a declared name and exactly its \
             required fields and types. Use JSON numbers for number and integer, JSON booleans \
             for boolean, and strings of at most 1024 UTF-8 bytes for string. Keep the line within \
             4096 UTF-8 bytes. Also provide a normal prose answer. Declared names and fields: {}",
            self.definitions(),
        )
    }

    /// Show Claude the exact line shape and place it before the final answer.
    pub(crate) fn claude_instruction(&self) -> String {
        let (name, fields) = self.0.first_key_value().expect("checked report types");
        let fields: BTreeMap<_, _> = fields.iter().map(|(key, kind)| {
            let value = match kind {
                ScalarKind::String => serde_json::json!("example"),
                ScalarKind::Number => serde_json::json!(1.5),
                ScalarKind::Integer => serde_json::json!(1),
                ScalarKind::Boolean => serde_json::json!(true),
                ScalarKind::Null => unreachable!("checked report field type"),
            };
            (key, value)
        }).collect();
        let example = serde_json::json!({"name": name, "fields": fields});
        format!(
            "As soon as you complete a declared milestone, emit its report before the final \
             answer. Put it on a separate line outside code fences, starting in column one. \
             Follow this example's format using the actual field values:\n{PREFIX}{example}\n\
             Use exactly name and fields with the declared types. Keep strings within 1024 \
             UTF-8 bytes and the line within 4096 UTF-8 bytes. Report completed milestones \
             and give a normal prose answer. Declared names and fields: {}",
            self.definitions(),
        )
    }

    fn compile(input: &[u8]) -> Option<Self> {
        let mut root = members(Payload::read(input, input.len()).ok()?.value)?;
        let ExactValue::Array(definitions) = root.remove("reports")? else {
            return None;
        };
        if !root.is_empty() || !(1..=MAX_TYPES).contains(&definitions.len()) {
            return None;
        }
        let mut types = BTreeMap::new();
        for definition in definitions {
            let (name, fields) = named_fields(definition)?;
            if !valid_name(&name) || !(1..=MAX_FIELDS).contains(&fields.len()) {
                return None;
            }
            let mut declared = BTreeMap::new();
            for (key, value) in fields {
                let kind = ScalarKind::from_name(value.as_str()?)?;
                if !valid_name(&key) || matches!(kind, ScalarKind::Null) {
                    return None;
                }
                declared.insert(key, kind);
            }
            if types.insert(name, declared).is_some() {
                return None;
            }
        }
        Some(Self(types))
    }

    fn parse_marker(&self, line: &str) -> Option<TaskReport> {
        let json = line.strip_prefix(PREFIX)?;
        let (name, fields) =
            named_fields(Payload::read(json.as_bytes(), MAX_MARKER_BYTES).ok()?.value)?;
        let declared = self.0.get(&name)?;
        if fields.len() != declared.len() {
            return None;
        }
        let mut accepted = BTreeMap::new();
        for (key, value) in fields {
            let ExactValue::Scalar(scalar) = value else {
                return None;
            };
            if !declared.get(&key)?.matches(&scalar)
                || matches!(&scalar, Scalar::String(text) if text.len() > MAX_STRING_BYTES)
            {
                return None;
            }
            accepted.insert(key, scalar);
        }
        Some(TaskReport {
            name,
            fields: accepted,
        })
    }
}

fn members(value: ExactValue) -> Option<Members> {
    match value {
        ExactValue::Object(object) => Some(object.fields),
        _ => None,
    }
}

fn named_fields(value: ExactValue) -> Option<(String, Members)> {
    let mut object = members(value)?;
    if object.len() != 2 {
        return None;
    }
    let ExactValue::Scalar(Scalar::String(name)) = object.remove("name")? else {
        return None;
    };
    Some((name, members(object.remove("fields")?)?))
}

fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES
        && name.as_bytes().split_first().is_some_and(|(first, rest)| {
            first.is_ascii_alphabetic()
                && rest
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        })
}

/// Compare decoded keys and scalars, including exact decimal equality.
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct TaskReport {
    name: String,
    fields: BTreeMap<String, Scalar>,
}

// Written by hand: the standalone core builds without serde's derive feature.
impl Serialize for TaskReport {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut report = serializer.serialize_struct("TaskReport", 2)?;
        report.serialize_field("name", &self.name)?;
        report.serialize_field("fields", &self.fields)?;
        report.end()
    }
}

/// A provider-attested primary message and its text block.
#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct BlockId {
    pub(crate) message: String,
    pub(crate) index: usize,
}

pub(crate) enum Output {
    Delta(String),
    Report(TaskReport),
    Snapshot(String),
}

type Occurrence = (usize, TaskReport);

struct Replay {
    // The key survives corrections for replay deduplication. The value records
    // whether the occurrence still belongs to the latest block.
    blocks: HashMap<BlockId, BTreeMap<Occurrence, bool>>,
    bytes_left: usize,
    count: usize,
}

impl Replay {
    fn batch(
        &mut self,
        block: &BlockId,
        replace: bool,
        collect: impl FnOnce(&mut ReplayBatch<'_>) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let seen = self.blocks.get(block);
        let mut batch = ReplayBatch {
            seen,
            new: BTreeSet::new(),
            repeated: Vec::new(),
            identity_bytes: if seen.is_none() {
                block.message.len()
            } else {
                0
            },
            bytes_left: self.bytes_left,
            slots_left: MAX_OCCURRENCES - self.count,
        };
        collect(&mut batch)?;
        // A failed call never returns its reports, so it must leave no replay history.
        let ReplayBatch {
            new,
            repeated,
            bytes_left,
            ..
        } = batch;
        self.bytes_left = bytes_left;
        self.count += new.len();
        if let Some(seen) = self.blocks.get_mut(block) {
            if replace {
                seen.values_mut().for_each(|present| *present = false);
            }
            seen.extend(new.into_iter().chain(repeated).map(|key| (key, true)));
        } else if !new.is_empty() {
            self.blocks.insert(
                block.clone(),
                new.into_iter().map(|key| (key, true)).collect(),
            );
        }
        Ok(())
    }
}

struct ReplayBatch<'a> {
    seen: Option<&'a BTreeMap<Occurrence, bool>>,
    new: BTreeSet<Occurrence>,
    repeated: Vec<Occurrence>,
    identity_bytes: usize,
    bytes_left: usize,
    slots_left: usize,
}

impl ReplayBatch<'_> {
    fn record(
        &mut self,
        offset: usize,
        marker_bytes: usize,
        report: TaskReport,
    ) -> Result<Option<TaskReport>, Failure> {
        let occurrence = (offset, report);
        if self.seen.is_some_and(|seen| seen.contains_key(&occurrence)) {
            self.repeated.push(occurrence);
            return Ok(None);
        }
        if self.new.contains(&occurrence) {
            return Ok(None);
        }
        // Meter the source spelling as an upper bound on retained variable
        // payload bytes. Block identities have their own variable byte cost.
        let charge = marker_bytes.saturating_add(std::mem::take(&mut self.identity_bytes));
        if self.slots_left == 0 || charge > self.bytes_left {
            return Err(Failure::protocol(
                "The CLI exceeded the task report replay limit.",
            ));
        }
        self.slots_left -= 1;
        self.bytes_left -= charge;
        let emitted = occurrence.1.clone();
        self.new.insert(occurrence);
        Ok(Some(emitted))
    }
}

/// One run's optional reporting parser and replay history.
pub(crate) struct Parser {
    spec: Option<ReportSpec>,
    active: Option<(BlockId, Block)>,
    replay: Replay,
}

impl Parser {
    /// Use the run's answer byte budget for retained replay data as well.
    pub(crate) fn new(spec: Option<ReportSpec>, answer_budget: usize) -> Self {
        Self {
            spec,
            active: None,
            replay: Replay {
                blocks: HashMap::new(),
                bytes_left: answer_budget,
                count: 0,
            },
        }
    }

    /// Start an independent block, flushing any unconfirmed line as prose.
    pub(crate) fn begin(&mut self, id: Option<BlockId>) -> Vec<Output> {
        let output = self.interrupt();
        if self.spec.is_some() {
            if let Some(history) = id.as_ref().and_then(|id| self.replay.blocks.get_mut(id)) {
                history.values_mut().for_each(|present| *present = false);
            }
            self.active = id.map(|id| (id, Block::new()));
        }
        output
    }

    /// Consume decoded text. Ordinary text is available immediately.
    pub(crate) fn append(&mut self, text: &str) -> Result<Vec<Output>, Failure> {
        let mut output = Vec::new();
        if let (Some(spec), Some((id, block))) = (&self.spec, &mut self.active) {
            if text.contains('\n') {
                // Only a finished line can fail. Stage the block alongside its reports.
                let mut next = block.clone();
                self.replay.batch(id, false, |batch| {
                    next.append(
                        text,
                        spec,
                        &mut |a, b, c| batch.record(a, b, c),
                        &mut output,
                    )
                })?;
                *block = next;
            } else {
                block.fragment(text, &mut output);
            }
        } else {
            delta(&mut output, text);
        }
        Ok(output)
    }

    /// A confirmed block end can finish a marker without a newline.
    pub(crate) fn complete(&mut self) -> Result<Vec<Output>, Failure> {
        let mut output = Vec::new();
        if let (Some(spec), Some((id, block))) = (&self.spec, self.active.take()) {
            self.replay.batch(&id, false, |batch| {
                block.complete(spec, &mut |a, b, c| batch.record(a, b, c), &mut output)
            })?;
        }
        Ok(output)
    }

    /// Flush pending prose when a stop or boundary leaves a line unconfirmed.
    pub(crate) fn interrupt(&mut self) -> Vec<Output> {
        let mut output = Vec::new();
        if let Some((_, mut block)) = self.active.take() {
            block.line.flush(&mut output);
        }
        output
    }

    /// Reconcile an authoritative block snapshot from its original byte zero.
    pub(crate) fn replace(
        &mut self,
        id: Option<BlockId>,
        text: &str,
    ) -> Result<Vec<Output>, Failure> {
        let (Some(spec), Some(id)) = (&self.spec, id) else {
            let mut parts = self.interrupt();
            parts.push(Output::Snapshot(text.to_owned()));
            return Ok(parts);
        };
        let mut block = Block::new();
        let mut parts = Vec::new();
        self.replay.batch(&id, true, |batch| {
            let mut record = |a, b, c| batch.record(a, b, c);
            block.append(text, spec, &mut record, &mut parts)?;
            block.complete(spec, &mut record, &mut parts)
        })?;
        if self
            .active
            .as_ref()
            .is_some_and(|(active, _)| *active == id)
        {
            self.active = None;
        }
        let mut snapshot = String::new();
        parts.retain(|part| {
            if let Output::Delta(text) = part {
                snapshot.push_str(text);
                false
            } else {
                true
            }
        });
        parts.push(Output::Snapshot(snapshot));
        Ok(parts)
    }

    /// Reconcile terminal ranges against original block bytes without issuing reports.
    pub(crate) fn strip_aggregate<'a>(
        &self,
        text: &str,
        blocks: impl IntoIterator<Item = (Option<&'a BlockId>, &'a str)>,
    ) -> String {
        let Some(spec) = &self.spec else {
            return text.to_owned();
        };
        let mut source = String::new();
        let mut accepted = BTreeMap::new();
        for (id, raw) in blocks {
            let start = source.len();
            if let Some(history) = id.and_then(|id| self.replay.blocks.get(id)) {
                scan_markers(spec, raw, |offset, bytes, report| {
                    if history.get(&(offset, report)) == Some(&true) {
                        accepted.insert(start + offset, bytes);
                    }
                    Ok(None)
                });
            }
            source.push_str(raw);
        }
        if accepted.is_empty() || text.is_empty() {
            return text.to_owned();
        }
        let Some(start) = source
            .find(text)
            .filter(|start| source.rfind(text) == Some(*start))
        else {
            return text.to_owned();
        };
        let mut snapshot = String::new();
        let mut tail = 0;
        scan_markers(spec, text, |offset, bytes, _| {
            if accepted.get(&(start + offset)) == Some(&bytes) {
                snapshot.push_str(&text[tail..offset]);
                let end = offset + bytes;
                tail = text[end..].find('\n').map_or(text.len(), |lf| end + lf + 1);
            }
            Ok(None)
        });
        snapshot.push_str(&text[tail..]);
        snapshot
    }
}

type RecordOccurrence<'a> =
    dyn FnMut(usize, usize, TaskReport) -> Result<Option<TaskReport>, Failure> + 'a;

fn scan_markers(
    spec: &ReportSpec,
    text: &str,
    mut record: impl FnMut(usize, usize, TaskReport) -> Result<Option<TaskReport>, Failure>,
) {
    let mut block = Block::new();
    let mut ignored = Vec::new();
    block
        .append(text, spec, &mut record, &mut ignored)
        .expect("infallible matching");
    block
        .complete(spec, &mut record, &mut ignored)
        .expect("infallible matching");
}

#[derive(Clone)]
struct Block {
    offset: usize,
    line_start: usize,
    line: Line,
    fence: Option<Fence>,
}

impl Block {
    fn new() -> Self {
        Self {
            offset: 0,
            line_start: 0,
            line: Line::new(None),
            fence: None,
        }
    }

    fn fragment(&mut self, text: &str, output: &mut Vec<Output>) {
        self.offset += text.len();
        self.line.append(text, self.fence, output);
    }

    fn append(
        &mut self,
        text: &str,
        spec: &ReportSpec,
        replay: &mut RecordOccurrence<'_>,
        output: &mut Vec<Output>,
    ) -> Result<(), Failure> {
        for piece in text.split_inclusive('\n') {
            if let Some(content) = piece.strip_suffix('\n') {
                self.fragment(content, output);
                self.offset += 1; // The LF is part of the original byte offsets.
                self.finish_line(spec, replay, output, true)?;
                self.fence = self.line.fence.next(self.fence);
                self.line_start = self.offset;
                self.line = Line::new(self.fence);
            } else {
                self.fragment(piece, output);
            }
        }
        Ok(())
    }

    fn complete(
        mut self,
        spec: &ReportSpec,
        replay: &mut RecordOccurrence<'_>,
        output: &mut Vec<Output>,
    ) -> Result<(), Failure> {
        // At end of block a lone CR is content, so it counts against the cap.
        if std::mem::take(&mut self.line.trailing_cr) && self.line.candidate.is_some() {
            self.line.content("\r", output);
        }
        self.finish_line(spec, replay, output, false)
    }

    fn finish_line(
        &mut self,
        spec: &ReportSpec,
        replay: &mut RecordOccurrence<'_>,
        output: &mut Vec<Output>,
        newline: bool,
    ) -> Result<(), Failure> {
        if let Some(candidate) = &self.line.candidate
            && let Some(report) = spec.parse_marker(&candidate.text)
        {
            if let Some(report) = replay(self.line_start, candidate.text.len(), report)? {
                output.push(Output::Report(report));
            }
        } else {
            self.line.flush(output);
            if newline {
                delta(output, "\n");
            }
        }
        Ok(())
    }
}

fn delta(output: &mut Vec<Output>, text: &str) {
    if !text.is_empty() {
        if let Some(Output::Delta(last)) = output.last_mut() {
            last.push_str(text);
        } else {
            output.push(Output::Delta(text.to_owned()));
        }
    }
}

#[derive(Clone)]
struct Line {
    candidate: Option<Candidate>,
    trailing_cr: bool,
    fence: FenceLine,
}

impl Line {
    fn new(open: Option<Fence>) -> Self {
        Self {
            candidate: open.is_none().then(Candidate::default),
            trailing_cr: false,
            fence: FenceLine::Indent(0),
        }
    }

    fn append(&mut self, piece: &str, open: Option<Fence>, output: &mut Vec<Output>) {
        if piece.is_empty() {
            return;
        }
        // A CR at the end of a fragment becomes content if another byte
        // (apart from the delimiter LF, removed by the caller) follows it.
        if std::mem::take(&mut self.trailing_cr) {
            self.fence.scan("\r", open);
            if self.candidate.is_some() {
                self.content("\r", output);
            }
        }
        let content = piece.strip_suffix('\r').unwrap_or(piece);
        self.fence.scan(content, open);
        self.content(content, output);
        self.trailing_cr = content.len() != piece.len();
        if self.trailing_cr && self.candidate.is_none() {
            delta(output, "\r");
        }
    }

    fn content(&mut self, text: &str, output: &mut Vec<Output>) {
        if self
            .candidate
            .as_mut()
            .is_some_and(|candidate| candidate.append(text))
        {
            return;
        }
        self.flush(output);
        delta(output, text);
    }

    fn flush(&mut self, output: &mut Vec<Output>) {
        if let Some(pending) = self.candidate.take() {
            delta(output, &pending.text);
            if self.trailing_cr {
                delta(output, "\r");
            }
        }
    }
}

#[derive(Clone, Default)]
struct Candidate {
    text: String,
    object_started: bool,
}

impl Candidate {
    fn append(&mut self, text: &str) -> bool {
        let prefix = &PREFIX.as_bytes()[self.text.len().min(PREFIX.len())..];
        let compared = prefix.len().min(text.len());
        if text.len() > MAX_MARKER_BYTES - self.text.len()
            || prefix[..compared] != text.as_bytes()[..compared]
        {
            return false;
        }
        if !self.object_started
            && let Some(byte) = text
                .bytes()
                .skip(compared)
                .find(|byte| !matches!(byte, b' ' | b'\t' | b'\r'))
        {
            if byte != b'{' {
                return false;
            }
            self.object_started = true;
        }
        self.text.push_str(text);
        true
    }
}

#[derive(Clone, Copy)]
struct Fence {
    delimiter: u8,
    length: usize,
}

impl Fence {
    fn closes(self, open: Self) -> bool {
        self.delimiter == open.delimiter && self.length >= open.length
    }

    fn allows_tail(self, byte: u8, open: Option<Self>) -> bool {
        self.length >= 3
            && match open {
                Some(open) => self.closes(open) && matches!(byte, b' ' | b'\t'),
                None => self.delimiter != b'`' || byte != b'`',
            }
    }
}

#[derive(Clone)]
enum FenceLine {
    Indent(u8),
    Run(Fence),
    Tail(Fence),
    Other,
}

impl FenceLine {
    fn scan(&mut self, text: &str, open: Option<Fence>) {
        // Fences only need line shape, so even long fence lines can stream.
        for byte in text.bytes() {
            *self = match *self {
                Self::Indent(count) if byte == b' ' && count < 3 => Self::Indent(count + 1),
                Self::Indent(_) if matches!(byte, b'`' | b'~') => Self::Run(Fence {
                    delimiter: byte,
                    length: 1,
                }),
                Self::Run(mut fence) if byte == fence.delimiter => {
                    fence.length += 1;
                    Self::Run(fence)
                }
                Self::Run(fence) | Self::Tail(fence) if fence.allows_tail(byte, open) => {
                    Self::Tail(fence)
                }
                _ => Self::Other,
            };
            if matches!(self, Self::Other) {
                break;
            }
        }
    }

    fn next(&self, open: Option<Fence>) -> Option<Fence> {
        match *self {
            Self::Run(fence) | Self::Tail(fence) if fence.length >= 3 => match open {
                None => Some(fence),
                Some(open) if fence.closes(open) => None,
                Some(open) => Some(open),
            },
            _ => open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const SPEC: &str = r#"{"reports":[{"name":"checks_finished","fields":{"passed":"boolean"}}]}"#;
    const MARKER: &str = r#"@@report {"name":"checks_finished","fields":{"passed":true}}"#;
    const ANSWER_BUDGET: usize = 4 * 1024 * 1024;

    fn id(message: &str, index: usize) -> Option<BlockId> {
        Some(BlockId {
            message: message.to_owned(),
            index,
        })
    }

    fn enabled_parser() -> Parser {
        Parser::new(
            Some(ReportSpec::read(SPEC.as_bytes()).unwrap()),
            ANSWER_BUDGET,
        )
    }

    fn start(parser: &mut Parser) {
        assert!(parser.begin(id("message", 0)).is_empty());
    }

    #[derive(Debug, Default, PartialEq)]
    struct Observed {
        text: String,
        reports: Vec<Value>,
        snapshot: Option<String>,
    }

    impl Observed {
        fn add(&mut self, parts: Vec<Output>) {
            for part in parts {
                match part {
                    Output::Delta(text) => self.text.push_str(&text),
                    Output::Report(report) => {
                        self.reports.push(serde_json::to_value(report).unwrap());
                    }
                    Output::Snapshot(text) => assert!(self.snapshot.replace(text).is_none()),
                }
            }
        }
    }

    fn observed(parts: Vec<Output>) -> Observed {
        let mut result = Observed::default();
        result.add(parts);
        result
    }

    fn milestone() -> Value {
        json!({"name":"checks_finished","fields":{"passed":true}})
    }

    fn marker_of_size(bytes: usize) -> String {
        format!("{MARKER}{}", " ".repeat(bytes - MARKER.len()))
    }

    #[test]
    fn report_spec_checks_counts_names_types_and_duplicate_keys() {
        let make_spec = |types: usize, fields: usize| {
            let reports: Vec<_> = (0..types)
                .map(|report| {
                    let fields: BTreeMap<_, _> = (0..fields)
                        .map(|field| (format!("f_{field:061}"), "integer"))
                        .collect();
                    json!({"name":format!("r_{report:061}"),"fields":fields})
                })
                .collect();
            json!({"reports":reports}).to_string()
        };
        for (types, fields) in [(1, 1), (16, 16)] {
            assert!(ReportSpec::read(make_spec(types, fields).as_bytes()).is_ok());
        }
        for (types, fields) in [(0, 1), (17, 1), (1, 0), (1, 17)] {
            assert_eq!(
                ReportSpec::read(make_spec(types, fields).as_bytes())
                    .err()
                    .unwrap()
                    .code,
                "invalid_request"
            );
        }
        let max_name = format!("a{}", "_".repeat(63));
        for name in ["A", "A1_2", &max_name] {
            let raw = json!({"reports":[{"name":name,"fields":{name:"boolean"}}]}).to_string();
            assert!(ReportSpec::read(raw.as_bytes()).is_ok(), "{name}");
        }
        let too_long = format!("{max_name}A");
        for name in ["", "_a", "1a", "naïve", "a-b", "a b", &too_long] {
            for raw in [
                json!({"reports":[{"name":name,"fields":{"f":"boolean"}}]}),
                json!({"reports":[{"name":"r","fields":{name:"boolean"}}]}),
            ] {
                assert!(
                    ReportSpec::read(raw.to_string().as_bytes()).is_err(),
                    "{name}"
                );
            }
        }
        for raw in [
            "{}",
            "null",
            r#"{"reports":{},"other":[]}"#,
            r#"{"reports":[],"reports":[]}"#,
            r#"{"reports":[{"name":"r","fields":{"f":"boolean"}}],"extra":true}"#,
            r#"{"reports":[{"name":"r","fields":{"f":"boolean"},"extra":true}]}"#,
            r#"{"reports":[{"name":"r","fields":{"f":"object"}}]}"#,
            r#"{"reports":[{"name":"r","fields":{"f":"null"}}]}"#,
            r#"{"reports":[{"name":"r","fields":{"f":null}}]}"#,
            r#"{"reports":[{"name":"r","fields":{"f":"boolean"}},{"name":"\u0072","fields":{"g":"number"}}]}"#,
            r#"{"reports":[{"name":"r","fields":{"f":"boolean","\u0066":"boolean"}}]}"#,
        ] {
            assert!(ReportSpec::read(raw.as_bytes()).is_err(), "{raw}");
        }
    }

    #[test]
    fn only_a_whole_known_line_with_exact_fields_is_a_report() {
        let mut parser = enabled_parser();
        let rejects = [
            format!(" {MARKER}"),
            format!("> {MARKER}"),
            format!("\"{MARKER}\""),
            format!("{MARKER} extra"),
            format!("{MARKER} {{}}"),
            r#"@@report{"name":"checks_finished","fields":{"passed":true}}"#.to_owned(),
            r#"@@report {"name":"unknown","fields":{"passed":true}}"#.to_owned(),
            r#"@@report {"name":"checks_finished","fields":{"passed":true},"extra":false}"#.to_owned(),
            r#"@@report {"name":"checks_finished","fields":{}}"#.to_owned(),
            r#"@@report {"name":"checks_finished","fields":{"other":true}}"#.to_owned(),
            r#"@@report {"name":"checks_finished","fields":{"passed":true,"other":true}}"#.to_owned(),
            r#"@@report {"name":"checks_finished","fields":{"passed":1}}"#.to_owned(),
            r#"@@report {"name":"checks_finished","fields":{"passed":true,"\u0070assed":true}}"#.to_owned(),
            r#"@@report {"name":"checks_finished","\u006eame":"checks_finished","fields":{"passed":true}}"#.to_owned(),
            r#"@@report {"name":"checks_finished","fields":{"passed":tru"#.to_owned(),
            r#"@@report [{"name":"checks_finished","fields":{"passed":true}}]"#.to_owned(),
        ];
        let unchanged = rejects.join("\r\n") + "\r\n";
        start(&mut parser);
        let mut found = observed(parser.append(&unchanged).unwrap());
        found.add(parser.append(&format!("{MARKER}\n")).unwrap());
        found.add(parser.complete().unwrap());
        assert_eq!(
            found,
            Observed {
                text: unchanged,
                reports: vec![milestone()],
                snapshot: None
            }
        );
    }

    #[test]
    fn report_fields_reuse_strict_json_and_exact_numbers() {
        let spec = ReportSpec::read(br#"{"reports":[{"name":"r","fields":{"i":"integer","n":"number","s":"string","b":"boolean"}}]}"#).unwrap();
        let line = |integer: &str, number: &str, string: &str, boolean: &str| {
            format!(
                r#"@@report {{"fields":{{"b":{boolean},"s":{string},"n":{number},"i":{integer}}},"name":"r"}}"#
            )
        };
        let maximum_string = format!("\"{}\"", "é".repeat(512));
        let oversized_string = format!("\"{}\"", "é".repeat(513));
        for (integer, number) in [
            ("1", "1"),
            ("1.0", "1.25"),
            ("1e0", "1e-308"),
            ("-9223372036854775808", "9223372036854775807"),
            ("9007199254740993", "-0e999"),
        ] {
            let parsed = spec.parse_marker(&line(integer, number, &maximum_string, "true"));
            let encoded = serde_json::to_string(&parsed.unwrap()).unwrap();
            assert!(encoded.contains(&format!("\"i\":{integer},")), "{encoded}");
            let emitted = if number == "-0e999" { "0" } else { number };
            assert!(encoded.contains(&format!("\"n\":{emitted},")), "{encoded}");
        }
        for raw in [
            line("1.01", "1", r#""ok""#, "true"),
            line("true", "1", r#""ok""#, "true"),
            line("9223372036854775808", "1", r#""ok""#, "true"),
            line("1", "9223372036854775807.01", r#""ok""#, "true"),
            line("1", "true", r#""ok""#, "true"),
            line("1", "1e309", r#""ok""#, "true"),
            line("1", "1e-999", r#""ok""#, "true"),
            line("1", "NaN", r#""ok""#, "true"),
            line("1", "1", r#""\ud800""#, "true"),
            line("1", "1", &oversized_string, "true"),
            line("1", "1", r#"["ok"]"#, "true"),
            line("1", "1", r#""ok""#, "null"),
        ] {
            assert!(spec.parse_marker(&raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn disabled_and_unidentified_inputs_stay_as_prose() {
        for spec in [None, Some(ReportSpec::read(SPEC.as_bytes()).unwrap())] {
            let identity = if spec.is_none() {
                id("message", 0)
            } else {
                None
            };
            let mut parser = Parser::new(spec, 0);
            let line = format!("{MARKER}\r\n");
            assert!(parser.begin(identity.clone()).is_empty());
            assert_eq!(
                observed(parser.append(&line).unwrap()),
                Observed {
                    text: line.clone(),
                    ..Observed::default()
                }
            );
            assert!(parser.complete().unwrap().is_empty());
            assert_eq!(
                observed(parser.replace(identity, &line).unwrap()),
                Observed {
                    snapshot: Some(line),
                    ..Observed::default()
                }
            );
        }
    }

    fn check_every_split(source: &str, expected_text: &str, report_count: usize) {
        let expected = Observed {
            text: expected_text.to_owned(),
            reports: vec![milestone(); report_count],
            snapshot: None,
        };
        for split in source
            .char_indices()
            .map(|(index, _)| index)
            .chain([source.len()])
        {
            let mut parser = enabled_parser();
            start(&mut parser);
            let mut found = observed(parser.append(&source[..split]).unwrap());
            found.add(parser.append(&source[split..]).unwrap());
            found.add(parser.complete().unwrap());
            assert_eq!(found, expected, "split at byte {split}");
        }
        let mut parser = enabled_parser();
        start(&mut parser);
        let mut found = Observed::default();
        for scalar in source.chars() {
            found.add(parser.append(scalar.encode_utf8(&mut [0; 4])).unwrap());
        }
        found.add(parser.complete().unwrap());
        assert_eq!(found, expected);
    }

    #[test]
    fn every_decoded_fragment_split_preserves_text_and_strips_only_accepted_lines() {
        let source = format!("é\r\n{MARKER}\r\nordinary {MARKER}\n{MARKER}\nlast\r");
        check_every_split(&source, &format!("é\r\nordinary {MARKER}\nlast\r"), 2);
        check_every_split(&format!("first\n{MARKER}"), "first\n", 1);
        check_every_split(&format!("first\n{MARKER}\r"), "first\n", 1);
        check_every_split(
            &format!("prefix\r{MARKER}\n"),
            &format!("prefix\r{MARKER}\n"),
            0,
        );
    }

    #[test]
    fn every_split_tracks_backtick_and_tilde_fences() {
        let fenced = format!(
            "   ````rust\r\n{MARKER}\n```\n{MARKER}\n~~~~\n{MARKER}\n```` invalid\n{MARKER}\n````` \t\r\n"
        );
        let tilde = format!("~~~ info with `backticks`\n{MARKER}\n   ~~~\t\n");
        let prose = "    ```indented\n```invalid`info\n";
        let source = format!("{fenced}{MARKER}\n{tilde}{MARKER}\r\n{prose}{MARKER}");
        check_every_split(&source, &format!("{fenced}{tilde}{prose}"), 3);
    }

    #[test]
    fn ordinary_text_is_prompt_and_only_the_marker_candidate_is_bounded() {
        let mut parser = enabled_parser();
        start(&mut parser);
        for text in ["ordinary", " prose\r", "\n", "   ``", "`rust\r"] {
            assert_eq!(observed(parser.append(text).unwrap()).text, text);
        }
        assert_eq!(
            observed(parser.append(&format!("\n{MARKER}\n```\n")).unwrap()).text,
            format!("\n{MARKER}\n```\n")
        );
        assert!(parser.append("@@report  \t").unwrap().is_empty());
        assert_eq!(
            observed(parser.append("not an object").unwrap()).text,
            "@@report  \tnot an object"
        );
        assert_eq!(observed(parser.append("\n").unwrap()).text, "\n");
        let at_limit = marker_of_size(4096);
        let above_limit = marker_of_size(4097);
        assert!(parser.append(&at_limit).unwrap().is_empty());
        assert!(parser.append("\r").unwrap().is_empty());
        assert_eq!(
            observed(parser.append("\n").unwrap()).reports,
            vec![milestone()]
        );

        assert!(parser.append(&at_limit).unwrap().is_empty());
        assert_eq!(
            observed(parser.append(&above_limit[4096..]).unwrap()).text,
            above_limit
        );
        let same_line = format!("{MARKER}\r\n");
        assert_eq!(observed(parser.append(&same_line).unwrap()).text, same_line);
        assert!(parser.append(MARKER).unwrap().is_empty());
        assert_eq!(
            observed(parser.complete().unwrap()).reports,
            vec![milestone()]
        );

        start(&mut parser);
        assert!(parser.append(&at_limit).unwrap().is_empty());
        assert!(parser.append("\r").unwrap().is_empty());
        assert_eq!(
            observed(parser.complete().unwrap()).text,
            format!("{at_limit}\r")
        );
    }

    #[test]
    fn partial_candidates_never_join_across_blocks_messages_or_interruption() {
        for next in [id("message", 1), id("different", 0)] {
            let mut parser = enabled_parser();
            start(&mut parser);
            let (prefix, suffix) = MARKER.split_at(PREFIX.len() + 1);
            assert!(parser.append(prefix).unwrap().is_empty());
            let mut found = observed(parser.complete().unwrap());
            assert!(parser.begin(next.clone()).is_empty());
            found.add(parser.append(suffix).unwrap());
            found.add(parser.complete().unwrap());
            assert_eq!(
                found,
                Observed {
                    text: MARKER.to_owned(),
                    ..Observed::default()
                }
            );

            start(&mut parser);
            assert!(parser.append(MARKER).unwrap().is_empty());
            let mut found = observed(parser.begin(next));
            found.add(parser.append("\n").unwrap());
            assert_eq!(
                found,
                Observed {
                    text: format!("{MARKER}\n"),
                    ..Observed::default()
                }
            );

            start(&mut parser);
            assert!(parser.append(MARKER).unwrap().is_empty());
            assert!(parser.append("\r").unwrap().is_empty());
            assert_eq!(
                observed(parser.interrupt()),
                Observed {
                    text: format!("{MARKER}\r"),
                    ..Observed::default()
                }
            );
            assert!(parser.complete().unwrap().is_empty());
            assert_eq!(
                observed(parser.replace(id("message", 0), MARKER).unwrap()).reports,
                vec![milestone()]
            );
        }
    }

    #[test]
    fn authoritative_snapshots_deduplicate_by_block_position_and_normalized_payload() {
        let spec =
            ReportSpec::read(br#"{"reports":[{"name":"r","fields":{"n":"number","s":"string"}}]}"#)
                .unwrap();
        let mut parser = Parser::new(Some(spec), ANSWER_BUDGET);
        let source = r#"@@report {"name":"r","fields":{"n":1,"s":"a"}}"#;
        let equivalent = r#"@@report {"fields":{"s":"\u0061","n":1e0},"name":"\u0072"}"#;
        let correction = r#"@@report {"name":"r","fields":{"n":2,"s":"a"}}"#;
        let block = id("msg", 0);
        parser.begin(block.clone());
        assert_eq!(
            observed(parser.append(&format!("é\n{source}\n")).unwrap())
                .reports
                .len(),
            1
        );
        // Same original byte position even though the prose has a different character count.
        let replay = observed(
            parser
                .replace(block.clone(), &format!("ab\n{equivalent}\r\nupdated"))
                .unwrap(),
        );
        assert_eq!(
            replay,
            Observed {
                snapshot: Some("ab\nupdated".to_owned()),
                ..Observed::default()
            }
        );
        let replaced = observed(
            parser
                .replace(block.clone(), &format!("ab\n{correction}"))
                .unwrap(),
        );
        assert_eq!(replaced.snapshot.as_deref(), Some("ab\n"));
        assert_eq!(
            replaced.reports,
            vec![json!({"name":"r","fields":{"n":2,"s":"a"}})]
        );
        let removed = observed(parser.replace(block.clone(), "removed").unwrap());
        assert_eq!(
            removed,
            Observed {
                snapshot: Some("removed".to_owned()),
                ..Observed::default()
            }
        );
        assert!(
            observed(
                parser
                    .replace(block.clone(), &format!("é\n{source}"))
                    .unwrap()
            )
            .reports
            .is_empty()
        );

        let repeated = format!("a\n{source}\n{source}\nprose");
        let moved = observed(parser.replace(block.clone(), &repeated).unwrap());
        assert_eq!(moved.snapshot.as_deref(), Some("a\nprose"));
        assert_eq!(moved.reports.len(), 2);
        assert!(
            observed(parser.replace(block, &repeated).unwrap())
                .reports
                .is_empty()
        );
        for distinct in [id("msg", 1), id("another", 0)] {
            assert_eq!(
                observed(parser.replace(distinct, &repeated).unwrap())
                    .reports
                    .len(),
                2
            );
        }

        for number in ["9007199254740992", "9007199254740993"] {
            let snapshot = format!(r#"@@report {{"name":"r","fields":{{"s":"a","n":{number}}}}}"#);
            assert_eq!(
                observed(parser.replace(id("exact", 0), &snapshot).unwrap())
                    .reports
                    .len(),
                1
            );
        }
    }

    #[test]
    fn a_replacement_uses_its_own_line_state_and_supersedes_pending_text() {
        let mut parser = enabled_parser();
        start(&mut parser);
        assert!(parser.append("@@rep").unwrap().is_empty());
        let next = format!("new prose\n{MARKER}");
        assert_eq!(
            observed(parser.replace(id("message", 0), &next).unwrap()),
            Observed {
                snapshot: Some("new prose\n".to_owned()),
                reports: vec![milestone()],
                ..Observed::default()
            }
        );
        assert!(parser.interrupt().is_empty());
    }

    #[test]
    fn unidentified_replacement_flushes_pending_text_and_clears_its_identity() {
        let mut parser = enabled_parser();
        start(&mut parser);
        let (prefix, suffix) = MARKER.split_at(PREFIX.len() + 1);
        assert!(parser.append(prefix).unwrap().is_empty());
        let snapshot = format!("{MARKER}\r\n");
        let parts = parser.replace(None, &snapshot).unwrap();
        assert!(matches!(
            parts.as_slice(),
            [Output::Delta(pending), Output::Snapshot(text)] if pending == prefix && text == &snapshot
        ));
        let prose = format!("{suffix}\n");
        assert_eq!(
            observed(parser.append(&prose).unwrap()),
            Observed {
                text: prose,
                ..Observed::default()
            }
        );
    }

    #[test]
    fn snapshots_strip_accepted_markers_and_preserve_every_other_line() {
        let fenced = format!("~~~\r\n{MARKER}\r\n~~~\n");
        let malformed = "@@report {\"name\":\r\n";
        let undeclared = "@@report {\"name\":\"not_declared\",\"fields\":{\"passed\":true}}\n";
        let oversized = marker_of_size(4097);
        let source = format!("{fenced}{MARKER}\n{malformed}{undeclared}{oversized}\r\n");
        let expected = format!("{fenced}{malformed}{undeclared}{oversized}\r\n");
        let mut parser = enabled_parser();
        assert_eq!(
            observed(parser.replace(id("m", 0), &source).unwrap()),
            Observed {
                snapshot: Some(expected),
                reports: vec![milestone()],
                ..Observed::default()
            }
        );
    }

    #[test]
    fn a_failed_append_does_not_consume_replay_budget_or_lose_the_pending_line() {
        let mut parser = Parser::new(
            Some(ReportSpec::read(SPEC.as_bytes()).unwrap()),
            MARKER.len() + "message".len(),
        );
        start(&mut parser);
        let (prefix, suffix) = MARKER.split_at(PREFIX.len() + 1);
        assert!(parser.append(prefix).unwrap().is_empty());
        assert_eq!(
            parser
                .append(&format!("{suffix}\n{MARKER}\n"))
                .err()
                .unwrap()
                .code,
            "protocol_error"
        );
        assert_eq!(
            observed(parser.append(&format!("{suffix}\n")).unwrap()).reports,
            vec![milestone()]
        );
        assert!(
            observed(parser.replace(id("message", 0), MARKER).unwrap())
                .reports
                .is_empty()
        );
    }

    #[test]
    fn a_failed_replacement_does_not_remember_unpublished_reports() {
        let block = id("m", 0);
        let mut parser = Parser::new(
            Some(ReportSpec::read(SPEC.as_bytes()).unwrap()),
            MARKER.len() + 1,
        );
        assert_eq!(
            parser
                .replace(block.clone(), &format!("{MARKER}\n{MARKER}"))
                .err()
                .unwrap()
                .code,
            "protocol_error"
        );
        assert_eq!(
            observed(parser.replace(block.clone(), MARKER).unwrap()).reports,
            vec![milestone()]
        );
        assert!(
            observed(parser.replace(block, MARKER).unwrap())
                .reports
                .is_empty()
        );
    }

    #[test]
    fn replay_caps_refuse_new_occurrences_and_still_accept_replays() {
        let block = id("m", 0);
        let mut parser = Parser::new(
            Some(ReportSpec::read(SPEC.as_bytes()).unwrap()),
            MARKER.len() + 1,
        );
        assert_eq!(
            observed(parser.replace(block.clone(), MARKER).unwrap()).reports,
            vec![milestone()]
        );
        assert!(
            observed(parser.replace(block.clone(), MARKER).unwrap())
                .reports
                .is_empty()
        );
        assert_eq!(
            parser.replace(id("m", 1), MARKER).err().unwrap().code,
            "protocol_error"
        );

        let mut parser = Parser::new(
            Some(ReportSpec::read(SPEC.as_bytes()).unwrap()),
            MARKER.len(),
        );
        assert_eq!(
            parser.replace(block.clone(), MARKER).err().unwrap().code,
            "protocol_error"
        );

        let mut parser = enabled_parser();
        let all = format!("{MARKER}\n").repeat(MAX_OCCURRENCES);
        let found = observed(parser.replace(block.clone(), &all).unwrap());
        assert_eq!(found.reports.len(), 4096);
        assert_eq!(found.snapshot.as_deref(), Some(""));
        assert!(
            observed(parser.replace(block.clone(), &all).unwrap())
                .reports
                .is_empty()
        );
        assert_eq!(
            parser
                .replace(block, &format!("{all}{MARKER}"))
                .err()
                .unwrap()
                .code,
            "protocol_error"
        );
    }
}
