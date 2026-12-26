use super::{Action, Cow, DRIFT, LOCKED, Problem, Result, SCOPE, SIZE, UNQUALIFIED, UNSAFE};
use crate::{
    system::claims::{LockedFile, Namespace},
    system::platform,
    providers::Provider,
    screening::user_cli::{
        filesystem::{Identity, alias, identity, open, resolve_nearest},
        screen::Screen,
    },
};
use std::{
    collections::HashSet,
    fs::{self, File, TryLockError},
    io::{self, Read},
    path::{Path, PathBuf},
};
use tokio::time::Instant;

pub(super) fn spelling(path: &Path) -> Result<()> {
    let text = path.to_str().ok_or(UNSAFE)?;
    if !path.is_absolute() || path.parent().is_none()
        || !path.components().map(|p| p.as_os_str()).collect::<PathBuf>().as_os_str().eq(path.as_os_str())
        || text.chars().any(|c| c.is_control() || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return Err(UNSAFE);
    }
    #[cfg(windows)]
    if !text.as_bytes().get(1..3).is_some_and(|s| s == b":\\")
        || text[2..]
            .split('\\')
            .any(|p| p.contains([':', '~', '/']) || p.ends_with(['.', ' ']))
    {
        return Err(UNSAFE);
    }
    if text
        .split(std::path::MAIN_SEPARATOR)
        .any(|s| s == "." || s == "..")
    {
        return Err(UNSAFE);
    }
    Ok(())
}

pub(super) struct Paths {
    pub workspace: PathBuf,
    pub home: PathBuf,
    pub profile: PathBuf,
    pub store: PathBuf,
    pub settings: PathBuf,
    pub(super) profile_input: PathBuf,
    filename: String,
    settings_input: Option<PathBuf>,
    codex_default: bool,
    profile_binding: DirectoryBinding,
    store_parent: DirectoryBinding,
}

struct DirectoryBinding {
    path: PathBuf,
    id: Identity,
}

impl DirectoryBinding {
    fn new(path: &Path) -> Result<(PathBuf, Self)> {
        let resolution = resolve_nearest(path).map_err(|_| UNSAFE)?;
        let existing = platform::simplify(resolution.canonical_existing);
        let id = canonical_directory(&existing)?;
        let target = platform::simplify(resolution.target);
        spelling(&target)?;
        Ok((target, Self { path: existing, id }))
    }

    fn check(&self) -> Result<()> {
        if canonical_directory(&self.path).map_err(|_| DRIFT)? != self.id {
            return Err(DRIFT);
        }
        Ok(())
    }

    fn create_to(&self, destination: &Path) -> Result<()> {
        let missing = destination.strip_prefix(&self.path).map_err(|_| DRIFT)?;
        let mut current = self.path.clone();
        let mut id = self.id.clone();
        for entry in missing.components() {
            let _parent = open_bound_directory(&current, &id)?;
            current.push(entry);
            #[cfg(unix)]
            let created = {
                use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
                let name =
                    std::ffi::CString::new(entry.as_os_str().as_bytes()).map_err(|_| UNSAFE)?;
                // SAFETY: the live directory handle and terminated component are valid.
                if unsafe { libc::mkdirat(_parent.as_raw_fd(), name.as_ptr(), 0o777) } == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            };
            #[cfg(windows)]
            let created = fs::create_dir(&current);
            if let Err(error) = created
                && error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(UNQUALIFIED);
            }
            id = canonical_directory(&current).map_err(|_| DRIFT)?;
        }
        Ok(())
    }
}

