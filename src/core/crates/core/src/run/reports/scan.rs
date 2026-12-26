//! Reads the answer text line by line and finds the report marker candidates
//! outside Markdown fences.

use super::*;

#[derive(Clone)]
pub(super) struct Block {
    offset: usize,
    line_start: usize,
    pub(super) line: Line,
    fence: Option<Fence>,
}

impl Block {
    pub(super) fn new() -> Self {
        Self {
            offset: 0,
            line_start: 0,
            line: Line::new(None),
            fence: None,
        }
    }

    pub(super) fn fragment(&mut self, text: &str, output: &mut Vec<Output>) {
        self.offset += text.len();
        self.line.append(text, self.fence, output);
    }

    pub(super) fn append(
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

    pub(super) fn complete(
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

pub(super) fn delta(output: &mut Vec<Output>, text: &str) {
    if !text.is_empty() {
        if let Some(Output::Delta(last)) = output.last_mut() {
            last.push_str(text);
        } else {
            output.push(Output::Delta(text.to_owned()));
        }
    }
}

#[derive(Clone)]
pub(super) struct Line {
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

    pub(super) fn flush(&mut self, output: &mut Vec<Output>) {
        if let Some(pending) = self.candidate.take() {
            delta(output, &pending.text);
            if self.trailing_cr {
                delta(output, "\r");
            }
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Candidate {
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
pub(super) struct Fence {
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
pub(super) enum FenceLine {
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
