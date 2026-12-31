//! Whether an installed version starts and fits the library. It is a check
//! before the first prompt: nothing is sent to a model.

use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::system::policy::LocalOnly;
use crate::system::process::Stop;
use serde::Serialize;
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Status {
    Ok,
    /// The version cannot be used with this library.
    Unfit,
    /// Nothing speaks against the version, but it could not be checked.
    Unproven,
}

#[derive(Debug, Serialize)]
pub(crate) struct Check {
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl Check {
    fn new(status: Status, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code: Some(code), message: Some(message.into()) }
    }

    fn ok() -> Self {
        Self { status: Status::Ok, code: None, message: None }
    }

    fn unproven(failure: &Failure) -> Self {
        Self::new(Status::Unproven, failure.code, failure.message.clone())
    }

    /// The launcher is gone or reaches no file.
    pub(crate) fn gone() -> Self {
        Self::new(Status::Unfit, "cli_missing", "The update left no executable behind.")
    }

    /// Two probes under the conditions of the old version got no version.
    pub(crate) fn no_start() -> Self {
        let message = "The new version did not start or reported no version.";
        Self::new(Status::Unfit, "provider_error", message)
    }
}

/// Whether `executable` declares every option the library launches it with. Only a
/// missing one is `unfit`: a probe that was stopped or ran out of time, or an
/// account that cannot be read, says nothing about the version. Only an unsafe
/// cleanup is an error.
pub(crate) async fn fits(
    provider: Provider,
    executable: String,
    local_only: LocalOnly,
    stop: &Stop,
    deadline: Instant,
) -> Result<Check, Failure> {
    let info = crate::run::operation::provider_info_with_models(
        provider,
        Some(std::slice::from_ref(&executable)),
        (false, false, local_only),
        None,
        stop,
        deadline,
    )
    .await;
    match info.error {
        Some(error) if error.code == "auth_cleanup_unsafe" => Err(error),
        _ if info.compatible => Ok(Check::ok()),
        Some(error) if error.code == "unsupported_setting" => {
            Ok(Check::new(Status::Unfit, error.code, error.message))
        }
        Some(error) => Ok(Check::unproven(&error)),
        None => Ok(Check::unproven(&Failure::cli_missing())),
    }
}
