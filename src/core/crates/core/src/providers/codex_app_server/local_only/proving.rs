//! What the proof of a version judges differently from a run: it sends no
//! prompt, and it tells what contradicts the mode from what is only missing.

use super::super::held::{HeldTurn, Route};
use super::super::proof::{same_settings, shows_other_settings};
use super::{Chat, LocalText, Run, own_instructions, unproven};
use crate::base::failure::Failure;
use crate::system::claims::Store;
use serde_json::Value;
use std::ffi::OsString;

/// The proof of a version: the checks of a run's thread and no prompt. An
/// account that is signed out passes, and what the computer or the account set
/// up says nothing about the version. `store` is the claimed account folder.
pub(crate) fn qualification(
    private: &str,
    store: Store,
    environment: Vec<(OsString, OsString)>,
) -> Result<HeldTurn<LocalText>, Failure> {
    let chat = Chat::Ephemeral;
    let account_folder = store.bound_path().ok_or_else(unproven)?.to_owned();
    let run = Run { chat, private, account_folder, environment, output_schema: None, live_text: false, compact: false };
    Ok(HeldTurn::promptless(LocalText { store, ..LocalText::new(run, true) }))
}

impl LocalText {
    /// The opened thread as the proof of a version judges it: every part is
    /// shown as asked, missing or shown otherwise, and a contradiction wins.
    pub(super) fn judge_thread(&self, opened: &Value) -> Result<(), Failure> {
        let thread = &opened["thread"];
        let sandbox = &opened["sandbox"];
        let text = |value: &Value, expected: &str| value.as_str().map(|value| value == expected);
        let empty = |value: &Value| value.as_array().map(Vec::is_empty);
        let path = match thread.get("path") {
            Some(Value::Null) => Some(true),
            Some(Value::String(path)) if !path.is_empty() => Some(false),
            _ => None,
        };
        let network = match sandbox.get("networkAccess") {
            None => Some(true),
            Some(access) => access.as_bool().map(|access| !access),
        };
        let parts = [
            thread["id"].as_str().filter(|id| !id.is_empty()).map(|_| true),
            thread["ephemeral"].as_bool(),
            path,
            empty(&thread["environments"]),
            text(&opened["modelProvider"], "openai"),
            text(&opened["approvalPolicy"], "never"),
            text(&sandbox["type"], "readOnly"),
            network,
            opened.get("runtimeWorkspaceRoots").map_or(Some(true), empty),
            match opened.get("serviceTier") {
                None | Some(Value::Null) => Some(true),
                Some(tier) => text(tier, "default"),
            },
        ];
        if parts.contains(&Some(false)) {
            return Err(self.other_settings());
        }
        if parts.contains(&None) {
            return Err(unproven());
        }
        own_instructions(opened, &self.account_folder)
            .map_err(|failure| self.of_the_computer(failure))
    }

    /// Whether a settings notice repeats what was asked. The thread of a proof
    /// asks for no model and no effort, so any may be named once it is asked.
    pub(super) fn keeps_settings(&self, settings: &Value) -> bool {
        if !self.qualifies || self.asked.is_null() {
            return same_settings(settings, &self.asked);
        }
        let mut asked = self.asked.clone();
        asked["model"] = settings["model"].clone();
        asked["config"]["model_reasoning_effort"] = settings["effort"].clone();
        same_settings(settings, &asked)
    }

    /// The refusal of a settings notice that does not keep what was asked.
    pub(super) fn changed_settings(&self, settings: &Value) -> Result<(), Failure> {
        if self.keeps_settings(settings) {
            return Ok(());
        }
        let other = shows_other_settings(settings);
        Err(self.failed(other, "Codex changed the settings of the thread"))
    }
}
