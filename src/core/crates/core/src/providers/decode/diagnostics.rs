//! Turns provider diagnostics into public failures.

use crate::base::failure::Failure;
use crate::providers::Provider;

/// Whether `diagnostic` is the provider's startup report that it found no
/// session `id` (S0 C3 and X4). `id` is a canonical UUID.
pub(in crate::providers) fn missing_session(provider: Provider, diagnostic: &str, id: &str) -> bool {
    let phrase = match provider {
        Provider::Claude => "no conversation found with session id: ",
        Provider::Codex => "no rollout found for thread id ",
    };
    let message = diagnostic.to_lowercase();
    let named = format!("{phrase}{id}");
    message.match_indices(&named).any(|(index, _)| {
        // The ID ends where the UUID ends, not inside a longer token.
        message[index + named.len()..]
            .chars()
            .next()
            .is_none_or(|next| !next.is_ascii_alphanumeric() && next != '-')
    })
}

pub(crate) fn missing_session_failure(
    provider: Provider,
    diagnostic: &str,
    id: &str,
) -> Option<Failure> {
    missing_session(provider, diagnostic, id).then(|| {
        Failure::new(
            "session_not_found",
            "The CLI found no session with this ID.",
        )
    })
}

/// Classify a provider diagnostic into a public failure, if recognized.
pub fn recognized_error(diagnostic: &str) -> Option<Failure> {
    let message = diagnostic.to_lowercase();
    let contains = |phrases: &[&str]| phrases.iter().any(|phrase| message.contains(phrase));
    if contains(&[
        "unknown option",
        "unknown configuration field",
        "unexpected argument",
        "invalid value",
        "invalid effort",
        "unknown model",
        "model not found",
        "model is not supported",
        "model is not available",
        "does not support this model",
        "not supported when using codex",
    ]) {
        return Some(Failure::new(
            "unsupported_setting",
            "The CLI rejected a requested setting.",
        ));
    }
    if contains(&[
        "not logged in",
        "please log in",
        "please login",
        "authentication required",
        "unauthorized",
        "invalid api key",
        "missing api key",
        "please run /login",
        "not authenticated",
        "authentication_error",
        "login required",
    ]) {
        return Some(Failure::new(
            "auth_required",
            "Sign in using the provider CLI and retry.",
        ));
    }
    if contains(&[
        "rate limit",
        "rate_limit",
        "usage limit",
        "hit your limit",
        "quota exceeded",
        "insufficient_quota",
        "credit balance",
        "resource_exhausted",
        "status 429",
    ]) {
        return Some(Failure::new(
            "quota_exceeded",
            "The provider reported a usage or rate limit.",
        ));
    }
    None
}

pub(in crate::providers) fn claude_api_status(status: u64) -> Option<Failure> {
    match status {
        401 => recognized_error("authentication required"),
        429 => recognized_error("status 429"),
        _ => None,
    }
}

pub(in crate::providers) fn claude_api_diagnostic(text: &str) -> Option<Failure> {
    let text = text.trim().to_ascii_lowercase();
    let diagnostic = text.strip_prefix("api error: ").unwrap_or(&text);
    // Schema diagnostics can include arbitrary field names and values. Only
    // classify a status at the diagnostic boundary or a native account message.
    let status = text
        .strip_prefix("api error: ")
        .or_else(|| text.strip_prefix("status "))
        .and_then(|status| status.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|code| code.parse().ok());
    status
        .and_then(claude_api_status)
        .or_else(|| match diagnostic.trim_end_matches('.') {
            "please log in" | "not logged in" | "authentication required" => claude_api_status(401),
            "rate limit exceeded" | "usage limit exceeded" | "quota exceeded" => {
                claude_api_status(429)
            }
            _ => None,
        })
}

pub(crate) fn output_invalid() -> Failure {
    Failure::new(
        "output_invalid",
        "The CLI did not return valid structured output.",
    )
}
