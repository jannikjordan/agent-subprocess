//! Private staging files next to their destinations.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};

/// A staging file removed on drop unless it has already been published.
pub(crate) struct Staging(PathBuf);

impl Staging {
    /// Create a sibling under an unused name so an existing file stays intact.
    #[cfg(unix)]
    pub(crate) fn create(path: &Path) -> io::Result<(Self, File)> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = path.file_name().unwrap_or_default();
        loop {
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            let mut name = base.to_owned();
            name.push(format!(".{}-{next}.staging", std::process::id()));
            let staging = path.with_file_name(name);
            match Self::create_at(staging) {
                Ok(staging) => return Ok(staging),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// Create an empty stage at an owned path without replacing an existing file.
    pub(crate) fn create_at(path: PathBuf) -> io::Result<(Self, File)> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok((Self(path), file))
    }

    /// The path used to publish the staged content.
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
