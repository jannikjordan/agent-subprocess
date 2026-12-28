//! Reading stdin and checking what arrived.

use super::Context;
use serde_json::{Value, json};
use std::io::{self, BufRead, Read};

// Limits keep a mistaken scenario from exhausting memory. Each stays well
// above the deliberate overflow fixtures (1.2 MB records, 4 MiB+ answers).
/// Prompts are capped at 1 MiB by the library; this leaves room for a bug report.
pub(crate) const MAX_STDIN_BYTES: u64 = 2 * 1024 * 1024;

const MAX_MESSAGE_BYTES: u64 = 1024 * 1024;

pub(crate) fn read_stdin(context: &Context) -> Result<String, String> {
    let mut data = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_STDIN_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|error| format!("reading stdin failed: {error}"))?;
    if data.len() as u64 > MAX_STDIN_BYTES {
        return Err(format!("stdin exceeds {MAX_STDIN_BYTES} bytes"));
    }
    let text = String::from_utf8(data).map_err(|_| "stdin was not valid UTF-8".to_owned())?;
    context.record(json!({ "stdin": text }))?;
    Ok(text)
}

/// One line of stdin, without its end, while the pipe stays open.
pub(crate) fn read_line(context: &Context) -> Result<String, String> {
    let mut line = String::new();
    io::stdin()
        .lock()
        .take(MAX_MESSAGE_BYTES)
        .read_line(&mut line)
        .map_err(|error| format!("reading stdin failed: {error}"))?;
    let line = line.strip_suffix('\n').unwrap_or(&line).to_owned();
    context.record(json!({ "line": line }))?;
    Ok(line)
}

pub(crate) fn read_optional_message(input: &mut impl BufRead) -> Result<Option<Value>, String> {
    let mut line = String::new();
    let size = input
        .by_ref()
        .take(MAX_MESSAGE_BYTES + 1)
        .read_line(&mut line)
        .map_err(|error| format!("reading stdin failed: {error}"))?;
    if size == 0 {
        return Ok(None);
    }
    if size as u64 > MAX_MESSAGE_BYTES {
        return Err(format!("a stdin message exceeds {MAX_MESSAGE_BYTES} bytes"));
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(|error| format!("stdin line is not JSON: {error}"))
}

pub(crate) fn read_message(input: &mut impl BufRead) -> Result<Value, String> {
    read_optional_message(input)?
        .ok_or_else(|| "stdin closed before an expected message".to_owned())
}

pub(crate) fn expect_eof(input: &mut impl Read) -> Result<(), String> {
    let mut rest = Vec::new();
    input
        .by_ref()
        .take(MAX_MESSAGE_BYTES)
        .read_to_end(&mut rest)
        .map_err(|error| format!("reading stdin failed: {error}"))?;
    if rest.is_empty() {
        Ok(())
    } else {
        Err("stdin carried data after the last expected message".to_owned())
    }
}

pub(crate) fn expect_field(message: &Value, field: &str, expected: &Value) -> Result<(), String> {
    expect_equal(field, message.get(field).unwrap_or(&Value::Null), expected)
}

pub(crate) fn expect_equal(what: &str, actual: &Value, expected: &Value) -> Result<(), String> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!("{what} was {actual}, expected {expected}"))
    }
}
