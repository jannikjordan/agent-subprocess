//! The `check` request and its `checked` answer.

use super::Inbound;
use crate::base::failure::Failure;
use crate::providers::{Provider, Shape, parse_object};
use crate::rules::check::{Selection, check, check_chat, control_lane, has_images};
use crate::rules::local_only::{self, Profile, Route};
use crate::rules::refusal::{RaiseAs, Refusal};
use crate::session::approval;
use crate::system::policy::LocalOnly;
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
    #[cfg(test)]
    pub(crate) fn answer(&self) -> Value {
        self.answer_under(&Ok(LocalOnly::Off))
    }

    /// As the request itself would be answered: "local only" is asked at
    /// admission, so its refusal comes before every rule of the settings.
    pub(crate) fn answer_under(&self, local: &Result<LocalOnly, Failure>) -> Value {
        let lane = self.operation == Operation::Run && control_lane(&self.selection);
        let refusal = self.local_refusal(local).or_else(|| match self.operation {
            Operation::Run => check(&self.selection),
            Operation::Chat => check_chat(&self.selection),
        });
        json!({
            "type": "checked",
            "id": self.id,
            "refusal": refusal.map(|refusal| refusal.to_json()),
            "control_lane": lane,
        })
    }

    /// Refused as a result, as admission refuses a run and a chat.
    fn local_refusal(&self, local: &Result<LocalOnly, Failure>) -> Option<Refusal> {
        let failure = match local {
            Err(failure) => failure.clone(),
            // Without a provider the rules of the settings refuse.
            Ok(local) => {
                let provider = self.selection.get("provider").text().and_then(Provider::parse)?;
                local_only::check(*local, provider, self.asked_of_the_table()).err()?
            }
        };
        Some(Refusal { raise_as: RaiseAs::Result, failure })
    }

    fn asked_of_the_table(&self) -> local_only::Operation {
        if self.operation == Operation::Chat {
            return local_only::Operation::Chat;
        }
        let set = |name| self.selection.get(name);
        local_only::Operation::Run(Route {
            profile: Profile::parse(set("permissions").text().unwrap_or_default()),
            images: has_images(&self.selection),
            native_tools: set("native_tools").truthy() || !set("artifact_dir").is_null(),
            // No setting of a run asks for one.
            extra_arguments: self.selection.executable.as_ref().is_some_and(|words| words.len() > 1),
            api_key: set("auth").text() == Some("api_key"),
            output_schema: !set("output_schema").is_null(),
            reports: !set("reports").is_null(),
            answer_deltas: set("answer_deltas").truthy(),
            turn_limit: !set("max_turns").is_null(),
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
    let known = [
        "type",
        "id",
        "operation",
        "selection",
        "executable",
        // Read by the stdin reader.
        "local_only",
        "require_local_only",
    ];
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
