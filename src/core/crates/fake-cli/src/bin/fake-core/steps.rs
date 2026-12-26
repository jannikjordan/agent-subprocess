//! Running a scenario's steps.

use crate::check::check_frame;
use crate::holder::spawn_holder;
use crate::reader::{Allowance, Shared};
use fake_cli::stdio::{self, Stream};
use fake_cli::steps::{
    MAX_GENERATED_BYTES, StepResult, common_step, count, stdout, stdout_failure, stdout_flushed,
    write_bytes,
};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::Arc;

const FLOOD_BLOCK_BYTES: usize = 64 * 1024;

const MAX_FLOOD_BYTES: u64 = 1024 * 1024 * 1024;

/// Step keys that write to stdout; each is announced by a `write` record.
const STDOUT_STEPS: [&str; 5] = ["emit", "emit_raw", "stdout", "stdout_hex", "flood"];

/// Step keys that need the stdin reader to exist.
const STDIN_STEPS: [&str; 1] = ["read_stdin"];

pub(crate) fn run_steps(shared: &Arc<Shared>, base: &Path, steps: &[Value]) -> Result<i32, String> {
    let mut output_flushed = false;
    let mut failure_recorded = false;
    for step in steps {
        let step = step.as_object().ok_or("each step must be an object")?;
        let key = STDIN_STEPS
            .iter()
            .chain(&STDOUT_STEPS)
            .find(|key| step.contains_key(**key));
        if let Some(key) = key {
            shared.start_reader()?;
            if STDOUT_STEPS.contains(key) {
                shared.record("write", json!({ "step": key }))?;
            }
        }
        let flushed_before = stdout_flushed();
        let outcome = match common_step(base, step) {
            Some(outcome) => outcome,
            None => core_step(shared, base, step),
        };
        let outcome = outcome?;
        let flushed = stdout_flushed() - flushed_before;
        if flushed > 0 && !output_flushed {
            // Some output really reached the pipe. A raw step can end mid-frame,
            // so this claims no complete frame; see the module docs.
            output_flushed = true;
            shared.record(
                "first_output",
                json!({ "step": key, "bytes": flushed, "pending": stdio::stdin_pending() }),
            )?;
        }
        if let (Some(key), Some(kind), false) = (key, stdout_failure(), failure_recorded) {
            failure_recorded = true;
            shared.record(
                "write_failed",
                json!({ "step": key, "error_kind": format!("{kind:?}") }),
            )?;
        }
        if let Some(code) = outcome {
            return Ok(code);
        }
    }
    Ok(0)
}

/// Steps only the core has: raw bytes, floods, controlled reads, closing pipes.
fn core_step(shared: &Shared, base: &Path, step: &Map<String, Value>) -> StepResult {
    if let Some(hex) = step.get("stdout_hex").and_then(Value::as_str) {
        write_bytes(&mut stdout(), &decode_hex(hex)?, None);
    } else if let Some(flood) = step.get("flood").and_then(Value::as_object) {
        flood_stdout(shared, flood)?;
    } else if let Some(read) = step.get("read_stdin").and_then(Value::as_object) {
        let bytes = count(read, "bytes")?;
        let lines = count(read, "lines")?;
        let allowance = match (bytes, lines) {
            (Some(_), Some(_)) => {
                return Err("read_stdin takes bytes or lines, not both".to_owned());
            }
            (Some(bytes), None) => Allowance::Bytes(bytes),
            (None, Some(0)) => return Err("read_stdin lines must be at least 1".to_owned()),
            (None, Some(lines)) => Allowance::Lines(lines),
            (None, None) => Allowance::Unlimited,
        };
        shared.read_until(allowance)?;
        if let Some(bytes) = bytes {
            // What is still in the pipe shows that nothing beyond the prefix
            // was taken.
            let pending = stdio::stdin_pending();
            shared.record("prefix_read", json!({ "bytes": bytes, "pending": pending }))?;
        }
    } else if step.get("check_frame") == Some(&Value::Bool(true)) {
        check_frame(shared)?;
    } else if let Some((name, stream)) = [("stdin", Stream::Stdin), ("stdout", Stream::Stdout)]
        .into_iter()
        .find(|(name, _)| step.contains_key(&format!("close_{name}")))
    {
        if matches!(stream, Stream::Stdin) {
            shared.shutdown()?;
        }
        stdio::close(&[stream]).map_err(|error| format!("close_{name}: {error}"))?;
        shared.record(&format!("closed_{name}"), Value::Null)?;
    } else if let Some(spawn) = step.get("spawn").and_then(Value::as_object) {
        spawn_holder(shared, base, spawn)?;
    } else {
        return Err(format!("unknown step {}", Value::Object(step.clone())));
    }
    Ok(None)
}

fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) || text.len() / 2 > MAX_GENERATED_BYTES {
        return Err("stdout_hex needs an even number of digits within the size limit".to_owned());
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|digits| u8::from_str_radix(digits, 16).ok())
                .ok_or_else(|| "stdout_hex holds a character that is not a hex digit".to_owned())
        })
        .collect()
}

/// Write whole copies of one frame until at least `bytes` bytes are out, then
/// record how far it got. A reader that does not drain stdout blocks it here.
fn flood_stdout(shared: &Shared, flood: &Map<String, Value>) -> Result<(), String> {
    let bytes = count(flood, "bytes")?.ok_or("flood needs bytes")?;
    if bytes == 0 || bytes > MAX_FLOOD_BYTES {
        return Err(format!(
            "flood bytes must be 1 to {MAX_FLOOD_BYTES}, got {bytes}"
        ));
    }
    let mut line = flood.get("frame").unwrap_or(&Value::Null).to_string();
    line.push('\n');
    let block = line.repeat((FLOOD_BLOCK_BYTES / line.len()).max(1));
    let mut output = stdout();
    let mut written = 0u64;
    while written < bytes {
        if !write_bytes(&mut output, block.as_bytes(), None) {
            return shared.record("flood_stopped", json!({ "bytes": written }));
        }
        written += block.len() as u64;
    }
    shared.record("flood_done", json!({ "bytes": written }))
}
