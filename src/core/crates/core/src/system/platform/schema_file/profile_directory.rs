//! Private Anthropic profile roots held until restricted process settlement.
//!
//! The owner outlives the CLI that uses the root: a future drops the process it
//! waits for before what was bound ahead of it.

use super::{Access, Base, Kind, Namespace, Node, os, refused};
use crate::base::failure::Failure;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const MARKER_NAME: &str = ".agent-subprocess-owner";
const MARKER_CONTENT: &[u8] = b"agent-subprocess restricted Claude profile directory\n";
const PROFILE_NAME: &str = "profiles";

#[cfg(test)]
tokio::task_local! {
    /// The only temporary base of this task, so that a test counts its own roots.
    pub(crate) static TEST_PROFILE_BASE: PathBuf;
}

pub(crate) struct ProfileDirectory {
    security: Namespace,
    base: Base,
    root: Node,
    /// Taken by the removal, which is tried once.
    marker: Option<Node>,
    path: PathBuf,
}

impl ProfileDirectory {
    /// Reserve an empty profile root under a permission-checked temporary base.
    pub(crate) fn new() -> Result<Self, Failure> {
        candidates()
            .iter()
            .find_map(|candidate| Self::create(candidate, &random_name()).ok())
            .ok_or_else(|| Failure::new(
                "core_error",
                "The core could not reserve an isolated Claude profile directory. Check temporary directory ownership, permissions and available space.",
            ))
    }

    fn create(candidate: &Path, name: &OsStr) -> io::Result<Self> {
        let security = Namespace::new()?;
        // Walk from the volume root without canonicalizing links. Each
        // component is opened without following links and verified in order.
        #[cfg(unix)]
        let location = super::Location {
            root: "/".into(),
            relative: candidate
                .strip_prefix("/")
                .map_err(|_| refused())?
                .to_owned(),
            profile_drive: false,
        };
        #[cfg(windows)]
        let location = os::location(candidate)?;

        let nodes = Base::walk(&security, &location, os::verify_mount)?;
        let path = location
            .root
            .join(&location.relative)
            .join(name)
            .join(PROFILE_NAME);
        if path.to_str().is_none() {
            return Err(refused());
        }
        let base = Base { location, nodes };
        base.verify(&security)?;
        let root = Node::bind(
            os::create(&security, base.handle(), name, Kind::Directory)?,
            Kind::Directory,
        )
        .inspect_err(|_| cleanup_diagnostic())?;
        let marker_name = OsStr::new(MARKER_NAME);
        let marker = os::verify(
            &security,
            &root.handle,
            Kind::Directory,
            Access::Private,
            false,
        )
        .and_then(|_| os::create(&security, &root.handle, marker_name, Kind::File))
        .and_then(|file| Node::bind(file, Kind::File));
        let marker = match marker {
            Ok(marker) => marker,
            Err(error) => {
                // Initialization did not establish ownership. Only unlink the
                // directory if the checked entry is still empty.
                if os::remove(base.handle(), name, &root, Kind::Directory).is_err() {
                    cleanup_diagnostic();
                }
                return Err(error);
            }
        };
        if let Err(error) = (&marker.handle).write_all(MARKER_CONTENT) {
            let removed = os::remove(&root.handle, marker_name, &marker, Kind::File);
            drop(marker);
            if removed
                .and_then(|()| os::remove(base.handle(), name, &root, Kind::Directory))
                .is_err()
            {
                cleanup_diagnostic();
            }
            return Err(error);
        }

        let owner = Self {
            security,
            base,
            root,
            marker: Some(marker),
            path,
        };
        if let Err(error) = os::create(
            &owner.security,
            &owner.root.handle,
            OsStr::new(PROFILE_NAME),
            Kind::Directory,
        )
        .and_then(|profile| {
            os::verify(
                &owner.security,
                &profile,
                Kind::Directory,
                Access::Private,
                false,
            )
        }) {
            let _ = owner.cleanup();
            return Err(error);
        }
        Ok(owner)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Remove only the pinned directory with its original ownership marker.
    /// An owner that is dropped without this removes it the same way.
    pub(crate) fn cleanup(mut self) -> Result<(), Failure> {
        self.remove(|| Ok(())).map_err(|_| {
            cleanup_diagnostic();
            Failure::new(
                "core_error",
                "The core could not clean up an isolated Claude profile directory.",
            )
        })
    }

    fn remove(&mut self, before_delete: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let own = self.marker.take().ok_or_else(refused)?;
        self.base.verify(&self.security)?;
        let root_path = self.path.parent().ok_or_else(refused)?;
        let name = root_path.file_name().ok_or_else(refused)?;
        let root = Node::bind(
            os::open_cleanup_directory(self.base.handle(), name)?,
            Kind::Directory,
        )?;
        self.root.require(&root, Kind::Directory)?;
        os::verify(
            &self.security,
            &root.handle,
            Kind::Directory,
            Access::Private,
            false,
        )?;
        let marker = Node::bind(
            os::open_read_file(&root.handle, OsStr::new(MARKER_NAME))?,
            Kind::File,
        )?;
        own.require(&marker, Kind::File)?;
        let mut contents = Vec::new();
        (&marker.handle)
            .take((MARKER_CONTENT.len() + 1) as u64)
            .read_to_end(&mut contents)?;
        if contents != MARKER_CONTENT {
            return Err(refused());
        }
        // Close both marker handles before deletion on Windows.
        drop(marker);
        drop(own);
        before_delete()?;
        os::remove_tree(self.base.handle(), name, &root)
    }
}

impl Drop for ProfileDirectory {
    /// The way out of an early return or a dropped future.
    fn drop(&mut self) {
        if self.marker.is_some() && self.remove(|| Ok(())).is_err() {
            cleanup_diagnostic();
        }
    }
}

fn random_name() -> std::ffi::OsString {
    format!("agent-subprocess-claude-profiles-{}", crate::system::platform::random_hex()).into()
}

fn candidates() -> Vec<PathBuf> {
    #[cfg(test)]
    if let Ok(base) = TEST_PROFILE_BASE.try_with(Clone::clone) {
        return vec![base];
    }
    let mut bases = Vec::new();
    #[cfg(debug_assertions)]
    bases.extend(["TMPDIR", "TEMP", "TMP"].into_iter().filter_map(|name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }));
    #[cfg(target_os = "macos")]
    bases.extend(["/private/tmp", "/private/var/tmp"].map(PathBuf::from));
    #[cfg(target_os = "linux")]
    bases.extend(["/tmp", "/var/tmp", "/dev/shm"].map(PathBuf::from));
    #[cfg(windows)]
    bases.extend(
        crate::system::platform::account_known_folder(
            &windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData,
        )
        .map(|path| path.join("Temp")),
    );
    bases
}

