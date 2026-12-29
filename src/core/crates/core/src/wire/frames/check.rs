//! The `check` request and its `checked` answer.

use super::Inbound;
use crate::providers::{Shape, parse_object};
use crate::rules::check::{Selection, check, check_chat, control_lane};
use crate::session::approval;
use crate::wire::fields::{executable, is_wire_id};
use serde_json::{Value, json};

/// A validated `check` frame.
#[derive(Debug)]
pub struct CheckFrame {
    id: String,
    operation: Operation,
    selection: Selection,
}

/// What a check asks about, and what may follow it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Run,
    Chat,
}

/// The one request that may follow a check.
pub(crate) struct Asked {
    id: String,
    operation: Operation,
}

impl Asked {
    /// Nothing, or the run or chat that was asked about.
    pub(crate) fn allows(&self, next: &Inbound) -> bool {
        match (self.operation, next) {
            (_, Inbound::Eof) => true,
            (Operation::Run, Inbound::Run(run)) => run.run_id == self.id,
            (Operation::Run, Inbound::InvalidRun { run_id, .. }) => *run_id == self.id,
            (Operation::Chat, Inbound::OpenSession(identity, _)) => identity.run_id == self.id,
            _ => false,
        }
    }
}

impl CheckFrame {
    pub(crate) fn asked(&self) -> Asked {
        Asked {
            id: self.id.clone(),
            operation: self.operation,
        }
    }

    /// The `checked` frame that answers this one.
    pub(crate) fn answer(&self) -> Value {
        let (refusal, lane) = match self.operation {
            Operation::Run => (check(&self.selection), control_lane(&self.selection)),
            Operation::Chat => (check_chat(&self.selection), false),
        };
        json!({
            "type": "checked",
            "id": self.id,
            "refusal": refusal.map(|refusal| refusal.to_json()),
            "control_lane": lane,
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
    let known = ["type", "id", "operation", "selection", "executable"];
    if !frame.keys().all(|name| known.contains(&name.as_str())) {
        return None;
    }
    let operation = match frame.get("operation")?.as_str()? {
        "run" => Operation::Run,
        "open_session" => Operation::Chat,
        _ => return None,
    };
    let id = frame.get("id")?.as_str().filter(|id| is_wire_id(id))?.to_owned();
    let members = frame.get("selection")?.as_object()?;
    let mut selection = match operation {
        Operation::Run => Selection::read(members)?,
        Operation::Chat => Selection::read_chat(members)?,
    };
    // No setting: only the test seam's evidence depends on it.
    selection.executable = executable(frame.get("executable")).ok()?;
    // The test fixture that opens a policy cell for a chat opens it for its check.
    selection.policy_fixture = operation == Operation::Chat && approval::policy_fixture(&frame);
    Some(CheckFrame {
        id,
        operation,
        selection,
    })
}
