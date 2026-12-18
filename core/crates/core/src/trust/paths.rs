use super::{Action, DRIFT, LOCKED, Problem, Result, SCOPE, SIZE, UNQUALIFIED, UNSAFE};
use crate::{
    claims::{LockedFile, Namespace},
    platform,
    providers::Provider,
    user_cli::{
        filesystem::{Identity, alias, identity, open},
        screen::Screen,
    },
};
use std::{
    fs::{self, File, TryLockError},
    io::Read,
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
    pub profile: PathBuf,
    pub store: PathBuf,
    pub settings: PathBuf,
    parent: Identity,
    #[cfg(windows)]
    codex_readers: std::cell::Cell<bool>,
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
        let mut paths = Self::new(workspace, home, profile.into(), filename)?;
        if provider == Provider::Claude && explicit.is_none() {
            paths.settings = store;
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
        let parent = canonical_directory(&profile)?;
        if workspace_id == dir_id(home)?
            || profile
                .ancestors()
                .any(|p| dir_id(p).is_ok_and(|id| id == workspace_id))
        {
            return Err(UNSAFE);
        }
        let store = profile.join(filename);
        Ok(Self {
            workspace: workspace.into(),
            settings: profile.clone(),
            profile,
            store,
            parent,
            #[cfg(windows)]
            codex_readers: std::cell::Cell::new(false),
        })
    }

    #[cfg(unix)]
    pub(super) fn open_parent(&self) -> Result<File> {
        let file = open(&self.profile).map_err(|_| DRIFT)?;
        if identity(&file).map_err(|_| DRIFT)? != self.parent {
            return Err(DRIFT);
        }
        Ok(file)
    }

    pub(super) fn lock(&self, allow_codex_readers: bool) -> Result<LockedFile> {
        #[cfg(not(windows))]
        let _ = allow_codex_readers;
        #[cfg(windows)]
        self.codex_readers.set(false);
        let security = Namespace::new().map_err(|_| UNQUALIFIED)?;
        if security.verify_directory(&self.profile, true).is_err() {
            #[cfg(windows)]
            if allow_codex_readers
                && security
                    .verify_codex_profile_readers(&self.profile, &self.store)
                    .is_ok()
            {
                self.codex_readers.set(true);
            }
            #[cfg(windows)]
            if !self.codex_readers.get() {
                return Err(Problem(
                    UNQUALIFIED.0,
                    UNQUALIFIED.1,
                    "Use a separate profile directory owned by your Windows account with ACL inheritance disabled and access granted only to your account. Set CODEX_HOME or CLAUDE_CONFIG_DIR to its absolute path.",
                    None,
                ));
            }
            #[cfg(unix)]
            return Err(Problem(
                UNQUALIFIED.0,
                UNQUALIFIED.1,
                "Use a provider profile directory owned by the current user with mode 0700. Set chmod 700 on the profile and remove any extended ACL.",
                None,
            ));
        }
        let name = self
            .store
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(UNQUALIFIED)?;
        let file = security
            .open_file(&self.profile.join(format!(".agent-subprocess-{name}.lock")))
            .map_err(|_| UNQUALIFIED)?;
        if !single_link(&file) || dir_id(&self.profile)? != self.parent {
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
        let mismatch = |root| Problem(SCOPE.0, SCOPE.1, SCOPE.2, root);
        if root != self.workspace || main != root {
            canonical_directory(&main)?;
            return Err(mismatch(Some(main)));
        }
        screen.directory(&self.profile).map_err(|_| UNQUALIFIED)?;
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
        crate::process::check_deadline(deadline).map_err(|_| DRIFT)?;
        #[cfg(windows)]
        if self.codex_readers.get() {
            Namespace::new()
                .and_then(|security| {
                    security.verify_codex_profile_readers(&self.profile, &self.store)
                })
                .map_err(|_| DRIFT)?;
        }
        if canonical_directory(&self.profile).map_err(|_| DRIFT)? != self.parent
            || &FileSnapshot::read(&self.store)? != current
        {
            return Err(DRIFT);
        }
        Ok(())
    }
}

pub(super) fn canonical_directory(path: &Path) -> Result<Identity> {
    spelling(path)?;
    #[cfg(windows)]
    if crate::claims::verified_volume_root(path).is_none() {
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

fn dir_id(path: &Path) -> Result<Identity> {
    identity(&open(path).map_err(|_| UNSAFE)?).map_err(|_| UNSAFE)
}

#[derive(PartialEq, Eq)]
pub(super) struct FileSnapshot {
    pub id: Identity,
    pub bytes: Vec<u8>,
}

impl FileSnapshot {
    pub(super) fn read(path: &Path) -> Result<Self> {
        use crate::user_cli::screen::MAX_FILE;
        let file = open(path).map_err(|_| UNQUALIFIED)?;
        let meta = file.metadata().map_err(|_| DRIFT)?;
        if !meta.is_file() || alias(&meta) || !single_link(&file) {
            return Err(UNQUALIFIED);
        }
        let id = identity(&file).map_err(|_| DRIFT)?;
        let mut bytes = Vec::new();
        file.take((MAX_FILE + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| DRIFT)?;
        if bytes.len() > MAX_FILE {
            return Err(SIZE);
        }
        Ok(Self { id, bytes })
    }
}

#[cfg(unix)]
fn single_link(file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.metadata().is_ok_and(|meta| meta.nlink() == 1)
}

#[cfg(windows)]
fn single_link(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file handle and output buffer are live for the call.
    (unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) }) != 0
        && info.nNumberOfLinks == 1
}