impl Paths {
    pub(super) fn from_launch(
        provider: Provider,
        workspace: &Path,
        env: &[(std::ffi::OsString, std::ffi::OsString)],
    ) -> Result<Self> {
        let (key, filename) = match provider {
            Provider::Codex => ("CODEX_HOME", "config.toml"),
            Provider::Claude => ("CLAUDE_CONFIG_DIR", ".claude.json"),
        };
        let mut overrides = env.iter().filter(|(name, _)| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(key)
            } else {
                name == key
            }
        });
        let explicit = overrides.next().map(|(_, value)| Path::new(value));
        if overrides.next().is_some() || explicit.is_some_and(|path| spelling(path).is_err()) {
            return Err(UNQUALIFIED);
        }
        let default = env
            .iter()
            .filter(|(name, _)| {
                if cfg!(windows) {
                    !name.eq_ignore_ascii_case(key)
                } else {
                    name != key
                }
            })
            .cloned()
            .collect::<Vec<_>>();
        let store = provider.store(&default, Path::new("")).ok_or(UNQUALIFIED)?;
        let home = store
            .parent()
            .filter(|path| path.is_absolute())
            .ok_or(UNQUALIFIED)?;
        let profile = explicit.unwrap_or(if provider == Provider::Codex {
            &store
        } else {
            home
        });
        if provider == Provider::Codex && explicit.is_some() && !profile.is_dir() {
            return Err(UNQUALIFIED);
        }
        let mut paths = Self::new(workspace, home, profile.into(), filename)?;
        if provider == Provider::Codex && explicit.is_none() {
            paths.codex_default = true;
            paths.recheck_selection().map_err(|_| UNSAFE)?;
        }
        if provider == Provider::Claude && explicit.is_none() {
            paths.settings = DirectoryBinding::new(&store)?.0;
            paths.settings_input = Some(store);
        }
        Ok(paths)
    }

    pub(super) fn new(
        workspace: &Path,
        home: &Path,
        profile: PathBuf,
        filename: &str,
    ) -> Result<Self> {
        let workspace_id = canonical_directory(workspace)?;
        spelling(&profile)?;
        let (resolved_profile, profile_binding) = DirectoryBinding::new(&profile)?;
        let store = resolve_store(&resolved_profile.join(filename), filename == "config.toml")?;
        let store_name = store
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(UNSAFE)?;
        let store_name = store_name.to_ascii_lowercase();
        if (store_name.starts_with(".agent-subprocess-") && store_name.ends_with(".lock"))
            || (store_name.starts_with(".agent-subprocess-trust-") && store_name.ends_with(".tmp"))
        {
            return Err(UNSAFE);
        }
        let (parent, store_parent) = DirectoryBinding::new(store.parent().ok_or(UNSAFE)?)?;
        if filename == ".claude.json" && parent != resolved_profile && store_parent.path != parent {
            return Err(UNQUALIFIED);
        }
        if workspace_id == dir_id(home)?
            || [&resolved_profile, &parent].into_iter().any(|directory| {
                directory
                    .ancestors()
                    .any(|p| dir_id(p).is_ok_and(|id| id == workspace_id))
            })
        {
            return Err(UNSAFE);
        }
        Ok(Self {
            workspace: workspace.into(),
            home: home.into(),
            settings: resolved_profile.clone(),
            profile: resolved_profile,
            profile_input: profile,
            filename: filename.to_owned(),
            settings_input: None,
            codex_default: false,
            store,
            profile_binding,
            store_parent,
        })
    }

    pub(super) fn recheck_selection(&self) -> Result<()> {
        self.profile_binding.check()?;
        self.store_parent.check()?;
        let (profile, _) = DirectoryBinding::new(&self.profile_input).map_err(|_| DRIFT)?;
        let origin = if self.codex_default {
            &self.profile_input
        } else {
            &profile
        };
        if profile != self.profile
            || resolve_store(&origin.join(&self.filename), self.filename == "config.toml")
                .map_err(|_| DRIFT)?
                != self.store
        {
            return Err(DRIFT);
        }
        if let Some(settings) = &self.settings_input
            && DirectoryBinding::new(settings).map_err(|_| DRIFT)?.0 != self.settings
        {
            return Err(DRIFT);
        }
        Ok(())
    }

    pub(super) fn prepare_directories(&mut self) -> Result<()> {
        self.recheck_selection()?;
        let parent = self.store.parent().ok_or(UNSAFE)?;
        self.profile_binding.create_to(&self.profile)?;
        self.store_parent.create_to(parent)?;
        self.recheck_selection()?;
        if self.profile_binding.path != self.profile {
            self.profile_binding = DirectoryBinding::new(&self.profile)?.1;
        }
        if self.store_parent.path != parent {
            self.store_parent = DirectoryBinding::new(parent)?.1;
        }
        Ok(())
    }

    pub(super) fn selection_revision(&self) -> serde_json::Value {
        serde_json::json!([
            self.profile_binding.path,
            self.profile_binding.id,
            self.store_parent.path,
            self.store_parent.id,
        ])
    }

    pub(super) fn open_parent(&self) -> Result<File> {
        let parent = self.store.parent().ok_or(UNSAFE)?;
        open_bound_directory(parent, &self.store_parent.id)
    }

    pub(super) fn lock(&self) -> Result<LockedFile> {
        self.recheck_selection()?;
        let name = self
            .store
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(UNQUALIFIED)?;
        let name = format!(".agent-subprocess-{name}.lock");
        let _parent = self.open_parent()?;
        #[cfg(unix)]
        let opened = Namespace::open_workspace_lock(&_parent, name.as_ref());
        #[cfg(windows)]
        let opened = Namespace::open_workspace_lock(&self.store_parent.path.join(name));
        let file = opened.map_err(|_| {
            Problem::new(
                UNQUALIFIED.0,
                UNQUALIFIED.1,
                Cow::Borrowed("Could not open the workspace trust lock as an empty regular file."),
                None,
            )
        })?;
        self.recheck_selection()?;
        if link_count(&file).map_err(|_| UNQUALIFIED)? != 1 {
            return Err(UNQUALIFIED);
        }
        LockedFile::try_lock(file).map_err(|error| match error {
            TryLockError::WouldBlock => LOCKED,
            TryLockError::Error(_) => UNQUALIFIED,
        })
    }

    pub(super) fn scope(
        &self,
        provider: Provider,
        action: Action,
        deadline: Instant,
    ) -> Result<Screen> {
        let mut screen = Screen::new(provider, Default::default(), deadline);
        let (root, main) = screen.roots(&self.workspace).map_err(|_| UNSAFE)?;
        let main = platform::simplify(main);
        screen.attest_main_checkout(&main).map_err(|_| UNSAFE)?;
        let mismatch = |root| Problem::new(SCOPE.0, SCOPE.1, SCOPE.2, root);
        if root != self.workspace || main != root {
            canonical_directory(&main)?;
            return Err(mismatch(Some(main)));
        }
        if action == Action::Grant
            && !screen
                .empty_registry(&root.join(".git/worktrees"))
                .map_err(|_| UNSAFE)?
        {
            return Err(mismatch(None));
        }
        Ok(screen)
    }

    pub(super) fn recheck(
        &self,
        scope: &Screen,
        current: &FileSnapshot,
        deadline: Instant,
    ) -> Result<()> {
        scope.recheck_namespace(deadline).map_err(|_| DRIFT)?;
        self.recheck_store(current, deadline)
    }

    pub(super) fn recheck_store(&self, current: &FileSnapshot, deadline: Instant) -> Result<()> {
        crate::system::process::check_deadline(deadline).map_err(|_| DRIFT)?;
        self.recheck_selection()?;
        if &self.read_store()? != current {
            return Err(DRIFT);
        }
        Ok(())
    }

    pub(super) fn read_store(&self) -> Result<FileSnapshot> {
        use crate::screening::user_cli::screen::MAX_FILE;
        let file = match open(&self.store) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let bytes = if self.filename == ".claude.json" {
                    b"{}".to_vec()
                } else {
                    Vec::new()
                };
                return Ok(FileSnapshot {
                    id: None,
                    links: 0,
                    bytes,
                    #[cfg(unix)]
                    metadata: None,
                });
            }
            Err(_error) => {
                #[cfg(windows)]
                if let Some(problem) = store_lock_error(&_error) {
                    return Err(problem);
                }
                return Err(Problem::new(
                    UNQUALIFIED.0,
                    UNQUALIFIED.1,
                    Cow::Borrowed(
                        "Could not open the provider trust store. Check that the CLI can read this file from the selected profile.",
                    ),
                    None,
                ));
            }
        };
        let meta = file.metadata().map_err(|_| DRIFT)?;
        if !meta.is_file() || alias(&meta) {
            return Err(UNQUALIFIED);
        }
        let id = identity(&file).map_err(|_| DRIFT)?;
        let links = link_count(&file).map_err(|_| DRIFT)?;
        let mut bytes = Vec::new();
        file.take((MAX_FILE + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_error| {
                #[cfg(windows)]
                if let Some(problem) = store_lock_error(&_error) {
                    return problem;
                }
                DRIFT
            })?;
        if bytes.len() > MAX_FILE {
            return Err(SIZE);
        }
        #[cfg(unix)]
        let metadata = {
            use std::os::unix::fs::MetadataExt;
            (
                meta.uid(),
                meta.gid(),
                meta.mode(),
                meta.ctime(),
                meta.ctime_nsec(),
            )
        };
        Ok(FileSnapshot {
            id: Some(id),
            links,
            bytes,
            #[cfg(unix)]
            metadata: Some(metadata),
        })
    }
}

