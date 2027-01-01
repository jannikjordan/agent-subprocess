//! A command of Claude Code in a session script. It runs only where the
//! message's content is its plain text; the same words as a content block go
//! to the model, which spends one turn.

use super::Session;
use serde_json::{Map, Value, json};

impl Session<'_> {
    /// Store the values `capture` names, by JSON pointer into `frame`, and judge it where
    /// the step names a command: `turns` is what the script's result reports.
    pub(super) fn capture(&mut self, step: &Map<String, Value>, frame: &Value) -> Result<(), String> {
        if let Some(command) = step.get("command") {
            let turns = u64::from(frame.pointer("/message/content") != Some(command));
            self.vars.insert("turns".to_owned(), turns.into());
        }
        let Some(captures) = step.get("capture").and_then(Value::as_object) else {
            return Ok(());
        };
        for (name, pointer) in captures {
            let pointer = pointer.as_str().ok_or("capture pointers must be strings")?;
            let value = frame
                .pointer(pointer)
                .ok_or_else(|| format!("frame {frame} has no {pointer}"))?;
            self.vars.insert(name.clone(), value.clone());
        }
        self.observer
            .record(json!({ "captured": step.get("capture") }))
    }
}

/// A step whose `as_command` names the way the input did not go.
pub(super) fn skips(step: &Map<String, Value>, vars: &Map<String, Value>) -> bool {
    let taken = vars.get("turns").is_none_or(|turns| turns == 0);
    step.get("as_command").and_then(Value::as_bool).is_some_and(|wanted| wanted != taken)
}
