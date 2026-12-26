//! What Codex reports about the account.

use super::*;

/// What Codex tells a chat about its account, which the chat never asks for.
#[derive(Default)]
pub(super) struct ChatAccount {
    pub(super) plan: Option<String>,
    /// The opened thread uses the OpenAI provider that the account belongs to.
    pub(super) openai_route: bool,
}

impl ChatAccount {
    /// Whether `message` agrees with one subscription, or `None` if it says
    /// nothing about the account.
    pub(super) fn consistent(&mut self, message: &Message, thread: &str) -> Option<bool> {
        let accepted = |failure: Option<Failure>| {
            failure.is_none_or(|failure| !crate::account::auth::invalidates_source(failure.code))
        };
        let (method, params) = match message {
            Message::Notification { method, params } => {
                (method.as_str(), params.as_ref().unwrap_or(&Value::Null))
            }
            // The session can stop before it reports a rejected request.
            Message::Error { error, .. } => {
                return (!accepted(Some(remote_failure(error, None)))).then_some(false);
            }
            _ => return None,
        };
        match method {
            "account/updated" | "account/login/completed" => Some(match &self.plan {
                Some(plan) => account_drift(plan, message).is_ok(),
                None => {
                    self.plan = (method == "account/updated")
                        .then(|| crate::account::auth::codex_reported_plan(params))
                        .flatten();
                    self.plan.is_some()
                }
            }),
            _ if params["threadId"] != thread => None,
            SETTINGS_UPDATED => Some(
                params["threadSettings"]
                    .get("modelProvider")
                    .is_none_or(|provider| provider == "openai"),
            ),
            "turn/completed" => Some(accepted(turn_failure(&params["turn"]["error"]))),
            "error" if params["willRetry"] != true => Some(accepted(turn_failure(&params["error"]))),
            _ => None,
        }
    }
}

/// Configured runs keep the account `account/read` proved. Any other account
/// report fails closed, through the same path as settings drift.
pub(in crate::providers::codex_app_server) fn account_drift(plan: &str, message: &Message) -> std::result::Result<(), Failure> {
    let Message::Notification { method, params } = message else {
        return Ok(());
    };
    let params = params.as_ref().unwrap_or(&Value::Null);
    match method.as_str() {
        "account/updated"
            if params["authMode"] == "chatgpt"
                && params["planType"]
                    .as_str()
                    .is_some_and(|reported| reported.eq_ignore_ascii_case(plan)) =>
        {
            Ok(())
        }
        "account/updated" if params["authMode"].is_null() => Err(Failure::new(
            "auth_required",
            "Codex signed out during this run. Sign in using the provider CLI and retry.",
        )),
        "account/updated" | "account/login/completed" => Err(account_changed()),
        _ => Ok(()),
    }
}

pub(in crate::providers::codex_app_server) fn account_changed() -> Failure {
    Failure::new(
        "subscription_required",
        "Codex reported a different account during this run.",
    )
}

#[cfg(test)]
mod chat_account_tests {
    use super::*;

    #[test]
    fn a_rejected_request_contradicts_the_account_only_for_its_sign_in() {
        for (text, expected) in [
            ("401 Unauthorized", Some(false)),
            ("no active turn to interrupt", None),
        ] {
            let frame = json!({"id":7,"error":{"code":-32603,"message":text}}).to_string();
            let message = Message::decode(frame.as_bytes()).unwrap();
            assert_eq!(ChatAccount::default().consistent(&message, "thread"), expected, "{text}");
        }
    }
}