/// Resolve an existing or dangling final symlink without treating I/O errors as absence.
pub(super) fn resolve_store(path: &Path, codex: bool) -> Result<PathBuf> {
    let target = follow_store_links(path, codex)?;
    // Codex normalizes relative link targets for writes. If the loader would
    // read a different file through the OS, we cannot attest the same store.
    if codex && follow_store_links(path, false)? != target {
        return Err(UNSAFE);
    }
    Ok(target)
}

fn follow_store_links(path: &Path, codex: bool) -> Result<PathBuf> {
    let mut path = path.to_path_buf();
    let mut seen = HashSet::new();
    loop {
        if codex {
            let mut normalized = PathBuf::new();
            for component in path.components() {
                match component {
                    std::path::Component::ParentDir => {
                        normalized.pop();
                    }
                    component => normalized.push(component.as_os_str()),
                }
            }
            path = normalized;
        }
        let parent = path.parent().ok_or(UNSAFE)?;
        let name = path.file_name().ok_or(UNSAFE)?;
        if !seen.insert(path.clone()) {
            return Err(UNSAFE);
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&path)
                    .map(platform::simplify)
                    .map_err(|_| UNSAFE)?;
                if codex && target.starts_with("~") {
                    return Err(UNSAFE);
                }
                let link_parent = if codex {
                    parent.to_path_buf()
                } else {
                    DirectoryBinding::new(parent)?.0
                };
                path = link_parent.join(target);
                continue;
            }
            Ok(meta) if !meta.is_file() || alias(&meta) => return Err(UNSAFE),
            Ok(_) => {
                let target = platform::resolve(&path).map_err(|_| UNSAFE)?;
                spelling(&target)?;
                return Ok(target);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(UNSAFE),
        }
        let (resolved_parent, _) = DirectoryBinding::new(parent)?;
        let target = resolved_parent.join(name);
        spelling(&target)?;
        return Ok(target);
    }
}

