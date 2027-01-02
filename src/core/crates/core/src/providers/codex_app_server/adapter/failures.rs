//! The public failures of the App Server, without the provider's text.

use super::*;

/// Classify a native turn error by its structured kind, then by its message.
/// Only fixed public messages leave; the provider's text stays private.
pub(in crate::providers::codex_app_server) fn turn_failure(error: &Value) -> Option<Failure> {
    typed_turn_failure(error)
        .or_else(|| error["message"].as_str().and_then(crate::providers::recognized_error))
}

/// The API status a turn error carries, if it carries one.
pub(in crate::providers::codex_app_server) fn http_status(error: &Value) -> Option<u64> {
    error["codexErrorInfo"]
        .as_object()
        .and_then(|kinds| kinds.values().next())
        .and_then(|kind| kind["httpStatusCode"].as_u64())
}

/// The half of a turn error that Codex types, without reading its prose.
pub(in crate::providers::codex_app_server) fn typed_turn_failure(error: &Value) -> Option<Failure> {
    let info = &error["codexErrorInfo"];
    let status = http_status(error);
    let phrase = match (info.as_str(), status) {
        (
            Some(
                "usageLimitExceeded"
                | "rateLimitExceeded"
                | "apiKeySpendLimitExceeded"
                | "projectSpendLimitExceeded"
                | "organizationSpendLimitExceeded"
                | "gatewaySpendLimitExceeded",
            ),
            _,
        )
        | (_, Some(429)) => Some("usage limit"),
        (Some("unauthorized"), _) | (_, Some(401)) => Some("unauthorized"),
        _ => None,
    };
    phrase.and_then(crate::providers::recognized_error)
}

pub(in crate::providers::codex_app_server) fn turn_outcome(params: &Value) -> Result<&'static str> {
    match params["turn"]["status"].as_str() {
        Some("completed") => Ok("completed"),
        Some("interrupted") => Ok("interrupted"),
        Some("failed") => Ok("failed"),
        _ => Err(Failure::protocol("Codex returned an invalid turn outcome.").into()),
    }
}

pub(super) fn name_ack(result: &Value) -> Result<()> {
    if !result.is_object() {
        return Err(unexpected_response().into());
    }
    Ok(())
}

pub(super) fn write_failure(error: std::io::Error) -> Error {
    exchange_failure("session", ExchangeError::Write(error)).into()
}

pub(super) fn unexpected_control() -> Failure {
    Failure::new(
        "core_error",
        "Codex received an unexpected session control.",
    )
}

pub(in crate::providers::codex_app_server) fn unexpected_response() -> Failure {
    Failure::protocol("Codex returned an unexpected App Server response.")
}

pub(super) fn control_timeout() -> Failure {
    Failure::new("provider_error", "A Codex App Server request timed out.")
}

pub(super) fn exchange_failure(stage: &'static str, error: ExchangeError) -> Failure {
    let written = match &error {
        ExchangeError::Write(error) => error.kind(),
        _ => std::io::ErrorKind::Other,
    };
    let (code, problem) = match error {
        ExchangeError::Timeout => ("timeout", "timed out"),
        ExchangeError::Read(rpc::ReadError::Io(..)) => ("provider_error", "could not read stdout"),
        ExchangeError::Write(..) => ("provider_error", "could not write stdin"),
        ExchangeError::Eof => ("provider_error", "reached end of stdout"),
        ExchangeError::InitializeRejected(..) => ("provider_error", "was rejected"),
        ExchangeError::Read(rpc::ReadError::InvalidMessage) => {
            ("protocol_error", "returned an invalid JSON-RPC frame")
        }
        ExchangeError::Read(rpc::ReadError::LineTooLong) => {
            ("protocol_error", "returned an oversized JSON-RPC frame")
        }
        ExchangeError::Read(rpc::ReadError::UnterminatedLine) => {
            ("protocol_error", "returned an unterminated JSON-RPC frame")
        }
        ExchangeError::InvalidInitializeResult => {
            ("protocol_error", "returned invalid handshake fields")
        }
        ExchangeError::UnexpectedResponse => ("protocol_error", "returned an unexpected response"),
    };
    Failure::new(code, format!("Codex App Server {stage} {problem}.")).from_write(written)
}

pub(in crate::providers::codex_app_server) fn remote_failure(error: &RemoteError, resume: Option<&str>) -> Failure {
    if error.code == -32600
        && resume
            .is_some_and(|id| error.message == format!("thread {id} already has an active writer"))
    {
        return Failure::new(
            "session_busy",
            "Another Codex process is writing to this session.",
        );
    }
    resume
        .filter(|_| error.code == -32600)
        .and_then(|id| missing_session_failure(Provider::Codex, &error.message, id))
        .or_else(|| crate::providers::recognized_error(&error.message))
        .unwrap_or_else(|| Failure::new("provider_error", "Codex rejected an App Server request."))
}
