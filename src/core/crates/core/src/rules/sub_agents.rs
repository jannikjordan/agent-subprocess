//! The `sub_agents` setting of a chat: what it may be and what it stands for.

use super::check::setting::Setting;

/// The hello feature and the `open_session` member.
pub(crate) const FEATURE: &str = "sub_agents";
pub(crate) const INVALID: &str =
    "sub_agents must be None, False or SubAgents with whole numbers of 1 or more.";
pub(crate) const APP_ONLY: &str =
    "sub_agents is for user_cli sessions. An app_tools session starts no agent of its own.";
/// Why a turn fails when an agent starts although they are switched off.
pub(crate) const STARTED_ANYWAY: &str =
    "The CLI started a sub-agent although sub_agents is False.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SubAgents {
    /// The CLI decides, as without the option.
    #[default]
    Native,
    /// Switched off in the CLI.
    Off,
    /// Shown to the app, one execution at a time.
    On(Limits),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) max_active: u64,
    pub(crate) max_starts: u64,
    pub(crate) max_depth: u64,
}

const DEFAULTS: Limits = Limits {
    max_active: 3,
    max_starts: 12,
    max_depth: 1,
};

impl SubAgents {
    /// None for a value this setting does not take.
    pub(crate) fn read(setting: &Setting) -> Option<Self> {
        match setting {
            Setting::Null => Some(Self::Native),
            Setting::Bool(false) => Some(Self::Off),
            Setting::Pairs(pairs) => {
                let mut limits = DEFAULTS;
                for (name, value) in pairs {
                    let value = match value {
                        Setting::Integer(value) => u64::try_from(*value).ok().filter(|v| *v > 0)?,
                        _ => return None,
                    };
                    *match name.text()? {
                        "max_active" => &mut limits.max_active,
                        "max_starts" => &mut limits.max_starts,
                        "max_depth" => &mut limits.max_depth,
                        _ => return None,
                    } = value;
                }
                Some(Self::On(limits))
            }
            _ => None,
        }
    }

    pub(crate) fn shown(self) -> bool {
        matches!(self, Self::On(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(value: serde_json::Value) -> Option<SubAgents> {
        SubAgents::read(&Setting::read(&value).expect("a setting"))
    }

    #[test]
    fn the_setting_takes_false_or_positive_limits_with_defaults() {
        assert_eq!(read(json!(null)), Some(SubAgents::Native));
        assert_eq!(read(json!(false)), Some(SubAgents::Off));
        let limits = Limits { max_active: 2, ..DEFAULTS };
        assert_eq!(read(json!({"$pairs":[["max_active", 2]]})), Some(SubAgents::On(limits)));
        assert_eq!(read(json!({"$pairs":[]})), Some(SubAgents::On(DEFAULTS)));
        for wrong in [
            json!(true),
            json!("on"),
            json!({"$pairs":[["max_active", 0]]}),
            json!({"$pairs":[["max_active", 1.0]]}),
            json!({"$pairs":[["depth", 1]]}),
            json!({"$invalid":true}),
        ] {
            assert_eq!(read(wrong.clone()), None, "{wrong}");
        }
    }
}