pub(super) fn canonical_directory(path: &Path) -> Result<Identity> {
    spelling(path)?;
    #[cfg(windows)]
    if crate::system::claims::verified_volume_root(path).is_none() {
        return Err(UNQUALIFIED);
    }
    if path.ancestors().take(129).count() > 128
        || path
            .ancestors()
            .any(|p| !fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !alias(&m)))
        || platform::resolve(path).map_err(|_| UNSAFE)?.as_os_str() != path.as_os_str()
    {
        return Err(UNSAFE);
    }
    dir_id(path)
}

fn open_bound_directory(parent: &Path, id: &Identity) -> Result<File> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };
        // Keep the directory bound to its pathname through replacement.
        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(parent)
            .map_err(|_| DRIFT)?
    };
    #[cfg(unix)]
    let file = open(parent).map_err(|_| DRIFT)?;
    if identity(&file).map_err(|_| DRIFT)? != *id {
        return Err(DRIFT);
    }
    Ok(file)
}

fn dir_id(path: &Path) -> Result<Identity> {
    identity(&open(path).map_err(|_| UNSAFE)?).map_err(|_| UNSAFE)
}

#[derive(PartialEq, Eq)]
pub(super) struct FileSnapshot {
    pub id: Option<Identity>,
    pub links: u64,
    pub bytes: Vec<u8>,
    #[cfg(unix)]
    pub metadata: Option<(u32, u32, u32, i64, i64)>,
}

