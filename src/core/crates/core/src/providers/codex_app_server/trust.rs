//! Advisory workspace trust preflight. The App Server owns any trust write.

use crate::base::failure::Failure;
use crate::system::platform;
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

const MAX_GIT_METADATA_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorkspaceTrust {
    Trusted,
    Untrusted,
    Undecided,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorkspaceUntrusted {
    Explicit,
    Undecided,
}

impl WorkspaceTrust {
    /// Apply the app's opt-in to this preflight decision.
    pub(crate) fn authorize(self, trust_workspace: bool) -> Result<(), WorkspaceUntrusted> {
        match self {
            Self::Trusted => Ok(()),
            Self::Untrusted => Err(WorkspaceUntrusted::Explicit),
            Self::Undecided if trust_workspace => Ok(()),
            Self::Undecided => Err(WorkspaceUntrusted::Undecided),
        }
    }
}

#[derive(Debug)]
pub(crate) enum TrustReadError {
    InvalidConfig,
    InvalidWorkspace,
    InspectRoot(io::Error),
}

/// Ask for effective configuration at the canonical workspace path.
pub(crate) fn config_read(canonical_cwd: &Path) -> Result<(&'static str, Value), Failure> {
    let cwd = super::config_path(canonical_cwd)?;
    Ok(("config/read", json!({ "cwd": cwd, "includeLayers": false })))
}

/// Resolve the exact cwd entry, then fall back to the main repository.
pub(crate) fn resolve(
    result: &Value,
    canonical_cwd: &Path,
    launch_environment: &[(OsString, OsString)],
) -> Result<WorkspaceTrust, TrustReadError> {
    // Config layers alone miss directories without a project .codex folder.
    let config = result["config"]
        .as_object()
        .ok_or(TrustReadError::InvalidConfig)?;
    let projects = match config.get("projects") {
        None | Some(Value::Null) => return Ok(WorkspaceTrust::Undecided),
        Some(projects) => projects.as_object().ok_or(TrustReadError::InvalidConfig)?,
    };
    if !canonical_cwd.is_absolute() {
        return Err(TrustReadError::InvalidWorkspace);
    }
    // Codex can persist trust on a write-capable start when its own lookup yields
    // undecided. Match its two lookup locations so an intermediate entry cannot
    // authorize a trust write without the app's opt-in.
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/config/src/config_toml.rs#L861-L877
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/request_processors/thread_processor.rs#L1462-L1477
    let wsl = detect_wsl(launch_environment);
    let lookup = |directory: &Path| {
        let canonical = directory.canonicalize().ok();
        project_decision(projects, directory, canonical.as_deref(), wsl)
    };
    if let Some(decision) = lookup(canonical_cwd)? {
        return Ok(decision);
    }
    let Some(root) = git_root(canonical_cwd)? else {
        return Ok(WorkspaceTrust::Undecided);
    };
    Ok(lookup(&root)?.unwrap_or(WorkspaceTrust::Undecided))
}

fn git_root(cwd: &Path) -> Result<Option<PathBuf>, TrustReadError> {
    for directory in cwd.ancestors() {
        let marker = directory.join(".git");
        let metadata = match marker.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(TrustReadError::InspectRoot(error)),
        };
        if !metadata.is_dir() {
            return Ok(linked_worktree_root(directory, &marker));
        }
        if marker
            .join("HEAD")
            .try_exists()
            .map_err(TrustReadError::InspectRoot)?
        {
            return Ok(Some(directory.to_owned()));
        }
    }
    Ok(None)
}

fn linked_worktree_root(checkout: &Path, marker: &Path) -> Option<PathBuf> {
    let git_dir = gitdir_pointer(marker)?;
    if !git_dir.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let registration = platform::resolve(&git_dir).ok()?;
    let worktrees = registration.parent()?;
    if worktrees.file_name()? != "worktrees" {
        return None;
    }
    let common = worktrees.parent()?;
    let gitdir = metadata_bytes(&registration.join("gitdir"))?;
    let registered_marker = git_metadata_path(&registration, &gitdir)?;
    let commondir = metadata_bytes(&registration.join("commondir"))?;
    let registered_common = git_metadata_path(&registration, &commondir)?;

    // Both checkouts must own the registration before root trust can be inherited.
    // Compare the checkout directories to preserve the identity of the .git pointer.
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/git-utils/src/trust.rs#L118-L214
    if registered_marker.file_name()? != ".git"
        || platform::resolve(registered_marker.parent()?).ok()? != checkout
        || platform::resolve(&registered_common).ok()? != common
    {
        return None;
    }
    let main_root = git_dir.parent()?.parent()?.parent()?;
    let main_marker = main_root.join(".git");
    let main_git_dir = if main_marker.is_dir() {
        main_marker
    } else {
        gitdir_pointer(&main_marker)?
    };
    (platform::resolve(&main_git_dir).ok()? == common).then(|| main_root.to_owned())
}

