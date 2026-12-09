use crate::platform;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(super) struct Namespace(u32);

impl Namespace {
    pub(super) fn account_paths() -> Option<(PathBuf, PathBuf)> {
        let home = PathBuf::from(platform::account_home()?);
        let state = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/state"
        };
        home.is_absolute().then(|| ("/".into(), home.join(state)))
    }

    pub(super) fn new() -> io::Result<Self> {
        // SAFETY: getuid takes no arguments and returns the current real UID.
        Ok(Self(unsafe { libc::getuid() }))
    }

    pub(super) fn create_directory(&self, path: &Path) -> io::Result<()> {
        platform::create_private_directory(path)
    }

    pub(super) fn verify_directory(&self, path: &Path, private: bool) -> io::Result<()> {
        let info = fs::symlink_metadata(path)?;
        let mode = info.mode() & 0o777;
        let allowed = if private {
            info.uid() == self.0 && mode == 0o700
        } else {
            (info.uid() == self.0 || info.uid() == 0) && mode & 0o022 == 0
        };
        if !info.is_dir() || !allowed {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    pub(super) fn open_file(&self, path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let info = file.metadata()?;
        if !info.is_file()
            || info.uid() != self.0
            || info.mode() & 0o777 != 0o600
            || info.len() != 0
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }
}
