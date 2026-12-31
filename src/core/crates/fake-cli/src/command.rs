//! A command of Claude Code in a session script. It runs only where the
//! message's content is its plain text; the same words as a content block go
//! to the model, which spends one turn.

use serde_json::{Map, Value};

/// Judge the received `frame`: `turns` is what the script's result reports.
pub(crate) fn take(command: &Value, frame: &Value, vars: &mut Map<String, Value>) {
    let turns = u64::from(frame.pointer("/message/content") != Some(command));
    vars.insert("turns".to_owned(), turns.into());
}

/// A step whose `as_command` names the way the input did not go.
pub(crate) fn skips(step: &Map<String, Value>, vars: &Map<String, Value>) -> bool {
    let taken = vars.get("turns").is_none_or(|turns| turns == 0);
    step.get("as_command").and_then(Value::as_bool).is_some_and(|wanted| wanted != taken)
}
