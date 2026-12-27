//! A refused setting, and how an SDK reports it.

use crate::base::failure::Failure;
use serde_json::{Value, json};

/// Which of an SDK's two ways a refusal takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RaiseAs {
    /// A setting error, raised before a run exists.
    Setting,
    /// A session error, raised before a chat exists.
    Session,
    /// The failed result of the run and its `finished` event.
    Result,
}

/// Why the settings of a run or chat are not allowed.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) raise_as: RaiseAs,
    pub(crate) failure: Failure,
}

impl Refusal {
    /// The `refusal` member of a `checked` frame, with every field present.
    pub(crate) fn to_json(&self) -> Value {
        let mut frame = self.failure.to_json();
        for key in ["reason", "tool", "remedy"] {
            if frame.get(key).is_none() {
                frame[key] = Value::Null;
            }
        }
        frame["raise_as"] = json!(match self.raise_as {
            RaiseAs::Setting => "setting",
            RaiseAs::Session => "session",
            RaiseAs::Result => "result",
        });
        frame
    }
}
