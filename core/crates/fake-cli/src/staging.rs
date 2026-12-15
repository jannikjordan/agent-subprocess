//! Private staging files next to their destinations.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A staging file removed on drop unless it has already been published.
pub(crate) struct Staging(PathBuf);

impl Staging {
    /// Create a sibling under an unused name so an existing file stays intact.
    pub(crate) fn create(path: &Path) -> io::Result<(Self, File)> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = path.file_name().unwrap_or_default();
        loop {
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            let mut name = base.to_owned();
            name.push(format!(".{}-{next}.staging", std::process::id()));
            let staging = path.with_file_name(name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staging)
            {
                Ok(file) => return Ok((Self(staging), file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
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
