//! What the admission of "local calls only" reads from an auth request, and how
//! it answers one that it refuses.

use super::{Action, Identity, Method, Request, set_outcome};
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::rules::local_only::Operation;
use serde_json::{Value, json};

impl Identity {
    pub(crate) fn provider(&self) -> Provider {
        self.provider
    }

    /// The operation of `request` for the "local only" table.
    pub(crate) fn operation(&self, request: &Request) -> Operation {
        let extra_arguments = request.executable.as_ref().is_some_and(|words| words.len() > 1);
        match self.action {
            Action::Status => Operation::Probe { extra_arguments },
            Action::SignIn => Operation::SignIn {
                by_code: request.method == Some(Method::by_code(self.provider)),
                extra_arguments,
            },
            Action::SignOut => Operation::SignOut { extra_arguments },
        }
    }

    /// The result of a request that was refused before it started anything.
    pub(crate) fn refused(&self, failure: Failure) -> Value {
        let mut result = self.envelope();
        result["status"] = json!("unknown");
        result["plan"] = Value::Null;
        result["cancellation"] = Value::Null;
        set_outcome(&mut result, Some(failure));
        result
    }
}