#[cfg(unix)]
fn link_count(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    file.metadata().map(|meta| meta.nlink())
}

#[cfg(windows)]
pub(super) fn link_count(file: &File) -> io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file handle and output buffer are live for the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(info.nNumberOfLinks))
}

#[cfg(windows)]
pub(super) fn store_lock_error(error: &io::Error) -> Option<Problem> {
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
    matches!(
        error.raw_os_error().map(|code| code as u32),
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
    )
    .then_some(Problem::new(
        LOCKED.0,
        LOCKED.1,
        Cow::Borrowed("Another process has locked the provider trust store."),
        None,
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn codex_refuses_when_lexical_link_resolution_disagrees_with_the_loader() {
        let temp = platform::TemporaryDirectory::for_test();
        let base = temp.path();
        let profile = base.join("profile");
        let nested = base.join("nested");
        let actual = base.join("actual");
        for directory in [&profile, &nested, &actual] {
            fs::create_dir(directory).unwrap();
        }
        symlink(&actual, nested.join("alias")).unwrap();
        symlink("../target.toml", actual.join("hop")).unwrap();
        symlink(nested.join("alias/hop"), profile.join("config.toml")).unwrap();
        let store = profile.join("config.toml");
        assert_eq!(
            follow_store_links(&store, true).unwrap(),
            nested.join("target.toml")
        );
        assert_eq!(
            follow_store_links(&store, false).unwrap(),
            base.join("target.toml")
        );
        assert_eq!(resolve_store(&store, true).unwrap_err().1, UNSAFE.1);
    }

    #[test]
    fn retargeted_store_link_cannot_write_into_the_workspace() {
        let temp = platform::TemporaryDirectory::for_test();
        let base = temp.path();
        let profile = base.join("profile");
        let workspace = base.join("workspace");
        fs::create_dir(&profile).unwrap();
        fs::create_dir(&workspace).unwrap();
        let store = profile.join(".claude.json");
        symlink(base.join("original.json"), &store).unwrap();
        let paths = Paths::new(&workspace, base, profile.clone(), ".claude.json").unwrap();
        fs::remove_file(&store).unwrap();
        symlink(workspace.join("redirected.json"), &store).unwrap();
        assert_eq!(paths.recheck_selection().unwrap_err().1, DRIFT.1);
        assert!(Paths::new(&workspace, base, profile, ".claude.json").is_err());
        assert!(!workspace.join("redirected.json").exists());
    }

    #[test]
    fn a_store_link_cannot_replace_another_transactions_lock() {
        let temp = platform::TemporaryDirectory::for_test();
        let base = temp.path();
        let profile = base.join("profile");
        let workspace = base.join("workspace");
        fs::create_dir(&profile).unwrap();
        fs::create_dir(&workspace).unwrap();
        let lock = profile.join(".agent-subprocess-other.toml.lock");
        fs::write(&lock, []).unwrap();
        symlink(&lock, profile.join("config.toml")).unwrap();
        assert!(Paths::new(&workspace, base, profile, "config.toml").is_err());
        assert_eq!(fs::metadata(lock).unwrap().len(), 0);
    }
}
