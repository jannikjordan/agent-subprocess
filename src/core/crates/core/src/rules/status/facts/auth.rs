//! The sign-in facts, which must agree with the entry that carries them.

use super::{object, optional_member, optional_text, problems, text};
use crate::install::compat::{is_release_triplet, release_banner_below};
use crate::providers::Provider;
use crate::rules::run_rules::table;
use serde_json::Value;

/// What the CLI detection found.
pub(crate) struct Detection {
    pub(crate) reason: Option<String>,
    pub(crate) minimum_version: String,
}

#[derive(Default)]
pub(super) struct Negotiated {
    pub(super) detection: Option<Detection>,
    pub(super) gui: Option<Option<String>>,
}

/// The members of the entry the sign-in facts speak about.
pub(super) struct Reported<'a> {
    pub(super) provider: Provider,
    pub(super) executable: Option<&'a str>,
    pub(super) version: Option<&'a str>,
    pub(super) compatible: Option<bool>,
    /// The error's code.
    pub(super) code: Option<&'a str>,
}

const DETECTION_REASONS: [&str; 4] =
    ["cli_missing", "cli_too_old", "auth_check_failed", "unsupported_setting"];
/// The reasons only the GUI route has.
const GUI_REASONS: [&str; 3] =
    ["unqualified_platform", "desktop_unavailable", "unsupported_provider"];

/// The problem of each sign-in route.
pub(super) fn routes(value: &Value) -> Option<Vec<(String, Option<String>)>> {
    let routes = problems(value)?;
    routes
        .iter()
        .all(|(name, _)| table::AUTH_FEATURES.contains(&name.as_str()))
        .then_some(routes)
}

pub(super) fn negotiated(value: &Value, reported: &Reported) -> Option<Negotiated> {
    let facts = object(value, &["auth", "gui_sign_in", "install_cli"])?;
    let detection = detection(facts.get("auth")?, reported)?;
    // The installer's facts are checked for shape only; the install route owns them.
    if let Some(install) = facts.get("install_cli") {
        let install = object(install, &["reason", "source", "setup_url", "remedy"])?;
        for name in ["reason", "source", "setup_url", "remedy"] {
            optional_member(install, name)?;
        }
    }
    let gui = match facts.get("gui_sign_in") {
        None => None,
        Some(gui) => Some(gui_reason(gui, reported)?),
    };
    Some(Negotiated {
        detection: Some(detection),
        gui,
    })
}

fn detection(value: &Value, reported: &Reported) -> Option<Detection> {
    let auth = object(value, &["reason", "minimum_version"])?;
    let reason = optional_text(auth.get("reason")?)?;
    let minimum_version = text(auth.get("minimum_version")?)?;
    let known = reason.as_deref().is_none_or(|reason| DETECTION_REASONS.contains(&reason));
    let compatible = reported.compatible?;
    if !known
        || !is_release_triplet(&minimum_version)
        || reason.is_none() != reported.code.is_none()
        || compatible != reason.is_none()
    {
        return None;
    }
    let agrees = match reason.as_deref() {
        None => true,
        Some("auth_check_failed") => {
            !matches!(reported.code, Some("cli_missing" | "unsupported_setting"))
        }
        Some("cli_missing") => {
            reported.code == Some("cli_missing")
                && reported.version.is_none()
                && reported.executable.is_none()
        }
        Some("cli_too_old") => {
            reported.code == Some("unsupported_setting")
                && reported.executable.is_some_and(|path| !path.is_empty())
                && reported.version.is_some_and(|banner| {
                    release_banner_below(reported.provider, banner, &minimum_version)
                })
        }
        Some(_) => reported.code == Some("unsupported_setting"),
    };
    agrees.then_some(Detection {
        reason,
        minimum_version,
    })
}

fn gui_reason(value: &Value, reported: &Reported) -> Option<Option<String>> {
    let gui = object(value, &["reason"])?;
    let reason = optional_text(gui.get("reason")?)?;
    let known = reason.as_deref().is_none_or(|reason| {
        DETECTION_REASONS.contains(&reason) || GUI_REASONS.contains(&reason)
    });
    let codex = reported.provider == Provider::Codex;
    if !known
        || (reason.as_deref() == Some("unsupported_provider")) != codex
        || reason.is_none() && reported.compatible != Some(true)
    {
        return None;
    }
    Some(reason)
}
