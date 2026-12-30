//! Whether an operation may only run on this computer ("local only").

#[cfg(unix)]
mod read;
#[cfg(all(test, unix))]
pub(crate) use read::TEST_ROOT;

use crate::base::failure::Failure;
use crate::rules::local_only as rules;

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

/// What the client of a request asks for. It can only make the host stricter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Asked {
    /// Turn the mode on for this request.
    pub(crate) local_only: bool,
    /// Refuse unless the host's policy file turned the mode on.
    pub(crate) require: bool,
}

impl Asked {
    /// What two frames of one exchange ask for together.
    pub(crate) fn and(self, other: Self) -> Self {
        Self {
            local_only: self.local_only || other.local_only,
            require: self.require || other.require,
        }
    }
}

impl LocalOnly {
    /// Takes the decision for the operation that is being admitted. The
    /// dispatcher alone calls it, once, and every operation that may start a
    /// process takes the result as a parameter.
    pub(crate) fn decide(asked: Asked) -> Result<Self, Failure> {
        #[cfg(unix)]
        let wished = asked.local_only || asked.require;
        let host = read::host(wished).map_err(|error| {
            if read::filesystem_rejected(&error) {
                rules::policy_filesystem()
            } else {
                rules::policy_invalid()
            }
        });
        #[cfg(not(unix))]
        let host = Ok(None);
        Self::combine(asked, host, cfg!(windows))
    }

    /// The policy file and the client add up, the stricter wins.
    fn combine(
        asked: Asked,
        host: Result<Option<bool>, Failure>,
        windows: bool,
    ) -> Result<Self, Failure> {
        if windows {
            return match asked {
                // There is no policy file there, so none turned the mode on.
                Asked { require: true, .. } => Err(rules::required()),
                Asked { local_only: true, .. } => {
                    Err(rules::refused("local_only", "Windows has no local only mode yet"))
                }
                _ => Ok(Self::Off),
            };
        }
        match host? {
            Some(true) => Ok(Self::On(Source::Policy)),
            _ if asked.require => Err(rules::required()),
            _ if asked.local_only => Ok(Self::On(Source::Client)),
            _ => Ok(Self::Off),
        }
    }

    pub(crate) fn is_on(self) -> bool {
        matches!(self, Self::On(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(local_only: bool, require: bool) -> Asked {
        Asked { local_only, require }
    }

    #[test]
    fn the_stricter_of_policy_and_client_wins() {
        use Source::{Client, Policy};
        let cases = [
            (None, false, false, LocalOnly::Off),
            (Some(false), false, false, LocalOnly::Off),
            (None, true, false, LocalOnly::On(Client)),
            (Some(false), true, false, LocalOnly::On(Client)),
            // The host's policy reaches a client that sends nothing.
            (Some(true), false, false, LocalOnly::On(Policy)),
            (Some(true), true, false, LocalOnly::On(Policy)),
            (Some(true), false, true, LocalOnly::On(Policy)),
        ];
        for (host, local, require, expected) in cases {
            let decided = LocalOnly::combine(asked(local, require), Ok(host), false);
            assert_eq!(decided.unwrap(), expected, "{host:?} {local} {require}");
        }
    }

    #[test]
    fn a_requirement_the_host_does_not_meet_is_refused() {
        for host in [None, Some(false)] {
            for local in [false, true] {
                let failure = LocalOnly::combine(asked(local, true), Ok(host), false).unwrap_err();
                assert_eq!(failure.code, "local_only_required");
            }
        }
    }

    #[test]
    fn a_policy_that_cannot_be_read_refuses_every_start() {
        for local in [false, true] {
            let host = Err(rules::policy_invalid());
            let failure = LocalOnly::combine(asked(local, false), host, false).unwrap_err();
            assert_eq!(failure.code, "policy_invalid");
        }
    }

    #[test]
    fn windows_refuses_both_options_and_changes_nothing_else() {
        let cases = [
            (true, false, "local_only_refused"),
            (false, true, "local_only_required"),
            (true, true, "local_only_required"),
        ];
        for (local, require, code) in cases {
            let decided = LocalOnly::combine(asked(local, require), Ok(None), true);
            assert_eq!(decided.unwrap_err().code, code, "{local} {require}");
        }
        let plain = LocalOnly::combine(Asked::default(), Ok(None), true);
        assert_eq!(plain.unwrap(), LocalOnly::Off);
    }
}
