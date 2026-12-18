//! Private Anthropic profile roots, leased until restricted process settlement.

use super::{Base, Namespace, os, refused};
use crate::claims::LockedFile;
use crate::failure::Failure;
use std::fs::{self, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const SLOTS: u32 = 64;

struct Pool {
    security: Namespace,
    base: Base,
    path: PathBuf,
}

impl Pool {
    fn open(candidate: &Path, create: bool) -> io::Result<Self> {
        let security = Namespace::new()?;
        let location = os::location(candidate)?;
        let nodes = Base::walk(&security, &location, os::verify_mount)?;
        #[cfg(unix)]
        let name = format!("agent-subprocess-claude-profiles-{}", security.0);
        #[cfg(windows)]
        let name = "agent-subprocess-claude-profiles";
        let path = location.root.join(&location.relative).join(name);
        if path.to_str().is_none() {
            return Err(refused());
        }
        let base = Base { location, nodes };
        base.verify(&security)?;
        if create {
            create_private(&security, &path)?;
        } else {
            security.verify_directory(&path, true)?;
        }
        Ok(Self {
            security,
            base,
            path,
        })
    }

    fn lease(&self, slot: u32, reserve: bool) -> io::Result<Option<LockedFile>> {
        self.base.verify(&self.security)?;
        self.security.verify_directory(&self.path, true)?;
        let lock_path = self.path.join(format!("{slot}.lock"));
        match fs::symlink_metadata(&lock_path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Every core creates the lease before its slot. A directory
                // without a lease file is outside the cleanup namespace.
                if !reserve {
                    return Ok(None);
                }
                match fs::symlink_metadata(self.slot(slot)) {
                    Ok(_) => return Ok(None),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
        let file = self.security.open_file(&lock_path)?;
        match LockedFile::try_lock(file) {
            Ok(lock) => Ok(Some(lock)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    fn slot(&self, slot: u32) -> PathBuf {
        self.path.join(slot.to_string())
    }

    fn remove_slot(&self, path: &Path) -> io::Result<()> {
        self.base.verify(&self.security)?;
        self.security.verify_directory(&self.path, true)?;
        match self.security.verify_directory(path, true) {
            Ok(()) => fs::remove_dir_all(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn sweep(&self) -> io::Result<()> {
        let mut failure = None;
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(slot) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
                continue;
            };
            if slot >= SLOTS || name != slot.to_string().as_str() {
                continue;
            }
            let cleanup = self.lease(slot, false).and_then(|lease| {
                if let Some(_lease) = lease {
                    self.remove_slot(&entry.path())?;
                }
                Ok(())
            });
            if let Err(error) = cleanup {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn reserve(self) -> io::Result<ProfileDirectory> {
        for slot in 0..SLOTS {
            let Some(lease) = self.lease(slot, true)? else {
                continue;
            };
            let slot_path = self.slot(slot);
            self.remove_slot(&slot_path)
                .inspect_err(|_| cleanup_diagnostic())?;
            create_private(&self.security, &slot_path)?;
            // A CLI orphaned by a core abort must never see a later run's root.
            let path = crate::platform::create_unique_directory("profiles", |name| {
                let path = slot_path.join(name);
                self.security.create_directory(&path)?;
                Ok(path)
            });
            let path = match path {
                Ok(path) => path,
                Err(error) => {
                    if self.remove_slot(&slot_path).is_err() {
                        cleanup_diagnostic();
                    }
                    return Err(error);
                }
            };
            if let Err(error) = self.security.verify_directory(&path, true) {
                if self.remove_slot(&slot_path).is_err() {
                    cleanup_diagnostic();
                }
                return Err(error);
            }
            return Ok(ProfileDirectory {
                pool: self,
                slot_path,
                path,
                _lease: lease,
            });
        }
        Err(io::ErrorKind::WouldBlock.into())
    }
}

fn create_private(security: &Namespace, path: &Path) -> io::Result<()> {
    match security.create_directory(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    security.verify_directory(path, true)
}

fn candidates() -> Vec<PathBuf> {
    // Release cores use stable locations so the next start can sweep even
    // when the app has changed its cwd or temporary environment.
    let mut bases = Vec::new();
    #[cfg(debug_assertions)]
    bases.extend(["TMPDIR", "TEMP", "TMP"].into_iter().filter_map(|name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }));
    #[cfg(unix)]
    bases.extend(["/tmp", "/var/tmp"].map(PathBuf::from));
    #[cfg(target_os = "linux")]
    bases.push("/dev/shm".into());
    #[cfg(windows)]
    bases.extend(
        crate::platform::account_known_folder(
            &windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData,
        )
        .map(|path| path.join("Temp")),
    );
    bases
}

pub(crate) struct ProfileDirectory {
    pool: Pool,
    slot_path: PathBuf,
    path: PathBuf,
    _lease: LockedFile,
}

impl ProfileDirectory {
    /// Reserve an empty profile root under a permission-checked temporary base.
    pub(crate) fn new() -> Result<Self, Failure> {
        candidates()
            .iter()
            .find_map(|path| Pool::open(path, true).and_then(Pool::reserve).ok())
            .ok_or_else(|| Failure::new(
                "core_error",
                "The core could not reserve an isolated Claude profile directory. Check temporary directory ownership, permissions and available space.",
            ))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Remove the run directory while its lease is still held.
    pub(crate) fn cleanup(self) -> Result<(), Failure> {
        self.pool.remove_slot(&self.slot_path).map_err(|_| {
            cleanup_diagnostic();
            Failure::new(
                "core_error",
                "The core could not clean up an isolated Claude profile directory.",
            )
        })
    }
}

/// Remove directories whose core exited without completing cleanup.
pub(crate) fn sweep() {
    for base in candidates() {
        if let Ok(pool) = Pool::open(&base, false)
            && pool.sweep().is_err()
        {
            cleanup_diagnostic();
        }
    }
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
    use crate::platform::TemporaryDirectory;

    #[test]
    fn sweep_retains_live_leases_and_recovers_abandoned_directories() {
        let temp = TemporaryDirectory::for_test();
        let live = Pool::open(temp.path(), true).unwrap().reserve().unwrap();
        let aborted = Pool::open(temp.path(), true).unwrap().reserve().unwrap();
        let stale_path = aborted.path().to_owned();
        let unrelated = aborted.pool.slot(63);
        crate::platform::create_private_directory(&unrelated).unwrap();
        assert_ne!(live.path(), stale_path);
        fs::write(stale_path.join("synthetic-residue"), b"").unwrap();
        drop(aborted);

        Pool::open(temp.path(), false).unwrap().sweep().unwrap();
        assert!(!stale_path.exists());
        assert!(live.path().is_dir());
        assert!(unrelated.is_dir());
        let live_path = live.path().to_owned();
        live.cleanup().unwrap();
        assert!(!live_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_replaceable_ancestry_and_preserves_a_replaced_slot_alias() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = TemporaryDirectory::for_test();
        let parent = temp.path().join("public");
        let nested = parent.join("private");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777)).unwrap();
        crate::platform::create_private_directory(&nested).unwrap();
        assert!(Pool::open(&nested, true).is_err());

        let run = Pool::open(temp.path(), true).unwrap().reserve().unwrap();
        let slot = run.slot_path.clone();
        let other = temp.path().join("unrelated");
        fs::rename(&slot, &other).unwrap();
        symlink(&other, &slot).unwrap();
        assert!(run.cleanup().is_err());
        assert!(Pool::open(temp.path(), false).unwrap().sweep().is_err());
        assert!(other.is_dir());
        assert!(fs::symlink_metadata(slot).unwrap().is_symlink());
    }
}
