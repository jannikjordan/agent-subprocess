//! Public failures and the internal error type that also carries OS errors.

use serde_json::{Value, json};
use std::io;

/// A failure whose code and message are safe for SDK-facing results.
///
/// Messages are short fixed summaries. They never contain raw provider
/// records, stderr, prompt text or account identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
    reason: Option<&'static str>,
    setting: Option<Box<(Option<String>, &'static str)>>,
    /// When a limit resets, as ISO time.
    resets_at: Option<Box<str>>,
    /// The CLI reported something that contradicts the proof of "local calls only".
    contradiction: bool,
    /// The CLI itself showed the defect this failure is about.
    defect: bool,
    /// The refusal holds for every CLI of the account, whichever is tried.
    account_wide: bool,
    /// The CLI's connection ended: its input was closed or its output was over.
    connection_ended: bool,
}

impl Failure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            reason: None,
            setting: None,
            resets_at: None,
            contradiction: false,
            defect: false,
            account_wide: false,
            connection_ended: false,
        }
    }

    /// Mark the failure of a write by its kind: a broken pipe ends the connection.
    pub(crate) fn from_write(mut self, kind: io::ErrorKind) -> Self {
        self.connection_ended = kind == io::ErrorKind::BrokenPipe;
        self
    }

    /// Mark or unmark that the CLI's connection ended, as by the end of its output.
    pub(crate) fn ended(mut self, ended: bool) -> Self {
        self.connection_ended = ended;
        self
    }

    pub(crate) fn connection_ended(&self) -> bool {
        self.connection_ended
    }

    pub(crate) fn contradicting(mut self) -> Self {
        self.contradiction = true;
        self
    }

    /// The same refusal, for a reason that says nothing about the version.
    pub(crate) fn not_contradicting(mut self) -> Self {
        self.contradiction = false;
        self
    }

    /// Set where the defect is established: a tool the run must not have, a
    /// record that is none, another chat than the one asked for. A failure
    /// that the account, the network or missing evidence can cause has no mark.
    pub(crate) fn defect(mut self) -> Self {
        self.defect = true;
        self
    }

    /// Take the mark back where the evidence is not complete.
    pub(crate) fn without_defect(mut self) -> Self {
        self.defect = false;
        self
    }

    /// The failure of another chat than the one asked for. A missing ID shows nothing.
    pub(crate) fn differing_chat(self, reported: Option<&str>, asked: Option<&str>) -> Self {
        let differs = reported
            .filter(|reported| !reported.is_empty())
            .zip(asked)
            .is_some_and(|(reported, asked)| reported != asked);
        if differs { self.defect() } else { self }
    }

    pub(crate) fn shows_a_defect(&self) -> bool {
        self.defect
    }

    pub(crate) fn contradicts_the_proof(&self) -> bool {
        self.contradiction
    }

    pub(crate) fn account_wide(mut self) -> Self {
        self.account_wide = true;
        self
    }

    pub(crate) fn is_account_wide(&self) -> bool {
        self.account_wide
    }

    /// The request asks for something this route cannot do.
    pub(crate) fn unsupported(message: impl Into<String>) -> Self {
        Self::new("unsupported_setting", message)
    }

    /// The request itself is wrong.
    pub(crate) fn invalid_request(message: impl Into<String>) -> Self {
        Self::new("invalid_request", message)
    }

    /// Claude answered the text itself, as a command it does not run here.
    pub(crate) fn command_refused() -> Self {
        Self::invalid_request(
            "Claude Code took this text as a command it does not run here. \
             The model did not see it. Put a word before the slash to send it as text.",
        )
    }

    /// No usable CLI of the requested provider was found.
    pub(crate) fn cli_missing() -> Self {
        Self::new("cli_missing", "Install the requested official provider CLI.")
    }

    /// The executable is not a launcher Windows can start directly.
    pub(crate) fn native_launcher_required() -> Self {
        Self::unsupported("Windows requires a native .exe provider launcher.")
    }

    /// The operating system refused to start or reach the CLI.
    pub(crate) fn permission_denied() -> Self {
        Self::new("permission_denied", "The host denied access to the CLI.")
    }

    /// The CLI could not be run, for any other reason of the operating system.
    pub(crate) fn provider_unrunnable() -> Self {
        Self::new("provider_error", "The host could not run the provider CLI.")
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn preferences_unreadable() -> Self {
        Self::new("core_error", "The preferences could not be read.")
    }

    /// The working directory of a request is no existing folder.
    pub(crate) fn missing_directory() -> Self {
        Self::invalid_request("Choose an existing working directory.")
    }

    /// A request frame the core could not read at all.
    pub(crate) fn unreadable_frame() -> Self {
        Self::invalid_request("The request frame is invalid.")
    }

    pub fn cancelled() -> Self {
        Self::new("cancelled", "The run was cancelled.")
    }

    pub fn timeout() -> Self {
        Self::new("timeout", "The run exceeded its deadline.")
    }

    pub fn protocol(message: &str) -> Self {
        Self::new("protocol_error", message)
    }

    /// The request frame broke the protocol after the core accepted it.
    pub fn invalid_frame() -> Self {
        Self::new("invalid_request", "The SDK sent an invalid protocol frame.")
    }

    pub(crate) fn reason(&self) -> Option<&'static str> {
        self.reason
    }

    /// What to do about a refused setting.
    pub(crate) fn remedy(&self) -> Option<&'static str> {
        self.setting.as_deref().map(|setting| setting.1)
    }

    pub(crate) fn with_reason(mut self, reason: &'static str) -> Self {
        self.reason = Some(reason);
        self
    }

    /// Add a sentence to the message.
    pub(crate) fn with_note(mut self, note: &str) -> Self {
        self.message = format!("{} {note}", self.message);
        self
    }

    pub(crate) fn with_native_tool(
        mut self,
        tool: impl Into<String>,
        reason: &'static str,
        remedy: &'static str,
    ) -> Self {
        self.reason = Some(reason);
        self.setting = Some(Box::new((Some(tool.into()), remedy)));
        self
    }

    pub(crate) fn with_resets_at(mut self, resets_at: Option<String>) -> Self {
        self.resets_at = resets_at.map(String::into_boxed_str);
        self
    }

    pub(crate) fn with_remedy(mut self, remedy: &'static str) -> Self {
        self.setting = Some(Box::new((None, remedy)));
        self
    }

    pub fn to_json(&self) -> Value {
        let mut frame = json!({ "code": self.code, "message": self.message });
        if let Some(reason) = self.reason {
            frame["reason"] = json!(reason);
        }
        if let Some((tool, remedy)) = self.setting.as_deref() {
            if let Some(tool) = tool {
                frame["tool"] = json!(tool);
            }
            frame["remedy"] = json!(remedy);
        }
        if let Some(resets_at) = &self.resets_at {
            frame["resets_at"] = json!(resets_at);
        }
        frame
    }
}