fn gitdir_pointer(path: &Path) -> Option<PathBuf> {
    let contents = metadata_bytes(path)?;
    let target = contents.trim_ascii().strip_prefix(b"gitdir:")?;
    git_metadata_path(path.parent()?, target)
}

fn metadata_bytes(path: &Path) -> Option<Vec<u8>> {
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_GIT_METADATA_BYTES {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    // Git metadata can change between the metadata check and the open.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_GIT_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_GIT_METADATA_BYTES).then_some(bytes)
}

fn git_metadata_path(directory: &Path, target: &[u8]) -> Option<PathBuf> {
    let target = target.trim_ascii();
    if target.is_empty() || target.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    let target = {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(target)
    };
    #[cfg(not(unix))]
    let target = std::str::from_utf8(target).ok()?;

    let joined = directory.join(target);
    let mut absolute = PathBuf::new();
    for component in joined.components() {
        if component == Component::ParentDir {
            absolute.pop();
        } else {
            absolute.push(component.as_os_str());
        }
    }
    absolute.is_absolute().then_some(absolute)
}

fn project_decision(
    projects: &Map<String, Value>,
    directory: &Path,
    canonical: Option<&Path>,
    wsl: Option<bool>,
) -> Result<Option<WorkspaceTrust>, TrustReadError> {
    let Some(key) = canonical.and_then(|path| canonical_key(path, wsl)) else {
        return Ok(Some(WorkspaceTrust::Undecided));
    };
    if let Some(decision) = saved_decision(projects, &key)? {
        return Ok(Some(decision));
    }
    let Some(original) = directory.to_str() else {
        return Ok(Some(WorkspaceTrust::Undecided));
    };
    saved_decision(projects, original)
}

pub(crate) fn detect_wsl(launch_environment: &[(OsString, OsString)]) -> Option<bool> {
    if !cfg!(target_os = "linux") {
        return Some(false);
    }
    // Codex sees the child environment. The kernel is the fallback when the
    // launch allowlist omits WSL_DISTRO_NAME.
    if launch_environment
        .iter()
        .any(|(key, _)| key == "WSL_DISTRO_NAME")
    {
        return Some(true);
    }
    std::fs::read_to_string("/proc/version")
        .ok()
        .map(|release| release.to_ascii_lowercase().contains("microsoft"))
}

fn canonical_key(path: &Path, wsl: Option<bool>) -> Option<Cow<'_, str>> {
    let spelling = path.to_str()?;
    let mut parts = path.components();
    // Codex folds the canonical spelling of mounted drive paths before
    // considering the original, case-preserving spelling.
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/utils/path-utils/src/lib.rs#L173-L230
    let drive_mount = matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(Component::RootDir), Some(Component::Normal(mnt)), Some(Component::Normal(drive)))
            if mnt.eq_ignore_ascii_case("mnt")
                && matches!(drive.as_encoded_bytes(), [letter] if letter.is_ascii_alphabetic())
    );
    if drive_mount && wsl? {
        return Some(Cow::Owned(spelling.to_ascii_lowercase()));
    }
    Some(Cow::Borrowed(spelling))
}

pub(crate) fn project_key_matches(candidate: &str, key: &str) -> bool {
    if cfg!(windows) {
        candidate.eq_ignore_ascii_case(key)
    } else {
        candidate == key
    }
}

