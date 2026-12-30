//! The lexical budget of a Codex TOML file.

use super::*;

#[derive(Clone, Copy)]
struct Context {
    depth: usize,
    dots: usize,
    value_depth: usize,
    key: bool,
    inline: bool,
}
impl Context {
    const fn new(depth: usize, inline: bool) -> Self {
        Self {
            depth,
            dots: 0,
            value_depth: depth + 1,
            key: inline,
            inline,
        }
    }
}

// Only the lexical boundary is needed here; the TOML parser validates escapes/content.
pub(super) fn string_end(b: &[u8], start: usize) -> Result<usize> {
    let quote = b[start];
    let triple = b.get(start..start + 3) == Some(&[quote, quote, quote]);
    let mut i = start + if triple { 3 } else { 1 };
    while i < b.len() {
        if quote == b'"' && b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == quote {
            if !triple {
                return Ok(i + 1);
            }
            let count = b[i..].iter().take_while(|&&c| c == quote).count();
            if count >= 3 {
                // Four/five closing quotes include one/two literal trailing quotes.
                if count > 5 {
                    return Err(unsafe_file());
                }
                return Ok(i + count);
            }
            i += count;
        } else {
            i += 1;
        }
    }
    Err(unsafe_file())
}

// Each container retains its own key path, so siblings do not consume depth; a
// dotted parent still contributes to its value.
struct Scan {
    at: usize,
    units: usize,
    level: usize,
    context: Context,
    stack: [Context; 32],
    line_start: bool,
    header: bool,
    header_brackets: usize,
}

impl Scan {
    fn new() -> Self {
        let context = Context::new(0, true);
        Self {
            at: 0,
            units: 0,
            level: 0,
            context,
            stack: [context; 32],
            line_start: true,
            header: false,
            header_brackets: 0,
        }
    }

    fn comment(&mut self, b: &[u8]) {
        while self.at < b.len() && b[self.at] != b'\n' {
            self.at += 1;
        }
    }

    /// A newline outside containers and headers starts a new key.
    fn space(&mut self, c: u8) {
        if c == b'\n' && self.level == 0 && !self.header {
            self.context = Context::new(self.context.depth, true);
            self.line_start = true;
        }
        self.at += 1;
    }

    fn token(&mut self, b: &[u8]) -> Result<()> {
        let c = b[self.at];
        if self.line_start && self.level == 0 && c == b'[' {
            self.header = true;
            self.context = Context::new(0, true);
        }
        self.line_start = false;
        self.units += 1;
        if self.units > 16_384 {
            return Err(unsafe_file());
        }
        match c {
            b'\'' | b'"' => {
                self.at = string_end(b, self.at)?;
            }
            b'[' | b']' if self.header => self.header_bracket(c)?,
            b'[' | b'{' => self.open(c)?,
            b']' | b'}' => self.close()?,
            b'.' | b'=' | b',' => self.separator(c),
            _ => self.word(b),
        }
        self.check_depth()
    }

    fn header_bracket(&mut self, c: u8) -> Result<()> {
        if c == b'[' {
            self.header_brackets += 1;
        } else {
            self.header_brackets = self.header_brackets.saturating_sub(1);
            if self.header_brackets == 0 {
                // Each header component can inherit an array-of-tables container.
                let depth = 2 * (self.context.dots + 1);
                if depth > 32 {
                    return Err(unsafe_file());
                }
                self.context = Context::new(depth, true);
                self.header = false;
            }
        }
        self.at += 1;
        Ok(())
    }

    fn open(&mut self, c: u8) -> Result<()> {
        if self.level == self.stack.len() {
            return Err(unsafe_file());
        }
        self.stack[self.level] = self.context;
        self.level += 1;
        self.context = Context::new(self.context.value_depth, c == b'{');
        self.at += 1;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        if self.level == 0 {
            return Err(unsafe_file());
        }
        self.level -= 1;
        self.context = self.stack[self.level];
        self.at += 1;
        Ok(())
    }

    fn separator(&mut self, c: u8) {
        let context = &mut self.context;
        match c {
            b'.' => {
                if context.key {
                    context.dots += 1;
                }
            }
            b'=' => {
                context.value_depth = context.depth + context.dots + 1;
                context.dots = 0;
                context.key = false;
            }
            _ => *context = Context::new(context.depth, context.inline),
        }
        self.at += 1;
    }

    fn word(&mut self, b: &[u8]) {
        self.at += 1;
        while self.at < b.len()
            && !b[self.at].is_ascii_whitespace()
            && !b"#\"'[]{}.=,".contains(&b[self.at])
        {
            self.at += 1;
        }
    }

    fn check_depth(&self) -> Result<()> {
        let depth = if self.context.key {
            self.context.depth + self.context.dots + 1
        } else {
            self.context.value_depth
        };
        if depth > 32 {
            return Err(unsafe_file());
        }
        Ok(())
    }
}

/// Count lexical units and nesting before anything is allocated.
pub(super) fn budget(text: &str) -> Result<()> {
    let b = text.as_bytes();
    let mut scan = Scan::new();
    while scan.at < b.len() {
        let c = b[scan.at];
        if c == b'#' {
            scan.comment(b);
        } else if c.is_ascii_whitespace() {
            scan.space(c);
        } else {
            scan.token(b)?;
        }
    }
    Ok(())
}
