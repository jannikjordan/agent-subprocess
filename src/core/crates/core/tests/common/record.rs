//! Writes down every `error` object a test reads, so the failures of two
//! source trees can be compared. Off unless [`ERRORS`] names a folder.

use serde_json::Value;
use std::cell::RefCell;
use std::io::Write;

/// The folder that gets one file per test binary and test.
pub const ERRORS: &str = "AGENT_SUBPROCESS_RECORD_ERRORS";

thread_local! {
    static CASE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Name the frames this thread reads from now on, for a runner whose worker
/// threads carry no test name.
pub fn case(name: &str) {
    CASE.set(Some(name.to_owned()));
}

/// Append each `error` object of `frame`, with run IDs and fixture paths masked.
pub fn errors(frame: &Value) {
    let Some(folder) = std::env::var_os(ERRORS) else {
        return;
    };
    let mut found = Vec::new();
    collect(frame, &mut found);
    if found.is_empty() {
        return;
    }
    let test = CASE
        .with_borrow(Clone::clone)
        .or_else(|| std::thread::current().name().map(str::to_owned))
        .unwrap_or_default();
    let run_ids: Vec<&str> = [
        &frame["run_id"],
        &frame["result"]["run_id"],
        &frame["session_ref"],
        &frame["session"]["session_ref"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .filter(|id| !id.is_empty())
    .collect();
    let mut lines = String::new();
    for error in found {
        let mut text = error.to_string();
        for id in &run_ids {
            text = text.replace(id, "<run>");
        }
        let kind = frame["type"].as_str().unwrap_or("?");
        lines.push_str(&format!("{test}\t{kind}\t{}\n", mask_fixtures(&text)));
    }
    let file = format!("{}-{test}", env!("CARGO_CRATE_NAME")).replace(['/', '\\', ':'], "_");
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::path::Path::new(&folder).join(file))
        .and_then(|mut file| file.write_all(lines.as_bytes()))
        .expect("record the errors");
}

fn collect<'a>(value: &'a Value, found: &mut Vec<&'a Value>) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if key == "error" && !value.is_null() {
                    found.push(value);
                } else {
                    collect(value, found);
                }
            }
        }
        Value::Array(values) => values.iter().for_each(|value| collect(value, found)),
        _ => {}
    }
}

/// Hide the process, serial and time parts of a fixture directory name.
fn mask_fixtures(text: &str) -> String {
    let mut parts = text.split("core-test-");
    let mut masked = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let name = part
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .unwrap_or(part.len());
        masked.push_str("core-test-*");
        masked.push_str(&part[name..]);
    }
    masked
}
