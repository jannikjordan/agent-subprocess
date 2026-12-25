//! The release channel the native Claude updater follows.

use super::verify::bounded;
use crate::failure::Failure;
use crate::process::Stop;
use crate::trust::{Budget, managed_sources, read_document};
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokio::time::Instant;

const SETTING: &str = "autoUpdatesChannel";
const CHANNELS: [&str; 2] = ["latest", "stable"];

/// The effective channel of `profile`, or None when a source that could set it
/// cannot be read. No source sets it: `latest`, the CLI's default.
pub(super) async fn read(
    profile: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<Option<&'static str>, Failure> {
    let profile = profile.to_owned();
    bounded("update-channel", stop, deadline, move || {
        #[cfg(debug_assertions)]
        let fixture = crate::hooks::get(crate::hooks::CONFINE).map(PathBuf::from);
        #[cfg(not(debug_assertions))]
        let fixture: Option<PathBuf> = None;
        Ok(effective(&profile, fixture.as_deref()))
    })
    .await
}

/// Read every source under one budget, then decide.
fn effective(profile: &Path, fixture: Option<&Path>) -> Option<&'static str> {
    let mut budget = Budget::default();
    let user = read_document(&profile.join("settings.json"), &mut budget).ok()?;
    let managed = managed_sources(profile, fixture, &mut budget).ok()?;
    choose(user.as_deref(), &managed)
}

/// A managed value wins over the user's own, and managed values must agree.
fn choose(user: Option<&[u8]>, managed: &[Vec<u8>]) -> Option<&'static str> {
    let mut chosen = None;
    for document in managed {
        if let Some(channel) = setting(document)? {
            if chosen.is_some_and(|other| other != channel) {
                return None;
            }
            chosen = Some(channel);
        }
    }
    let user = match user {
        Some(document) => setting(document)?,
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
        let channel = || effective(&profile, Some(root.path()));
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
    #[test]
    fn an_empty_or_dangling_source_is_unknown_and_a_missing_one_is_not() {
        let root = TemporaryDirectory::new().unwrap();
        let profile = root.path().join("profile");
        let policy = root.path().join("policy");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&policy).unwrap();
        let readable = || effective(&profile, Some(root.path())).is_some();
        assert!(readable());
        for source in [profile.join("settings.json"), policy.join("managed-settings.json")] {
            fs::write(&source, "").unwrap();
            assert!(!readable(), "{source:?}");
            fs::remove_file(&source).unwrap();
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(root.path().join("gone"), &source).unwrap();
                assert!(!readable(), "{source:?}");
                fs::remove_file(&source).unwrap();
            }
        }
        #[cfg(unix)]
        {
            let fragments = policy.join("managed-settings.d");
            std::os::unix::fs::symlink(root.path().join("gone"), &fragments).unwrap();
            assert!(!readable());
            fs::remove_file(&fragments).unwrap();
        }
    }

    #[test]
    fn sources_are_bounded_in_entries_and_bytes() {
        let root = TemporaryDirectory::new().unwrap();
        let fragments = root.path().join("policy/managed-settings.d");
        fs::create_dir_all(&fragments).unwrap();
        let readable = || effective(root.path(), Some(root.path())).is_some();
        for index in 0..300 {
            fs::write(fragments.join(format!("{index}.json")), "{}").unwrap();
        }
        assert!(!readable());
        fs::remove_dir_all(&fragments).unwrap();
        fs::create_dir(&fragments).unwrap();
        let large = format!("{{}}{}", " ".repeat(1_000_000));
        for index in 0..9 {
            fs::write(fragments.join(format!("{index}.json")), &large).unwrap();
        }
        assert!(!readable());
    }

    #[test]
    fn a_registry_value_is_read_to_its_terminator() {
        let value: Vec<u16> = r#"{"autoUpdatesChannel":"stable"}"#
            .encode_utf16()
            .chain([0])
            .collect();
        let text = crate::trust::registry_text(&value).unwrap();
        assert_eq!(setting(text.as_bytes()), Some(Some("stable")));
        assert_eq!(crate::trust::registry_text(&value[..value.len() - 1]), None);
        assert_eq!(crate::trust::registry_text(&[0xd800, 0]), None);
    }

    #[test]
    fn all_sources_share_one_budget() {
        let root = TemporaryDirectory::new().unwrap();
        let (profile, policy) = (root.path().join("profile"), root.path().join("policy"));
        fs::create_dir_all(policy.join("managed-settings.d")).unwrap();
        fs::create_dir_all(&profile).unwrap();
        let readable = || effective(&profile, Some(root.path())).is_some();
        let large = format!("{{}}{}", " ".repeat(1_000_000));
        // Eight fragments fit alone, but not together with the user's own file.
        for index in 0..8 {
            fs::write(policy.join(format!("managed-settings.d/{index}.json")), &large).unwrap();
        }
        assert!(readable());
        fs::write(profile.join("settings.json"), &large).unwrap();
        assert!(!readable());
        fs::remove_dir_all(policy.join("managed-settings.d")).unwrap();
        fs::create_dir(policy.join("managed-settings.d")).unwrap();
        // The entries count across sources as well.
        for index in 0..256 {
            fs::write(policy.join(format!("managed-settings.d/{index}.json")), "{}").unwrap();
        }
        assert!(!readable());
        fs::remove_file(profile.join("settings.json")).unwrap();
        assert!(readable());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn preferences_are_converted_and_their_output_counts() {
        let root = TemporaryDirectory::new().unwrap();
        let preferences = root.path().join("managed-preferences");
        fs::create_dir_all(&preferences).unwrap();
        let list = preferences.join("com.anthropic.claudecode.plist");
        let effective = || effective(root.path(), Some(root.path()));
        let plist = |body: &str| {
            format!(r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>{body}</dict></plist>"#)
        };
        let stable = "<key>autoUpdatesChannel</key><string>stable</string>";
        fs::write(&list, plist(stable)).unwrap();
        assert_eq!(effective(), Some("stable"));
        // The list and its JSON output both count against what is left.
        let padding = "a".repeat(250_000);
        fs::write(&list, plist(&format!("{stable}<key>a</key><string>{padding}</string>"))).unwrap();
        assert_eq!(effective(), Some("stable"));
        let fragments = root.path().join("policy/managed-settings.d");
        fs::create_dir_all(&fragments).unwrap();
        let large = format!("{{}}{}", " ".repeat(1_000_000));
        for index in 0..8 {
            fs::write(fragments.join(format!("{index}.json")), &large).unwrap();
        }
        assert_eq!(effective(), None);
        fs::remove_dir_all(&fragments).unwrap();
        fs::write(&list, "not a list {").unwrap();
        assert_eq!(effective(), None);
    }
}
