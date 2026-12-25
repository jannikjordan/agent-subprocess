//! The release channel the native Claude updater follows.

use super::verify::bounded;
#[cfg(target_os = "macos")]
use super::verify::stage_failure;
use crate::failure::Failure;
use crate::process::Stop;
use crate::trust::{managed_sources, read_document};
use crate::user_cli::screen::MAX_TOTAL;
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokio::time::Instant;

const SETTING: &str = "autoUpdatesChannel";
const CHANNELS: [&str; 2] = ["latest", "stable"];

/// Every source that can set the channel, as bytes.
struct Documents {
    user: Option<Vec<u8>>,
    managed: Vec<Vec<u8>>,
    #[cfg(target_os = "macos")]
    preferences: Vec<Vec<u8>>,
}

/// The effective channel of `profile`, or None when a source that could set it
/// cannot be read. No source sets it: `latest`, the CLI's default.
pub(super) async fn read(
    profile: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<Option<&'static str>, Failure> {
    let profile = profile.to_owned();
    let documents = bounded("update-channel", stop, deadline, move || {
        #[cfg(debug_assertions)]
        let fixture = crate::hooks::get(crate::hooks::CONFINE).map(PathBuf::from);
        #[cfg(not(debug_assertions))]
        let fixture: Option<PathBuf> = None;
        Ok(collect(&profile, fixture.as_deref()))
    })
    .await?;
    let Some(documents) = documents else {
        return Ok(None);
    };
    #[cfg(target_os = "macos")]
    let Some(documents) = converted(documents, stop, deadline).await? else {
        return Ok(None);
    };
    Ok(choose(documents.user.as_deref(), &documents.managed))
}

fn collect(profile: &Path, fixture: Option<&Path>) -> Option<Documents> {
    let mut budget = MAX_TOTAL;
    let user = read_document(&profile.join("settings.json"), &mut budget).ok()?;
    let managed = managed_sources(profile, fixture).ok()?;
    Some(Documents {
        user,
        managed: managed.documents,
        #[cfg(target_os = "macos")]
        preferences: managed.preferences,
    })
}

/// Add the preference files to the managed documents, or None when one of them
/// cannot be converted.
#[cfg(target_os = "macos")]
async fn converted(
    mut documents: Documents,
    stop: &Stop,
    deadline: Instant,
) -> Result<Option<Documents>, Failure> {
    let unread = || Failure::new("core_error", "The preferences could not be read.");
    for preferences in std::mem::take(&mut documents.preferences) {
        match property_list(preferences, stop, deadline).await {
            Ok(json) => documents.managed.push(json),
            Err(error) => {
                let error = stage_failure(error, unread());
                return if error.code == "core_error" {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
        }
    }
    Ok(Some(documents))
}

/// A property list as JSON, converted by the system tool in the contained tree.
#[cfg(target_os = "macos")]
async fn property_list(
    input: Vec<u8>,
    stop: &Stop,
    deadline: Instant,
) -> Result<Vec<u8>, Failure> {
    use crate::process::{self, Invocation, RecordMode, Reply};

    let argv = ["/usr/bin/plutil", "-convert", "json", "-o", "-", "--", "-"].map(Into::into);
    let mut json = Vec::new();
    let exit = process::run_child_in(
        Invocation {
            argv: &argv,
            cwd: Path::new("/"),
            input,
            interactive: false,
            records: RecordMode::Text,
            label: hook_label!("channel-preferences"),
        },
        &mut |record: &[u8]| {
            json.extend_from_slice(record);
            Ok(Reply::Nothing)
        },
        stop,
        deadline,
        None::<&mut fn()>,
        Vec::new(),
        std::convert::identity,
    )
    .await;
    process::settle_orphans(deadline).await?;
    let exit = exit
        .and_then(|exit| exit.complete())
        .map_err(|error| error.into_failure())?;
    if exit.code != 0 {
        return Err(Failure::new("core_error", "The preferences could not be read."));
    }
    Ok(json)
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
        let channel = || {
            let documents = collect(&profile, Some(root.path()))?;
            choose(documents.user.as_deref(), &documents.managed)
        };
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
        let readable = || collect(&profile, Some(root.path())).is_some();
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
        let readable = || collect(root.path(), Some(root.path())).is_some();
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

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_preference_file_is_converted_in_the_contained_tree() {
        crate::process::start_test_spawner();
        let (_handle, stop) = crate::process::stop_channel();
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let list = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>autoUpdatesChannel</key><string>stable</string></dict></plist>"#;
        let json = property_list(list.to_vec(), &stop, deadline).await.unwrap();
        assert_eq!(setting(&json), Some(Some("stable")));
        assert!(property_list(b"not a list {".to_vec(), &stop, deadline).await.is_err());
    }
}
