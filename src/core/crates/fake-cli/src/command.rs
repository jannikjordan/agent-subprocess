//! A command of Claude Code in a session script. It runs only where the
//! message's content is its plain text; the same words as a content block go
//! to the model, which spends one turn.

use serde_json::{Map, Value};

/// Judge the received `frame` and set `turns` for the script's result.
pub(crate) fn take(command: &Value, frame: &Value, vars: &mut Map<String, Value>) -> bool {
    let taken = frame.pointer("/message/content") == Some(command);
    vars.insert("turns".to_owned(), u64::from(!taken).into());
    taken
}

/// A step whose `as_command` names the way the input did not go.
pub(crate) fn skips(step: &Map<String, Value>, taken: bool) -> bool {
    step.get("as_command").and_then(Value::as_bool).is_some_and(|wanted| wanted != taken)
}
