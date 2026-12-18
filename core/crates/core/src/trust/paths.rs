use super::{Action, Cow, DRIFT, LOCKED, Problem, Result, SCOPE, SIZE, UNQUALIFIED, UNSAFE};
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
    parent: Identity,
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
        let parent = canonical_directory(&profile).map_err(|problem| {
            if problem.1 == UNSAFE.1 {
                Problem::new(
                    UNSAFE.0,
                    UNSAFE.1,
                    if spelling(&profile).is_ok() {
                        Cow::Owned(format!(
                            "The provider profile path {} must be canonical and absolute.",
                            profile.display()
                        ))
                    } else {
                        Cow::Borrowed("Use an unambiguous absolute provider profile path.")
                    },
                    None,
                )
            } else {
                problem
            }
        })?;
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
            home: home.into(),
            settings: profile.clone(),
            profile,
            store,
            parent,
        })
    }

    pub(super) fn open_parent(&self) -> Result<File> {
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt as _;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
                FILE_SHARE_WRITE,
            };
            // Keep the profile directory bound to its pathname through replacement.
            fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&self.profile)
                .map_err(|_| DRIFT)?
        };
        #[cfg(unix)]
        let file = open(&self.profile).map_err(|_| DRIFT)?;
        if identity(&file).map_err(|_| DRIFT)? != self.parent {
            return Err(DRIFT);
        }
        Ok(file)
    }

    pub(super) fn lock(&self) -> Result<LockedFile> {
        let security = Namespace::new().map_err(|_| UNQUALIFIED)?;
        if canonical_directory(&self.profile)? != self.parent {
            return Err(DRIFT);
        }
        let name = self
            .store
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(UNQUALIFIED)?;
        let name = format!(".agent-subprocess-{name}.lock");
        #[cfg(unix)]
        let opened = security.open_workspace_lock(&self.open_parent()?, name.as_ref());
        #[cfg(windows)]
        let opened = security.open_workspace_lock(&self.profile.join(name));
        let file = opened.map_err(|_| Problem::new(
                UNQUALIFIED.0,
                UNQUALIFIED.1,
                Cow::Borrowed("Could not open the profile's workspace trust lock as a writable, empty regular file with safe group permissions."),
                None,
            ))?;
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
        let mismatch = |root| Problem::new(SCOPE.0, SCOPE.1, SCOPE.2, root);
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
        if canonical_directory(&self.profile).map_err(|_| DRIFT)? != self.parent
            || &self.read_store()? != current
        {
            return Err(DRIFT);
        }
        Ok(())
    }

    pub(super) fn read_store(&self) -> Result<FileSnapshot> {
        use crate::user_cli::screen::MAX_FILE;
        let file = open(&self.store).map_err(|error| {
            #[cfg(windows)]
            if let Some(problem) = store_lock_error(&error) {
                return problem;
            }
            if error.kind() == io::ErrorKind::NotFound {
                missing_store(&self.store)
            } else {
                Problem::new(
                    UNQUALIFIED.0,
                    UNQUALIFIED.1,
                    Cow::Borrowed("Could not open the provider trust store. Check that the CLI can read this file from the selected profile."),
                    None,
                )
            }
        })?;
        let meta = file.metadata().map_err(|_| DRIFT)?;
        if !meta.is_file() || alias(&meta) || !single_link(&file) {
            return Err(UNQUALIFIED);
        }
        let id = identity(&file).map_err(|_| DRIFT)?;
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
            id,
            bytes,
            #[cfg(unix)]
            metadata,
        })
    }
}

fn missing_store(path: &Path) -> Problem {
    let message = if path.file_name().is_some_and(|name| name == "config.toml") {
        "This Codex profile is missing config.toml. Initialize the selected CODEX_HOME with Codex, then close Codex before retrying."
    } else {
        "This Claude profile is missing .claude.json. Run Claude Code once in the selected profile to initialize its store and refresh any server-managed policy cache, then close it before retrying."
    };
    Problem::new(UNQUALIFIED.0, UNQUALIFIED.1, Cow::Borrowed(message), None)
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
    #[cfg(unix)]
    pub metadata: (u32, u32, u32, i64, i64),
}

#[cfg(unix)]
fn single_link(file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.metadata().is_ok_and(|meta| meta.nlink() == 1)
}

#[cfg(windows)]
pub(super) fn single_link(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file handle and output buffer are live for the call.
    (unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) }) != 0
        && info.nNumberOfLinks == 1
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
