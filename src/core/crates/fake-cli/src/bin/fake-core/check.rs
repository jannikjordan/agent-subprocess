//! The checks of SDK data against the protocol schemas.

use crate::reader::{Shared, lock};
use fake_cli::schemas;
use jsonschema::Validator;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, Read};

/// Validate SDK conformance cases on stdin instead of running a scenario.
pub(crate) const CHECK_SDK_CASES_FLAG: &str = "--check-sdk-cases";

/// Validate protocol frames on stdin, each against the schema it names.
pub(crate) const CHECK_FRAMES_FLAG: &str = "--check-frames";

/// Print the schema errors of each SDK case in the JSON array on stdin.
pub(crate) fn check_sdk_cases() -> Result<(), String> {
    let cases = stdin_array()?;
    let validator = schemas::validator(&schemas::registry()?, "sdk-case.schema.json")?;
    print_report(cases.iter().map(|case| errors_of(&validator, case)))
}

/// Print the schema errors of each `[schema file name, frame]` pair on stdin.
pub(crate) fn check_frames() -> Result<(), String> {
    let pairs = stdin_array()?
        .into_iter()
        .map(|pair| match pair[0].as_str() {
            Some(name) => Ok((name.to_owned(), pair[1].clone())),
            None => Err(format!("not a [schema, frame] pair: {pair}")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let registry = schemas::registry()?;
    let mut validators = HashMap::new();
    for (name, _) in &pairs {
        if !validators.contains_key(name) {
            validators.insert(name.clone(), schemas::validator(&registry, name)?);
        }
    }
    print_report(
        pairs
            .iter()
            .map(|(name, frame)| errors_of(&validators[name], frame)),
    )
}

fn stdin_array() -> Result<Vec<Value>, String> {
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .map_err(|error| format!("stdin: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("not a JSON array: {error}"))
}

fn errors_of(validator: &Validator, value: &Value) -> Vec<String> {
    validator
        .iter_errors(value)
        .map(|error| format!("{error} at {}", error.instance_path()))
        .collect()
}

fn print_report(report: impl Iterator<Item = Vec<String>>) -> Result<(), String> {
    println!("{}", json!(report.collect::<Vec<_>>()));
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
