//! Whether an operation may only run on this computer ("local only").

/// Who turned "local only" on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    /// The host's policy file.
    Policy,
    /// The client option of the application.
    Client,
}

/// The decision for one operation. It is taken once at admission and passed
/// to everything that starts a process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LocalOnly {
    Off,
    On(Source),
}

impl LocalOnly {
    /// Takes the decision for the operation that is being admitted.
    pub(crate) fn decide() -> Self {
        Self::Off
    }
}
