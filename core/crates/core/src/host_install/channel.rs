//! The release channel the native Claude updater follows.

use crate::failure::Failure;
use crate::platform::Environment;
use crate::process::{self, Stop};
use crate::providers::Provider;
use crate::trust::{managed_documents, read_document};
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::time::Instant;

const SETTING: &str = "autoUpdatesChannel";
const CHANNELS: [&str; 2] = ["latest", "stable"];

/// The effective channel, or None when a source that could set it cannot be
/// read. No source sets it: `latest`, the CLI's default.
pub(super) async fn read(
    environment: Environment,
    stop: &Stop,
    deadline: Instant,
) -> crate::failure::Result<Option<&'static str>> {
    let task = process::bounded_fs(
        "update-channel",
        deadline,
        "The update channel lookup did not finish.",
        move || {
            #[cfg(debug_assertions)]
            let fixture = crate::hooks::get(crate::hooks::CONFINE).map(PathBuf::from);
            #[cfg(not(debug_assertions))]
            let fixture: Option<PathBuf> = None;
            let variables: Vec<(OsString, OsString)> = environment.into_iter().collect();
            let profile = Provider::Claude
                .store(&variables, Path::new(""))
                .filter(|path| path.is_absolute());
            Ok::<_, Failure>(profile.and_then(|profile| resolve(&profile, fixture.as_deref())))
        },
    );
    process::before_stop(task, stop, deadline).await?
}

/// A managed value wins over the user's own, and managed values must agree.
fn resolve(profile: &Path, fixture: Option<&Path>) -> Option<&'static str> {
    let user = read_document(&profile.join("settings.json")).ok()?;
    let managed = managed_documents(profile, fixture).ok()?;
    let mut chosen = None;
    for document in managed {
        if let Some(channel) = setting(&document)? {
            if chosen.is_some_and(|other| other != channel) {
                return None;
            }
            chosen = Some(channel);
        }
    }
    let user = match user {
        Some(document) => setting(&document)?,
        None => None,
    };
    Some(chosen.or(user).unwrap_or(CHANNELS[0]))
}

/// The channel one document sets. None when the document or its value is not
/// one the updater could be followed with.
fn setting(document: &[u8]) -> Option<Option<&'static str>> {
    let settings = crate::user_cli::screen::claude::parse(document).ok()?;
    match settings.get(SETTING) {
        None => Some(None),
        Some(Value::String(value)) => CHANNELS
            .into_iter()
            .find(|channel| channel == value)
            .map(Some),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::TemporaryDirectory;
    use std::fs;

    #[test]
    fn managed_wins_and_unreadable_or_conflicting_sources_are_unknown() {
        let root = TemporaryDirectory::new().unwrap();
        let profile = root.path().join("profile");
        let managed = root.path().join("policy");
        fs::create_dir_all(managed.join("managed-settings.d")).unwrap();
        fs::create_dir_all(&profile).unwrap();
        let channel = || resolve(&profile, Some(root.path()));
        let set = |path: PathBuf, text: &str| fs::write(path, text).unwrap();
        let user = profile.join("settings.json");
        let base = managed.join("managed-settings.json");
        let drop_in = managed.join("managed-settings.d/10-channel.json");
        let server = profile.join("remote-settings.json");

        assert_eq!(channel(), Some("latest"));
        set(user.clone(), r#"{"autoUpdatesChannel":"stable","other":1}"#);
        assert_eq!(channel(), Some("stable"));
        set(base.clone(), r#"{"autoUpdatesChannel":"latest"}"#);
        assert_eq!(channel(), Some("latest"));
        set(drop_in.clone(), r#"{"autoUpdatesChannel":"stable"}"#);
        assert_eq!(channel(), None);
        fs::remove_file(&base).unwrap();
        assert_eq!(channel(), Some("stable"));
        set(server.clone(), r#"{"autoUpdatesChannel":"latest"}"#);
        assert_eq!(channel(), None);
        fs::remove_file(&server).unwrap();
        fs::remove_file(&drop_in).unwrap();

        for invalid in [
            "{",
            r#"{"autoUpdatesChannel":"nightly"}"#,
            r#"{"autoUpdatesChannel":1}"#,
            r#"{"autoUpdatesChannel":"stable","autoUpdatesChannel":"latest"}"#,
        ] {
            for source in [&user, &base] {
                set(source.clone(), invalid);
                assert_eq!(channel(), None, "{invalid}");
                fs::remove_file(source).unwrap();
            }
        }
        // A directory in the place of a source cannot be read.
        fs::create_dir(&server).unwrap();
        assert_eq!(channel(), None);
    }
}
