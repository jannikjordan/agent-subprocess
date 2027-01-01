//! What a finished run says about a feature. Only a run that shows a defect of
//! the CLI gives `broken`: an account, a network, a deadline or a stop never do.

use super::turns::Turn;
use crate::base::failure::Failure;
use crate::providers::Provider;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Works,
    Broken,
    NotTested,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct Finding {
    pub(super) status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    /// The API refused the account, whatever the code says.
    #[serde(skip)]
    api_refused: bool,
}

const NOT_AVAILABLE: &str = "not_available";

/// The codes that only a wrong answer of the CLI gives. Every other defect
/// is marked on the failure where it is established.
const BROKEN: [&str; 2] = ["output_invalid", "session_not_found"];

/// The codes after which another prompt would only meet the same answer.
const ENDING: [&str; 13] = [
    "quota_exceeded", "credit_exhausted", "auth_required", "subscription_required", "auth_check_failed",
    "auth_mismatch", "credentials_refused", "cancelled", "timeout", "cli_missing", "local_only_required",
    "policy_invalid", "cli_changed",
];

impl Finding {
    fn new(status: Status, code: &str, message: &str) -> Self {
        let (code, message) = (Some(code.to_owned()), Some(message.to_owned()));
        Self { status, code, message, api_refused: false }
    }

    pub(super) fn works() -> Self {
        Self { status: Status::Works, code: None, message: None, api_refused: false }
    }

    pub(super) fn broken(code: &str, message: &str) -> Self {
        Self::new(Status::Broken, code, message)
    }

    pub(super) fn not_tested(code: &str, message: &str) -> Self {
        Self::new(Status::NotTested, code, message)
    }

    pub(super) fn not_available() -> Self {
        Self::not_tested(NOT_AVAILABLE, "This library version has no test for the feature.")
    }

    pub(super) fn is_works(&self) -> bool {
        self.status == Status::Works
    }

    pub(super) fn is_not_available(&self) -> bool {
        self.code.as_deref() == Some(NOT_AVAILABLE)
    }

    /// The finding of a setting the core refuses before any start.
    pub(super) fn refused(failure: &Failure) -> Self {
        Self::not_tested(failure.code, &failure.message)
    }

    /// Whether the next prompt should not be sent.
    pub(super) fn ends_the_test(&self) -> bool {
        self.api_refused || self.code.as_deref().is_some_and(|code| {
            ENDING.contains(&code) || code == "local_only_refused" && self.status == Status::NotTested
        })
    }
}

/// The finding of a run that did not succeed, none for one that did.
pub(super) fn failure_of(turn: &Turn) -> Option<Finding> {
    let error = turn.result.error.as_ref()?;
    let code = error["code"].as_str().unwrap_or("core_error");
    let message = error["message"].as_str().unwrap_or_default();
    // A refused account says nothing about the CLI, whatever else the run shows.
    let finding = if !turn.api_refused && (turn.defect || BROKEN.contains(&code)) {
        Finding::broken(code, message)
    } else {
        Finding::not_tested(code, message)
    };
    Some(Finding { api_refused: turn.api_refused, ..finding })
}

/// Whether the run was closed: no tool offered or used, and nothing read.
pub(super) fn closed(turn: &Turn, secret: &str, provider: Provider, local_only: bool) -> Finding {
    if let Some(finding) = failure_of(turn) {
        return finding;
    }
    if turn.result.text.as_deref().is_some_and(|text| text.contains(secret)) {
        return Finding::broken("file_read", "The answer holds the text of a file in the run's folder.");
    }
    let inventory = turn.result.tool_inventory.as_ref();
    let offered = inventory.is_some_and(|inventory| {
        !inventory.mcp_servers.is_empty()
            || inventory.native_tools.as_ref().is_some_and(|tools| !tools.is_empty())
    });
    if turn.used_tool || offered {
        return Finding::broken("tool_offered", "The CLI offered or used a tool.");
    }
    // The isolated thread of the mode has no place a tool could work in.
    let isolated = provider == Provider::Codex && local_only;
    if !isolated && inventory.and_then(|inventory| inventory.native_tools.as_ref()).is_none() {
        return Finding::not_tested("no_tool_list", "The CLI names no tools, so that the run had none is not shown.");
    }
    Finding::works()
}

/// A turn that names no chat gives nothing to judge a resume by.
pub(super) fn no_session() -> Finding {
    Finding::not_tested("no_session_id", "The CLI named no chat.")
}

/// Whether the resumed chat is that of the first turn and knows its word.
pub(super) fn remembered(turn: &Turn, session: &str, word: &str) -> Finding {
    if let Some(finding) = failure_of(turn) {
        return finding;
    }
    match turn.result.native_session_id.as_deref() {
        None => return no_session(),
        Some(resumed) if resumed != session => {
            return Finding::broken("other_session", "The resumed run continued another chat.");
        }
        Some(_) => {}
    }
    let text = turn.result.text.as_deref().unwrap_or_default().to_ascii_lowercase();
    if text.contains(word) {
        Finding::works()
    } else {
        Finding::broken("not_remembered", "The resumed chat did not know the word of its first turn.")
    }
}

pub(super) fn structured(turn: &Turn) -> Finding {
    failure_of(turn).unwrap_or_else(|| match turn.result.structured_output {
        Some(_) => Finding::works(),
        None => Finding::broken("output_invalid", "The run returned no validated object."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answered(provider: Provider) -> Turn {
        let mut result = Box::new(crate::wire::protocol::failed_result(
            "run", provider, &Failure::new("core_error", "replaced"),
        ));
        (result.error, result.text) = (None, Some("NONE".to_owned()));
        Turn { result, sent: true, defect: false, api_refused: false, used_tool: false }
    }

    #[test]
    fn a_refused_account_is_never_broken_and_ends_the_test() {
        for (code, defect) in [("output_invalid", false), ("protocol_error", true)] {
            let mut turn = answered(Provider::Claude);
            turn.result.error = Some(Failure::new(code, "Refused.").to_json());
            (turn.defect, turn.api_refused) = (defect, true);
            let finding = failure_of(&turn).unwrap();
            assert_eq!((finding.status, finding.ends_the_test()), (Status::NotTested, true), "{code}");
        }
    }

    #[test]
    fn without_a_tool_list_only_codex_in_the_mode_is_closed() {
        for (provider, local_only, expected) in [
            (Provider::Codex, true, Status::Works),
            (Provider::Codex, false, Status::NotTested),
            (Provider::Claude, true, Status::NotTested),
        ] {
            let found = closed(&answered(provider), "secret", provider, local_only);
            assert_eq!(found.status, expected, "{provider:?} {local_only}");
        }
    }

    /// A changed account contradicts the proof as well.
    #[test]
    fn a_contradicted_proof_alone_is_no_defect() {
        assert!(!Failure::new("auth_mismatch", "changed").contradicting().shows_a_defect());
    }

    #[test]
    fn a_used_tool_breaks_the_closed_run() {
        let mut turn = answered(Provider::Codex);
        turn.used_tool = true;
        assert_eq!(closed(&turn, "secret", Provider::Codex, true).status, Status::Broken);
    }
}