fn saved_decision(
    projects: &Map<String, Value>,
    directory: &str,
) -> Result<Option<WorkspaceTrust>, TrustReadError> {
    let folded;
    let key = if cfg!(windows) {
        folded = directory.to_ascii_lowercase();
        &folded
    } else {
        directory
    };
    let project = projects.get(key).or_else(|| {
        if cfg!(windows) {
            projects
                .iter()
                .filter(|(candidate, _)| project_key_matches(candidate, key))
                .min_by_key(|(candidate, _)| *candidate)
                .map(|(_, project)| project)
        } else {
            None
        }
    });
    let Some(project) = project else {
        return Ok(None);
    };
    let project = project.as_object().ok_or(TrustReadError::InvalidConfig)?;
    match project.get("trust_level") {
        None | Some(Value::Null) => Ok(Some(WorkspaceTrust::Undecided)),
        Some(value) => match value.as_str() {
            Some("trusted") => Ok(Some(WorkspaceTrust::Trusted)),
            Some("untrusted") => Ok(Some(WorkspaceTrust::Untrusted)),
            _ => Err(TrustReadError::InvalidConfig),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::platform::TemporaryDirectory;
    use std::{fs, path::PathBuf};

    fn resolve(result: &Value, cwd: &Path) -> Result<WorkspaceTrust, TrustReadError> {
        super::resolve(result, cwd, &[])
    }

    #[cfg(unix)]
    #[test]
    fn wsl_canonical_keys_precede_original_cwd_and_repository_spellings() {
        for directory in [Path::new("/mnt/C/Repo/Sub"), Path::new("/mnt/C/Repo")] {
            let folded = directory.to_str().unwrap().to_ascii_lowercase();
            let original = directory.to_str().unwrap();
            let mut projects = Map::new();
            projects.insert(original.to_owned(), json!({"trust_level": "trusted"}));
            projects.insert(folded.clone(), json!({}));
            let decide = |projects: &Map<_, _>, wsl| {
                project_decision(projects, directory, Some(directory), wsl)
                    .unwrap()
                    .unwrap()
            };
            for wsl in [Some(true), None] {
                assert_eq!(
                    decide(&projects, wsl).authorize(false),
                    Err(WorkspaceUntrusted::Undecided)
                );
            }
            assert_eq!(decide(&projects, Some(false)), WorkspaceTrust::Trusted);
            projects.insert(folded.clone(), json!({"trust_level": "untrusted"}));
            assert_eq!(decide(&projects, Some(true)), WorkspaceTrust::Untrusted);
            projects.remove(&folded);
            assert_eq!(decide(&projects, Some(true)), WorkspaceTrust::Trusted);
        }
    }

    #[test]
    fn duplicate_project_trust_invalidates_the_rpc_reply_in_both_orders() {
        let (_tmp, _, _, cwd) = workspace();
        let key = json!(cwd);
        for (first, last) in [("trusted", "untrusted"), ("untrusted", "trusted")] {
            let frame = format!(
                r#"{{"id":1,"result":{{"config":{{"projects":{{{key}:{{"trust_level":"{first}"}},{key}:{{"trust_level":"{last}"}}}}}},"origins":{{}}}}}}"#
            );
            assert!(serde_json::from_str::<Value>(&frame).is_ok());
            assert!(super::super::rpc::Message::decode(frame.as_bytes()).is_none());
            let frame = format!(
                r#"{{"id":1,"result":{{"config":{{"projects":{{{key}:{{"trust_level":"{first}","trust_level":"{last}"}}}}}},"origins":{{}}}}}}"#
            );
            assert!(serde_json::from_str::<Value>(&frame).is_ok());
            assert!(super::super::rpc::Message::decode(frame.as_bytes()).is_none());
        }
    }

    fn workspace() -> (TemporaryDirectory, PathBuf, PathBuf, PathBuf) {
        let tmp = TemporaryDirectory::new_unicode().unwrap();
        let root = tmp.path().join("repo");
        let parent = root.join("sub");
        let cwd = parent.join("nested");
        fs::create_dir_all(&cwd).unwrap();
        (tmp, root, parent, cwd)
    }

    fn result(projects: &[(&Path, Value)]) -> Value {
        let map: Map<_, _> = projects
            .iter()
            .map(|(path, value)| (path.to_str().unwrap().to_owned(), value.clone()))
            .collect();
        json!({ "config": { "projects": map }, "origins": {}, "layers": null })
    }

    fn git_directory(root: &Path) {
        let git = root.join(".git");
        fs::create_dir(&git).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/test\n").unwrap();
    }

    #[test]
    fn exact_cwd_entry_wins_over_repository_root() {
        let (_tmp, root, _, cwd) = workspace();
        git_directory(&root);

        let (method, params) = config_read(&cwd).unwrap();
        assert_eq!(method, "config/read");
        assert_eq!(params, json!({ "cwd": cwd, "includeLayers": false }));
        for (root_level, cwd_level, expected) in [
            ("trusted", "untrusted", WorkspaceTrust::Untrusted),
            ("untrusted", "trusted", WorkspaceTrust::Trusted),
        ] {
            let config = result(&[
                (&root, json!({ "trust_level": root_level })),
                (&cwd, json!({ "trust_level": cwd_level })),
            ]);
            assert_eq!(resolve(&config, &cwd).unwrap(), expected);
        }
        let config = result(&[
            (&root, json!({ "trust_level": "trusted" })),
            (&cwd, json!({})),
        ]);
        assert_eq!(resolve(&config, &cwd).unwrap(), WorkspaceTrust::Undecided);
    }

    #[test]
    fn intermediate_only_trust_requires_opt_in() {
        let (_tmp, root, parent, cwd) = workspace();
        git_directory(&root);
        let config = result(&[(&parent, json!({ "trust_level": "trusted" }))]);
        let decision = resolve(&config, &cwd).unwrap();
        assert_eq!(decision, WorkspaceTrust::Undecided);
        assert_eq!(
            decision.authorize(false),
            Err(WorkspaceUntrusted::Undecided)
        );
    }

    #[test]
    fn repository_root_trust_applies_without_an_exact_cwd_entry() {
        let (_tmp, root, parent, cwd) = workspace();
        git_directory(&root);
        let config = result(&[(&root, json!({ "trust_level": "trusted" }))]);
        let decision = resolve(&config, &cwd).unwrap();
        assert_eq!(decision, WorkspaceTrust::Trusted);
        assert_eq!(decision.authorize(false), Ok(()));

        let config = result(&[
            (&root, json!({ "trust_level": "untrusted" })),
            (&parent, json!({ "trust_level": "trusted" })),
        ]);
        assert_eq!(resolve(&config, &cwd).unwrap(), WorkspaceTrust::Untrusted);
    }

    #[test]
    fn checkout_boundary_excludes_outer_project_entries() {
        let (tmp, root, parent, cwd) = workspace();
        let config = result(&[(tmp.path(), json!({ "trust_level": "trusted" }))]);
        assert_eq!(resolve(&config, &cwd).unwrap(), WorkspaceTrust::Undecided);
        git_directory(&root);
        assert_eq!(resolve(&config, &cwd).unwrap(), WorkspaceTrust::Undecided);

        fs::write(parent.join(".git"), "gitdir: ../repo-metadata").unwrap();
        fs::create_dir(cwd.join(".git")).unwrap();
        let config = result(&[(&root, json!({ "trust_level": "trusted" }))]);
        assert_eq!(resolve(&config, &cwd).unwrap(), WorkspaceTrust::Undecided);
        let config = result(&[(&parent, json!({ "trust_level": "trusted" }))]);
        assert_eq!(resolve(&config, &cwd).unwrap(), WorkspaceTrust::Undecided);
    }

    #[test]
    fn linked_worktree_inherits_only_a_verified_main_root() {
        let (tmp, root, _, _) = workspace();
        git_directory(&root);
        let checkout = tmp.path().join("checkout");
        let cwd = checkout.join("sub");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(
            checkout.join(".git"),
            "gitdir: ../repo/.git/worktrees/checkout\n",
        )
        .unwrap();

        let registration = root.join(".git/worktrees/checkout");
        fs::create_dir_all(&registration).unwrap();
        fs::write(registration.join("commondir"), "../..\n").unwrap();
        fs::write(
            registration.join("gitdir"),
            format!("{}\n", checkout.join(".git").display()),
        )
        .unwrap();

        let config = result(&[
            (&root, json!({ "trust_level": "trusted" })),
            (&checkout, json!({ "trust_level": "untrusted" })),
        ]);
        assert_eq!(resolve(&config, &cwd).unwrap(), WorkspaceTrust::Trusted);

        fs::write(
            registration.join("gitdir"),
            format!("{}\n", root.join(".git").display()),
        )
        .unwrap();
        assert_eq!(resolve(&config, &cwd).unwrap(), WorkspaceTrust::Undecided);
    }

    #[test]
    fn only_undecided_may_use_trust_opt_in() {
        assert_eq!(WorkspaceTrust::Trusted.authorize(false), Ok(()));
        assert_eq!(
            WorkspaceTrust::Undecided.authorize(false),
            Err(WorkspaceUntrusted::Undecided)
        );
        assert_eq!(WorkspaceTrust::Undecided.authorize(true), Ok(()));
        for opt_in in [false, true] {
            assert_eq!(
                WorkspaceTrust::Untrusted.authorize(opt_in),
                Err(WorkspaceUntrusted::Explicit)
            );
        }
    }

    #[test]
    fn malformed_trust_cannot_be_authorized_as_undecided() {
        let (_tmp, root, _parent, cwd) = workspace();
        git_directory(&root);
        for config in [
            json!({}),
            json!({ "config": { "projects": [] } }),
            result(&[(&root, json!({"trust_level": "unknown"}))]),
        ] {
            assert!(matches!(
                resolve(&config, &cwd),
                Err(TrustReadError::InvalidConfig)
            ));
        }
        assert_eq!(
            resolve(&json!({"config": {}, "origins": {}}), &cwd).unwrap(),
            WorkspaceTrust::Undecided
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_project_keys_are_case_insensitive() {
        let (_tmp, root, _, cwd) = workspace();
        git_directory(&root);
        let upper_root = PathBuf::from(root.to_str().unwrap().to_ascii_uppercase());
        let config = result(&[(&upper_root, json!({ "trust_level": "untrusted" }))]);
        assert_eq!(resolve(&config, &cwd).unwrap(), WorkspaceTrust::Untrusted);
    }
}
