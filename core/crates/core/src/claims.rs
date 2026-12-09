//! Exclusive writer claims shared by persistent runs and interactive sessions.

mod sha256;

use crate::failure::Failure;
use crate::platform;
use crate::providers::{Provider, is_session_id};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// Keep the file open until the provider and its children have been cleaned up.
pub(crate) struct Claim {
    _file: File,
    id: String,
}

/// The store used by an adapter, before the native session ID is known.
pub(crate) struct Store {
    provider: Provider,
    path: Option<PathBuf>,
}

impl Store {
    pub(crate) fn new(provider: Provider, path: Option<PathBuf>) -> Self {
        Self { provider, path }
    }

    pub(crate) fn acquire(&self, id: &str) -> Result<Claim, Failure> {
        if !is_session_id(id) {
            return Err(Failure::protocol(
                "The provider reported an invalid session ID.",
            ));
        }
        let path = self.path.as_deref().ok_or_else(store_error)?;
        // A missing default store must still let the provider report session_not_found.
        let canonical = platform::resolve_missing(path).map_err(|_| store_error())?;
        let key = claim_key(self.provider, &canonical, id);
        let directory = claim_directory().ok_or_else(claim_error)?;
        prepare_directory(&directory).map_err(|_| claim_error())?;
        let file = open_file(&directory.join(key)).map_err(|_| claim_error())?;
        match file.try_lock() {
            Ok(()) => Ok(Claim {
                _file: file,
                id: id.into(),
            }),
            Err(TryLockError::WouldBlock) => Err(Failure::new(
                "session_busy",
                "Another library operation is writing to this session.",
            )),
            Err(TryLockError::Error(_)) => Err(claim_error()),
        }
    }

    /// Claim a fresh ID before readiness or the first send. A resume is already
    /// claimed, so its reported ID must match the one requested.
    pub(crate) fn ready(&self, claim: &mut Option<Claim>, id: Option<&str>) -> Result<(), Failure> {
        if let Some(held) = claim {
            if id != Some(held.id.as_str()) {
                return Err(Failure::protocol(
                    "The provider reported a different session ID.",
                ));
            }
        } else if let Some(id) = id {
            *claim = Some(self.acquire(id)?);
        }
        Ok(())
    }
}

fn store_error() -> Failure {
    Failure::new(
        "core_error",
        "The provider's session store could not be resolved.",
    )
}

fn claim_error() -> Failure {
    Failure::new(
        "core_error",
        "The session writer claim could not be acquired.",
    )
}

fn claim_directory() -> Option<PathBuf> {
    let base = crate::hooks::get(crate::hooks::CONFINE)
        .map(PathBuf::from)
        .or_else(account_state_directory)?;
    Some(base.join("agent-subprocess").join("claims"))
}

#[cfg(unix)]
fn account_state_directory() -> Option<PathBuf> {
    let home = PathBuf::from(platform::account_home()?);
    let relative = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".local/state"
    };
    home.is_absolute().then(|| home.join(relative))
}

#[cfg(windows)]
fn account_state_directory() -> Option<PathBuf> {
    use windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData;
    platform::known_folder(&FOLDERID_LocalAppData)
}

fn prepare_directory(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    match platform::create_private_directory(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: getuid takes no arguments and returns the current real UID.
        if metadata.mode() & 0o777 != 0o700 || metadata.uid() != unsafe { libc::getuid() } {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

fn open_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    // Keep an empty file at a stable pathname between operations. Unlinking
    // it could let two processes lock different inodes for the same key.
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn claim_key(provider: Provider, store: &Path, id: &str) -> String {
    let mut bytes = Vec::new();
    let path = path_bytes(store.as_os_str());
    for field in [provider.name().as_bytes(), &path, id.as_bytes()] {
        bytes.extend_from_slice(&(field.len() as u64).to_le_bytes());
        bytes.extend_from_slice(field);
    }
    format!("{}.lock", sha256::hex(bytes))
}

#[cfg(unix)]
fn path_bytes(path: &OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_bytes().to_vec()
}

#[cfg(windows)]
fn path_bytes(path: &OsStr) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    path.encode_wide().flat_map(u16::to_le_bytes).collect()
}

#[test]
fn claim_keys_distinguish_provider_store_and_session() {
    let store = Path::new("one");
    let key = claim_key(Provider::Claude, store, "id");
    assert_ne!(key, claim_key(Provider::Codex, store, "id"));
    assert_ne!(key, claim_key(Provider::Claude, Path::new("two"), "id"));
    assert_ne!(key, claim_key(Provider::Claude, store, "other"));
}
