//! The `check` request and its `checked` answer.

use super::Inbound;
use crate::providers::{Shape, parse_object};
use crate::rules::check::{Selection, check, control_lane};
use crate::wire::fields::is_wire_id;
use serde_json::{Value, json};

/// A validated `check` frame.
#[derive(Debug)]
pub struct CheckFrame {
    pub(crate) id: String,
    selection: Selection,
}

impl CheckFrame {
    /// The `checked` frame that answers this one.
    pub(crate) fn answer(&self) -> Value {
        json!({
            "type": "checked",
            "id": self.id,
            "refusal": check(&self.selection).map(|refusal| refusal.to_json()),
            "control_lane": control_lane(&self.selection),
        })
    }
}

/// Nothing is passed over: an unknown member, operation or marker, or a
/// repeated key, makes the whole frame invalid.
pub(super) fn parse_check_frame(text: &str) -> Inbound {
    read(text).map_or(Inbound::Invalid, Inbound::Check)
}

fn read(text: &str) -> Option<CheckFrame> {
    let frame = parse_object(text, &Shape::Unique)?;
    let known = ["type", "id", "operation", "selection"];
    if !frame.keys().all(|name| known.contains(&name.as_str()))
        || frame.get("operation")?.as_str()? != "run"
    {
        return None;
    }
    let id = frame.get("id")?.as_str().filter(|id| is_wire_id(id))?.to_owned();
    let selection = Selection::read(frame.get("selection")?.as_object()?)?;
    Some(CheckFrame { id, selection })
}
