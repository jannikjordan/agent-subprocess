//! What the shape of a model ID says. No model or version is known here.
use super::family_token;
use crate::providers::{Provider, split_variant};

/// A date as a model ID carries it, `YYYYMMDD`.
const DATE: usize = 8;

pub(super) struct Name {
    pub(super) family: String,
    pub(super) display: String,
    /// The ID carries a suffix such as `[1m]`, so it is not the family's model.
    pub(super) variant: bool,
}

pub(super) fn digits(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
}

fn number(part: &str) -> bool {
    part.len() <= 2 && digits(part)
}

/// The vendor prefix of an ID, then its parts in any order: one word is the
/// family, numbers are the version, a date is left out. `base` has no variant.
fn id_parts(provider: Provider, base: &str) -> Option<(&str, Vec<&str>)> {
    let prefix = match provider {
        Provider::Codex => "gpt-",
        Provider::Claude => "claude-",
    };
    let mut word = None;
    let mut version = Vec::new();
    for part in base.strip_prefix(prefix)?.split('-') {
        if part.split('.').all(number) {
            version.push(part);
        } else if family_token(part) && word.is_none() {
            word = Some(part);
        } else if part.len() != DATE || !digits(part) {
            return None;
        }
    }
    Some((word?, version))
}

/// The family a full ID names, with or without a version.
pub(crate) fn id_family(provider: Provider, id: &str) -> Option<&str> {
    id_parts(provider, split_variant(id).0).map(|(word, _)| word)
}

pub(super) fn known_name(provider: Provider, id: &str) -> Option<Name> {
    let (base, suffix) = split_variant(id);
    let (word, version) = id_parts(provider, base)?;
    let (vendor, joint) = match provider {
        Provider::Codex => ("GPT", "-"),
        Provider::Claude => ("Claude", " "),
    };
    if version.is_empty() {
        return None;
    }
    let version = version.join(".");
    let mut title = word.to_owned();
    title[..1].make_ascii_uppercase();
    // Codex writes `GPT-6.2 Sol`, Claude `Claude Opus 5.6`.
    let mut display = match provider {
        Provider::Codex => format!("{vendor}{joint}{version} {title}"),
        Provider::Claude => format!("{vendor}{joint}{title} {version}"),
    };
    if let Some(suffix) = suffix {
        display = format!("{display} ({})", suffix.to_ascii_uppercase());
    }
    Some(Name {
        family: word.to_owned(),
        display,
        variant: suffix.is_some(),
    })
}
