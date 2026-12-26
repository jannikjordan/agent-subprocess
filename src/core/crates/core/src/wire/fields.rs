//! Readers of single request members.

use serde_json::{Map, Value};

pub(crate) fn is_wire_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn optional_string(frame: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    match frame.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(()),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModelSelection {
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl ModelSelection {
    pub fn parse(frame: &Map<String, Value>) -> Result<Self, ()> {
        Ok(Self {
            model: optional_string(frame, "model")?,
            effort: optional_string(frame, "effort")?,
        })
    }
}

/// A member that, when present, must be a string: unlike `model`, null is
/// not absence.
pub(crate) fn string_if_present(
    frame: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, ()> {
    match frame.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(()),
    }
}

pub(super) fn persistent(frame: &Map<String, Value>) -> Result<bool, ()> {
    match frame.get("session").map(Value::as_str) {
        None | Some(Some("ephemeral")) => Ok(false),
        Some(Some("persistent")) => Ok(true),
        Some(_) => Err(()),
    }
}

pub(crate) fn deadline(frame: &Map<String, Value>) -> Result<f64, ()> {
    match frame.get("deadline_seconds").and_then(Value::as_f64) {
        Some(seconds) if seconds > 0.0 && seconds.is_finite() => Ok(seconds),
        _ => Err(()),
    }
}

pub(crate) fn executable(value: Option<&Value>) -> Result<Option<Vec<String>>, ()> {
    let Some(value) = value else { return Ok(None) };
    let items = value.as_array().ok_or(())?;
    let argv = items
        .iter()
        .map(|item| item.as_str().map(str::to_owned).ok_or(()))
        .collect::<Result<Vec<_>, ()>>()?;
    if argv.first().is_none_or(String::is_empty) {
        return Err(());
    }
    Ok(Some(argv))
}