/// An operation error: a public failure, or an OS error the caller maps.
///
/// The split mirrors the reference implementation, where some callers retry
/// or reclassify OS errors (a discovery candidate that cannot start is
/// skipped) while failures always propagate.
#[derive(Debug)]
pub enum Error {
    Fail(Failure),
    Os(io::Error),
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        Self::Fail(failure)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Os(error)
    }
}

impl Error {
    /// The public failure for this error, mapping OS errors by kind.
    pub fn into_failure(self) -> Failure {
        match self {
            Self::Fail(failure) => failure,
            Self::Os(error) => os_failure(&error),
        }
    }

    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Fail(failure) => Some(failure.code),
            Self::Os(_) => None,
        }
    }
}

/// Classify an OS error from starting or reaching a provider CLI.
pub fn os_failure(error: &io::Error) -> Failure {
    match error.kind() {
        io::ErrorKind::NotFound => Failure::cli_missing(),
        io::ErrorKind::PermissionDenied => Failure::permission_denied(),
        _ => Failure::provider_unrunnable().from_write(error.kind()),
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_differing_chat_is_a_defect() {
        let cases = [(Some("b"), Some("a"), true), (Some("a"), Some("a"), false), (Some(""), Some("a"), false),
            (None, Some("a"), false), (Some("b"), None, false)];
        for (reported, asked, defect) in cases {
            let failure = Failure::protocol("Other.").differing_chat(reported, asked);
            assert_eq!(failure.shows_a_defect(), defect, "{reported:?} {asked:?}");
        }
    }
}
