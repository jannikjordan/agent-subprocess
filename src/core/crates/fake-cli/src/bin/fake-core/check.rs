//! The checks of SDK data against the protocol schemas.

use crate::reader::{Shared, lock};
use fake_cli::schemas;
use serde_json::{Value, json};
use std::io::{self, Read};

/// Validate SDK conformance cases on stdin instead of running a scenario.
pub(crate) const CHECK_SDK_CASES_FLAG: &str = "--check-sdk-cases";

/// Print the schema errors of each SDK case in the JSON array on stdin.
pub(crate) fn check_sdk_cases() -> Result<(), String> {
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .map_err(|error| format!("stdin: {error}"))?;
    let cases: Vec<Value> =
        serde_json::from_str(&text).map_err(|error| format!("not a JSON array: {error}"))?;
    let validator = schemas::validator(&schemas::registry()?, "sdk-case.schema.json")?;
    let report: Vec<Vec<String>> = cases
        .iter()
        .map(|case| {
            validator
                .iter_errors(case)
                .map(|error| format!("{error} at {}", error.instance_path()))
                .collect()
        })
        .collect();
    println!("{}", json!(report));
    Ok(())
}

/// Validate the first complete line read so far against the message schema
/// and record the verdict. Invalid JSON or UTF-8 is a verdict, not a failure;
/// a missing line fails the step.
pub(crate) fn check_frame(shared: &Shared) -> Result<(), String> {
    let first_line = lock(&shared.first_line);
    let line = first_line
        .as_deref()
        .filter(|line| line.ends_with(b"\n"))
        .ok_or("check_frame needs a complete line read first")?;
    let errors: Vec<String> = match serde_json::from_slice::<Value>(&line[..line.len() - 1]) {
        Ok(frame) => schemas::validator(&schemas::registry()?, "message.schema.json")?
            .iter_errors(&frame)
            .map(|error| format!("{error} at {}", error.instance_path()))
            .collect(),
        Err(error) => vec![format!("not a UTF-8 JSON value: {error}")],
    };
    shared.record(
        "frame_checked",
        json!({ "valid": errors.is_empty(), "errors": errors }),
    )
}