fn cleanup_diagnostic() {
    let _ = writeln!(
        io::stderr(),
        "The core could not clean up an isolated Claude profile directory."
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::platform::TemporaryDirectory;
    use std::fs;

    #[test]
    fn exclusive_creation_and_cleanup_preserve_a_replacement_with_the_same_owner() {
        let temp = TemporaryDirectory::for_test();
        let name = OsStr::new("owned");
        let run = ProfileDirectory::create(temp.path(), name).unwrap();
        assert_eq!(
            ProfileDirectory::create(temp.path(), name)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        #[cfg(unix)]
        let path = {
            let path = temp.path().join(name);
            fs::rename(&path, temp.path().join("moved")).unwrap();
            path
        };
        #[cfg(windows)]
        let (run, path) = {
            // Model a replacement without relying on NTFS permitting a
            // directory rename while its descendants have open handles.
            let mut run = run;
            let path = temp.path().join("replacement");
            run.path = path.join(PROFILE_NAME);
            (run, path)
        };
        crate::system::platform::create_private_directory(&path).unwrap();
        fs::write(path.join(MARKER_NAME), MARKER_CONTENT).unwrap();
        fs::write(path.join("sentinel"), b"unrelated").unwrap();
        assert!(run.cleanup().is_err());
        assert_eq!(fs::read(path.join("sentinel")).unwrap(), b"unrelated");
    }

    #[cfg(windows)]
    #[test]
    fn a_held_profile_base_cannot_be_renamed() {
        let temp = TemporaryDirectory::for_test();
        let run = ProfileDirectory::create(temp.path(), OsStr::new("owned")).unwrap();
        assert!(fs::rename(temp.path(), temp.path().with_file_name("moved-base")).is_err());
        run.cleanup().unwrap();
    }

    #[test]
    fn cleanup_preserves_a_replacement_installed_after_validation() {
        let temp = TemporaryDirectory::for_test();
        let name = OsStr::new("owned");
        let mut run = ProfileDirectory::create(temp.path(), name).unwrap();
        let nested = run.path().join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("run-output"), b"owned").unwrap();
        let original = temp.path().join(name);
        let moved = temp.path().join("moved");
        let sentinel = original.join("sentinel");
        let result = run.remove(|| {
            fs::rename(&original, &moved).unwrap();
            crate::system::platform::create_private_directory(&original).unwrap();
            fs::write(&sentinel, b"preserve").unwrap();
            Ok(())
        });
        assert_eq!(fs::read(sentinel).unwrap(), b"preserve");
        #[cfg(unix)]
        {
            assert!(
                result.is_err(),
                "the original name no longer identifies the pinned directory"
            );
            assert!(
                !moved.join(PROFILE_NAME).exists(),
                "cleanup must traverse the original directory"
            );
        }
        #[cfg(windows)]
        {
            result.unwrap();
            assert!(
                !moved.exists(),
                "cleanup must remove the original directory by handle"
            );
        }
    }

    #[tokio::test]
    async fn a_dropped_owner_removes_its_root_and_leaves_another() {
        let temp = TemporaryDirectory::for_test();
        let root_of = |run: &ProfileDirectory| run.path().parent().unwrap().to_owned();
        let run = ProfileDirectory::create(temp.path(), OsStr::new("dropped")).unwrap();
        let root = root_of(&run);
        let waiting = async move {
            let _run = run;
            std::future::pending::<()>().await;
        };
        assert!(tokio::time::timeout(std::time::Duration::ZERO, waiting).await.is_err());
        assert!(!root.exists());
        let run = ProfileDirectory::create(temp.path(), OsStr::new("changed")).unwrap();
        let root = root_of(&run);
        fs::write(root.join(MARKER_NAME), b"changed").unwrap();
        drop(run);
        assert!(root.is_dir());
    }

    #[test]
    fn cleanup_requires_the_original_marker() {
        let temp = TemporaryDirectory::for_test();
        let run = ProfileDirectory::create(temp.path(), OsStr::new("owned")).unwrap();
        let root = run.path().parent().unwrap().to_owned();
        fs::write(root.join(MARKER_NAME), b"changed").unwrap();
        assert!(run.cleanup().is_err());
        assert!(root.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_unlinks_a_profile_symlink_without_following_it() {
        use std::os::unix::fs::symlink;
        let temp = TemporaryDirectory::for_test();
        let target = temp.path().join("unrelated");
        fs::create_dir(&target).unwrap();
        let sentinel = target.join("sentinel");
        fs::write(&sentinel, b"preserve").unwrap();
        let run = ProfileDirectory::create(temp.path(), OsStr::new("owned")).unwrap();
        let root = run.path().parent().unwrap().to_owned();
        symlink(&target, run.path().join("link")).unwrap();
        run.cleanup().unwrap();
        assert!(!root.exists());
        assert_eq!(fs::read(sentinel).unwrap(), b"preserve");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_bases_and_ancestors_before_touching_the_target() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = TemporaryDirectory::for_test();
        let target = temp.path().join("target");
        let nested = target.join("nested");
        crate::system::platform::create_private_directory(&target).unwrap();
        crate::system::platform::create_private_directory(&nested).unwrap();
        let linked = temp.path().join("link");
        symlink(&target, &linked).unwrap();
        let name = OsStr::new("owned");
        assert!(ProfileDirectory::create(&linked, name).is_err());
        assert!(ProfileDirectory::create(&linked.join("nested"), name).is_err());
        fs::set_permissions(&target, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ProfileDirectory::create(&nested, name).is_err());
        assert!(!target.join(name).exists());
        assert!(fs::read_dir(nested).unwrap().next().is_none());
    }
}
