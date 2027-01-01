//! Whether a Codex process may start with "local calls only". A managed
//! configuration wins over the command line, and the App Server acts on it
//! while it starts, so this computer must have none. Codex also loads `.env` of
//! its account folder before anything else, which can set the variables that
//! the core keeps out of its environment, so that file must not be there.

use crate::account::trust::managed_fixture;
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::rules::local_only::refused;
use crate::system::claims::Store;
use crate::system::platform::Environment;
use crate::system::policy::LocalOnly;
use crate::system::process::{Spec, StartGate};
use std::io;
use std::path::{Path, PathBuf};

const MANAGED: &str = "this computer has a managed Codex configuration, which wins over the switches of the mode";
const DOTENV: &str = "`.env` in the Codex account folder is there or cannot be ruled out, and Codex loads it at every start, where it can set PATH, proxies and certificate files; remove or rename it";
const START: &str = "Starting Codex";
const SYSTEM_FILE: &str = "/etc/codex/managed_config.toml";

/// The gate of one Codex start, checked right before the process starts.
pub(crate) fn codex_start(local_only: LocalOnly) -> StartGate {
    let start = StartGate::closed_by_launch();
    if local_only == LocalOnly::Off {
        return start;
    }
    start
        .and(Box::new(|| unmanaged(managed_fixture().as_deref())))
        .and_launch(Box::new(no_dotenv))
}

/// A start of an update on the claimed account folder: the launch names that
/// folder, and it is still the claimed one when the process starts. A folder
/// that was missing at the claim is left to Codex.
pub(crate) fn claimed_codex_start(local_only: LocalOnly, claimed: Store, env: &mut Environment) -> StartGate {
    if let Some(folder) = claimed.bound_path() {
        env.insert(Provider::Codex.store_variable().into(), folder.into());
    }
    codex_start(local_only).and(Box::new(move || claimed.verify_launch_path()))
}

/// No `.env` in the account folder of this launch. The file is never read, and
/// whatever has its name counts, a dangling link too.
fn no_dotenv(launch: &Spec) -> Result<(), Failure> {
    let folder = Provider::Codex.store(&launch.env, &launch.cwd);
    let none = folder.is_some_and(|folder| absent(&folder.join(".env")));
    if none { Ok(()) } else { Err(of_the_account(DOTENV)) }
}

/// A refusal that no other CLI of this account can escape.
fn of_the_account(rule: &str) -> Failure {
    refused(START, rule).account_wide()
}

/// No managed configuration, or one that cannot be ruled out.
fn unmanaged(fixture: Option<&Path>) -> Result<(), Failure> {
    let file = fixture.map_or_else(|| PathBuf::from(SYSTEM_FILE), |root| root.join("codex-managed_config.toml"));
    let none = absent(&file) && no_managed_preferences(fixture);
    if none { Ok(()) } else { Err(of_the_account(MANAGED)) }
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

    /// The answer for a launch whose `CODEX_HOME` is `home`.
    fn dotenv_of(home: &Path) -> Result<(), Failure> {
        no_dotenv(&Spec {
            argv: Vec::new(),
            cwd: home.parent().unwrap().to_owned(),
            env: vec![("CODEX_HOME".into(), home.as_os_str().to_owned())],
            label: "test",
        })
    }

    fn assert_refused(home: &Path) {
        let failure = dotenv_of(home).unwrap_err();
        assert_eq!(failure.code, "local_only_refused");
        assert!(failure.message.contains("`.env` in the Codex account folder"));
        assert!(!failure.message.contains(home.to_str().unwrap()));
    }

    #[test]
    fn anything_named_dotenv_in_the_account_folder_refuses_the_start() {
        let root = TemporaryDirectory::for_test();
        let home = root.path().join("home");
        assert!(dotenv_of(&home).is_ok(), "a missing account folder");
        std::fs::create_dir(&home).unwrap();
        assert!(dotenv_of(&home).is_ok(), "a missing file");
        let file = home.join(".env");
        std::fs::write(&file, "PATH=/planted").unwrap();
        assert_refused(&home);
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_refused(&home);
    }

    /// Windows needs a privilege for a link, which a test machine may lack.
    #[test]
    fn a_link_named_dotenv_refuses_the_start_even_when_it_leads_nowhere() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink as link;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file as link;
        let root = TemporaryDirectory::for_test();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let target = root.path().join("target");
        let made = link(&target, home.join(".env"));
        if cfg!(windows) && made.is_err() {
            return;
        }
        made.unwrap();
        assert_refused(&home);
        std::fs::write(&target, "").unwrap();
        assert_refused(&home);
    }

    #[test]
    fn the_folder_is_the_one_of_the_launch() {
        let root = TemporaryDirectory::for_test();
        let (marked, clean) = (root.path().join("marked"), root.path().join(".codex"));
        std::fs::create_dir(&marked).unwrap();
        std::fs::create_dir(&clean).unwrap();
        std::fs::write(marked.join(".env"), "").unwrap();
        assert!(dotenv_of(&clean).is_ok());
        assert_refused(&marked);
        // A relative folder counts from the launch's, as Codex reads it.
        let relative = Spec {
            argv: Vec::new(),
            cwd: root.path().to_owned(),
            env: vec![("CODEX_HOME".into(), "marked".into())],
            label: "test",
        };
        assert!(no_dotenv(&relative).is_err());
    }

    /// Without the variable Codex takes `.codex` of the home folder. Windows
    /// takes the profile folder of the account, which no test may write to.
    #[cfg(unix)]
    #[test]
    fn without_the_variable_the_default_account_folder_counts() {
        let root = TemporaryDirectory::for_test();
        let launch = Spec {
            argv: Vec::new(),
            cwd: root.path().to_owned(),
            env: vec![("HOME".into(), root.path().as_os_str().to_owned())],
            label: "test",
        };
        std::fs::create_dir(root.path().join(".codex")).unwrap();
        assert!(no_dotenv(&launch).is_ok());
        std::fs::write(root.path().join(".codex/.env"), "").unwrap();
        assert!(no_dotenv(&launch).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_account_folder_that_cannot_be_looked_into_refuses_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let root = TemporaryDirectory::for_test();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let mode = |mode| std::fs::set_permissions(&home, std::fs::Permissions::from_mode(mode));
        mode(0o000).unwrap();
        // The superuser looks into every folder.
        let closed = std::fs::symlink_metadata(home.join("any"))
            .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied);
        let answer = dotenv_of(&home);
        mode(0o700).unwrap();
        assert_eq!(answer.is_err(), closed);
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
