//! Whether a Codex process may start with "local calls only". A managed
//! configuration wins over the command line, and the App Server acts on it
//! while it starts, so this computer must have none.

use crate::account::trust::managed_fixture;
use crate::base::failure::Failure;
use crate::rules::local_only::refused;
use crate::system::policy::LocalOnly;
use crate::system::process::StartGate;
use std::io;
use std::path::{Path, PathBuf};

const MANAGED: &str = "this computer has a managed Codex configuration, which wins over the switches of the mode";
const SYSTEM_FILE: &str = "/etc/codex/managed_config.toml";

/// The gate of one Codex start, checked right before the process starts.
pub(crate) fn codex_start(local_only: LocalOnly) -> StartGate {
    let start = StartGate::closed_by_launch();
    if local_only == LocalOnly::Off {
        return start;
    }
    start.and(Box::new(|| unmanaged(managed_fixture().as_deref())))
}

/// No managed configuration, or one that cannot be ruled out.
fn unmanaged(fixture: Option<&Path>) -> Result<(), Failure> {
    let file = fixture.map_or_else(|| PathBuf::from(SYSTEM_FILE), |root| root.join("codex-managed_config.toml"));
    let none = absent(&file) && no_managed_preferences(fixture);
    if none { Ok(()) } else { Err(refused("This run", MANAGED)) }
}

fn absent(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// macOS device management puts preferences that Codex reads as configuration
/// here, for the computer and for each user. A person's own preferences do not
/// count: Codex takes forced values only.
#[cfg(target_os = "macos")]
fn no_managed_preferences(fixture: Option<&Path>) -> bool {
    const FOLDER: &str = "/Library/Managed Preferences";
    const FILE: &str = "com.openai.codex.plist";
    let folder = fixture.map_or_else(|| PathBuf::from(FOLDER), |root| root.join("preferences"));
    let users = match std::fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(error) => return error.kind() == io::ErrorKind::NotFound,
    };
    absent(&folder.join(FILE))
        && users.into_iter().all(|user| {
            user.is_ok_and(|user| !user.path().is_dir() || absent(&user.path().join(FILE)))
        })
}

#[cfg(not(target_os = "macos"))]
fn no_managed_preferences(_: Option<&Path>) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::platform::TemporaryDirectory;

    #[test]
    fn a_managed_configuration_refuses_the_start() {
        let root = TemporaryDirectory::for_test();
        assert!(unmanaged(Some(root.path())).is_ok());
        std::fs::write(root.path().join("codex-managed_config.toml"), "").unwrap();
        assert!(unmanaged(Some(root.path())).unwrap_err().message.contains("managed Codex"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_managed_preference_refuses_the_start() {
        let root = TemporaryDirectory::for_test();
        let user = root.path().join("preferences/someone");
        std::fs::create_dir_all(&user).unwrap();
        assert!(unmanaged(Some(root.path())).is_ok());
        std::fs::write(user.join("com.openai.codex.plist"), "").unwrap();
        assert!(unmanaged(Some(root.path())).is_err());
    }
}
