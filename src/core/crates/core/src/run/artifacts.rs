//! Files a run hands to its caller. They are staged beside their destination
//! and published by one rename, so a caller never sees half a result.

use crate::base::failure::Failure;
use crate::system::platform::{random_hex, rename_new};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The destination as staging uses it: an existing directory with an absolute
/// path, without "." and ".." and with the separators of the host. Windows
/// takes the extended-length form literally.
pub(crate) fn destination(path: &Path) -> Option<PathBuf> {
    (path.is_absolute() && path.is_dir()).then(|| std::path::absolute(path).ok()).flatten()
}

#[cfg(test)]
tokio::task_local! {
    /// The random part of the published folder name, to provoke a collision.
    pub(crate) static TEST_FOLDER_NAME: String;
}

fn folder_name() -> String {
    #[cfg(test)]
    if let Ok(name) = TEST_FOLDER_NAME.try_with(Clone::clone) {
        return name;
    }
    random_hex()
}

/// One published file.
#[derive(Debug, serde::Serialize)]
pub(crate) struct Artifact {
    path: String,
    media_type: &'static str,
    byte_count: u64,
}

/// The files of one run in a private folder of `artifact_dir`. Dropping it
/// removes the folder, unless it was published.
#[derive(Debug)]
pub(crate) struct Staging {
    directory: PathBuf,
    staged: PathBuf,
    files: Vec<(String, u64)>,
    published: bool,
}

impl Staging {
    pub(crate) fn create(directory: &Path) -> io::Result<Self> {
        let staged = directory.join(format!(".agent-subprocess-{}.partial", random_hex()));
        std::fs::create_dir(&staged)?;
        Ok(Self { directory: directory.to_owned(), staged, files: Vec::new(), published: false })
    }

    /// Write the next image and close it.
    pub(crate) fn add_png(&mut self, data: &[u8]) -> io::Result<()> {
        let name = format!("image-{}.png", self.files.len() + 1);
        let mut file = std::fs::File::create_new(self.staged.join(&name))?;
        file.write_all(data)?;
        file.flush()?;
        self.files.push((name, data.len() as u64));
        Ok(())
    }

    /// Remove the staged files after a failed run. The failure stays the same
    /// and says so if the folder could not be removed.
    pub(crate) fn discard(mut self, failure: Failure) -> Failure {
        self.published = true;
        match std::fs::remove_dir_all(&self.staged) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                failure.with_note("A .partial folder could not be removed from artifact_dir.")
            }
            _ => failure,
        }
    }

    pub(crate) fn paths(&self) -> Vec<PathBuf> {
        self.files.iter().map(|(name, _)| self.staged.join(name)).collect()
    }

    /// Give the folder its final name, which must not exist yet. After a
    /// failure the files are still staged.
    pub(crate) fn publish(&mut self) -> io::Result<Vec<Artifact>> {
        let published = self.directory.join(format!("images-{}", folder_name()));
        rename_new(&self.staged, &published)?;
        self.published = true;
        Ok(self.files.iter().map(|(name, byte_count)| Artifact {
            path: published.join(name).to_string_lossy().into_owned(),
            media_type: "image/png",
            byte_count: *byte_count,
        }).collect())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.published {
            // Removes a link itself and does not follow it.
            let _ = std::fs::remove_dir_all(&self.staged);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::platform::TemporaryDirectory;

    fn entries(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(directory).unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn staged(directory: &Path) -> Staging {
        let mut staging = Staging::create(directory).unwrap();
        staging.add_png(b"one").unwrap();
        staging.add_png(b"two").unwrap();
        staging
    }

    /// What a core that dies on either side of the rename leaves behind is what
    /// these two states show: a partial folder, or a complete one.
    #[test]
    fn files_move_from_the_partial_folder_to_a_new_one_or_disappear() {
        let base = TemporaryDirectory::for_test();
        let staging = staged(base.path());
        assert!(matches!(entries(base.path()).as_slice(), [name] if name.ends_with(".partial")));
        drop(staging);
        assert!(entries(base.path()).is_empty());

        let artifacts = staged(base.path()).publish().unwrap();
        assert!(matches!(entries(base.path()).as_slice(), [name] if name.starts_with("images-")));
        assert_eq!(artifacts.len(), 2);
        assert_eq!(std::fs::read(&artifacts[1].path).unwrap(), b"two");
        assert!(Path::new(&artifacts[1].path).is_absolute());
        assert_eq!((artifacts[1].media_type, artifacts[1].byte_count), ("image/png", 3));
    }

    #[cfg(unix)]
    #[test]
    fn a_staging_folder_replaced_by_a_link_leaves_the_target() {
        let base = TemporaryDirectory::for_test();
        let target = base.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("kept"), "kept").unwrap();
        let staging = staged(base.path());
        std::fs::remove_dir_all(&staging.staged).unwrap();
        std::os::unix::fs::symlink(&target, &staging.staged).unwrap();
        drop(staging);
        assert_eq!(entries(&target), ["kept"]);
        assert_eq!(entries(base.path()), ["target"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_removed_is_told_beside_the_failure() {
        use std::os::unix::fs::PermissionsExt;
        let base = TemporaryDirectory::for_test();
        let staging = staged(base.path());
        let folder = staging.staged.clone();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        let failure = staging.discard(Failure::protocol("Synthetic."));
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(failure.code, "protocol_error");
        assert!(failure.message.starts_with("Synthetic. A .partial folder"), "{}", failure.message);
    }

    /// Windows takes the extended-length form literally, so "/" and ".." have
    /// to be gone before the rename.
    #[cfg(windows)]
    #[test]
    fn a_destination_with_slashes_and_parent_steps_publishes() {
        let base = TemporaryDirectory::for_test();
        std::fs::create_dir(base.path().join("a")).unwrap();
        std::fs::create_dir(base.path().join("b")).unwrap();
        let text = format!("{}/a/../b", base.path().display());
        let folder = destination(Path::new(&text)).unwrap();
        assert!(!folder.to_str().unwrap().contains('/') && !folder.to_str().unwrap().contains(".."));
        let artifacts = staged(&folder).publish().unwrap();
        assert_eq!(std::fs::read(&artifacts[0].path).unwrap(), b"one");
    }
}
