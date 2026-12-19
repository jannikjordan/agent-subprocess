use super::*;
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    sync::atomic::{AtomicU64, Ordering},
};

struct Staged<'a> {
    parent: &'a File,
    name: CString,
    file: File,
    owned: bool,
}

const STAGE_CLEANUP: Problem = Problem::new(
    VERIFY.0,
    VERIFY.1,
    Cow::Borrowed("The private workspace trust staging file could not be removed."),
    None,
);

impl<'a> Staged<'a> {
    fn new(parent: &'a File, mode: u32) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = CString::new(format!(
            ".agent-subprocess-trust-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
        .map_err(|_| VERIFY)?;
        // SAFETY: the parent handle and name are live, and a successful descriptor is ours.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(VERIFY);
        }
        Ok(Self {
            parent,
            name,
            // SAFETY: openat returned a new owned descriptor.
            file: unsafe { File::from_raw_fd(fd) },
            owned: true,
        })
    }

    fn names_staged_file(&self) -> io::Result<bool> {
        let open = self.file.metadata()?;
        let mut entry = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the live directory and name are valid and fstatat fills entry on success.
        if unsafe {
            libc::fstatat(
                self.parent.as_raw_fd(),
                self.name.as_ptr(),
                entry.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(error)
            };
        }
        // SAFETY: fstatat succeeded and initialized the output.
        let entry = unsafe { entry.assume_init() };
        // Darwin uses a signed device ID. Match MetadataExt's widening.
        #[cfg(target_os = "macos")]
        let device = entry.st_dev as u64;
        #[cfg(target_os = "linux")]
        let device = entry.st_dev;
        Ok((device, entry.st_ino) == (open.dev(), open.ino()))
    }

    fn remove(&mut self) -> io::Result<()> {
        while self.owned {
            if !self.names_staged_file()? {
                self.owned = false;
                break;
            }
            // SAFETY: the guarded parent and verified name are live.
            if unsafe { libc::unlinkat(self.parent.as_raw_fd(), self.name.as_ptr(), 0) } == 0 {
                self.owned = false;
                break;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::NotFound => self.owned = false,
                _ => return Err(error),
            }
        }
        Ok(())
    }
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

pub(super) fn commit(
    paths: &Paths,
    bytes: &[u8],
    begin: impl FnOnce() -> Result<()>,
) -> Result<()> {
    replace(
        paths,
        begin,
        |file| file.write_all(bytes),
        rename,
        File::sync_all,
    )
}

fn replace(
    paths: &Paths,
    begin: impl FnOnce() -> Result<()>,
    stage: impl FnOnce(&mut File) -> io::Result<()>,
    commit: impl FnOnce(&File, &CStr, &CStr, bool) -> io::Result<()>,
    sync: impl FnOnce(&File) -> io::Result<()>,
) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let parent = paths.open_parent()?;
    let target =
        CString::new(paths.store.file_name().ok_or(CONFIG)?.as_bytes()).map_err(|_| CONFIG)?;
    let original = paths.read_store()?;
    let mode = original.metadata.map(|(_, _, mode, _, _)| mode);
    let mut staged = Staged::new(&parent, mode.map_or(0o600, |mode| mode & 0o777))?;
    let outcome = (|| {
        stage(&mut staged.file).map_err(|_| VERIFY)?;
        if let Some(mode) = mode
            && let Err(error) = staged
                .file
                .set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))
            && !creation_mode_is_acceptable(&error)
        {
            return Err(VERIFY);
        }
        staged.file.sync_all().map_err(|_| VERIFY)?;
        begin()?;
        paths.recheck_selection()?;
        if !staged.names_staged_file().map_err(|_| VERIFY)? || paths.read_store()? != original {
            return Err(DRIFT);
        }
        commit(&parent, &staged.name, &target, original.id.is_some()).map_err(|_| VERIFY)?;
        staged.owned = false;
        sync(&parent).map_err(|_| DURABILITY)
    })();
    staged.remove().map_err(|_| STAGE_CLEANUP)?;
    outcome
}

fn creation_mode_is_acceptable(error: &io::Error) -> bool {
    // Claude Code 2.1.352 keeps the creation mode for these fchmod errors.
    error.raw_os_error().is_some_and(|code| {
        [
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::ENOSYS,
            libc::EINVAL,
            libc::EPERM,
        ]
        .contains(&code)
    })
}

fn rename(parent: &File, from: &CStr, to: &CStr, replace: bool) -> io::Result<()> {
    let fd = parent.as_raw_fd();
    // SAFETY: the live directory descriptor and terminated names stay valid.
    let status = unsafe {
        if replace {
            libc::renameat(fd, from.as_ptr(), fd, to.as_ptr())
        } else {
            // A writer outside our lock may have just created the initial store.
            #[cfg(target_os = "linux")]
            let status = libc::syscall(
                libc::SYS_renameat2,
                fd,
                from.as_ptr(),
                fd,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            ) as libc::c_int;
            #[cfg(target_os = "macos")]
            let status = libc::renameatx_np(fd, from.as_ptr(), fd, to.as_ptr(), libc::RENAME_EXCL);
            status
        }
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[test]
fn replacement_failures_keep_original_or_commit_with_matching_access() {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    let dir = TemporaryDirectory::for_test();
    let profile = dir.path().join("profile");
    let workspace = dir.path().join("workspace");
    fs::create_dir(&profile).unwrap();
    fs::create_dir(&workspace).unwrap();
    let paths = Paths::new(&workspace, dir.path(), profile.clone(), ".claude.json").unwrap();
    fs::write(&paths.store, b"{}").unwrap();
    fs::set_permissions(&paths.store, Permissions::from_mode(0o600)).unwrap();
    let failed = || io::Error::from(io::ErrorKind::PermissionDenied);
    for boundary in ["stage", "fence", "rename", "sync"] {
        let failure = replace(
            &paths,
            || {
                if boundary == "fence" {
                    Err(DRIFT)
                } else {
                    Ok(())
                }
            },
            |file| {
                file.write_all(b"{\"fixture\":true}")?;
                if boundary == "stage" {
                    Err(failed())
                } else {
                    Ok(())
                }
            },
            |parent, from, to, replace| {
                if boundary == "rename" {
                    Err(failed())
                } else {
                    rename(parent, from, to, replace)
                }
            },
            |_| Err(failed()),
        )
        .unwrap_err();
        let bytes = fs::read(&paths.store).unwrap();
        if boundary == "sync" {
            assert_eq!(failure.2, DURABILITY.2);
            assert_eq!(bytes, b"{\"fixture\":true}");
        } else {
            assert_eq!(bytes, b"{}");
        }
        assert_eq!(fs::metadata(&paths.store).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(&profile).unwrap().count(), 1);
    }
}

#[cfg(test)]
#[test]
fn substituted_stage_is_neither_committed_nor_unlinked() {
    use std::{fs, os::unix::fs::PermissionsExt};

    for fence_refuses in [false, true] {
        let dir = TemporaryDirectory::for_test();
        let profile = dir.path().join("profile");
        let workspace = dir.path().join("workspace");
        fs::create_dir(&profile).unwrap();
        fs::create_dir(&workspace).unwrap();
        let paths = Paths::new(&workspace, dir.path(), profile.clone(), ".claude.json").unwrap();
        fs::write(&paths.store, b"{}").unwrap();
        fs::set_permissions(&paths.store, fs::Permissions::from_mode(0o600)).unwrap();
        let moved = profile.join("moved");
        let mut substitution = None;
        let failure = replace(
            &paths,
            || {
                let name = fs::read_dir(&profile)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|path| path.extension().is_some_and(|ext| ext == "tmp"))
                    .unwrap();
                fs::rename(&name, &moved).unwrap();
                fs::write(&name, b"foreign").unwrap();
                substitution = Some(name);
                if fence_refuses { Err(DRIFT) } else { Ok(()) }
            },
            |file| file.write_all(b"staged"),
            |_, _, _, _| panic!("the substituted entry reached rename"),
            |_| panic!("the substituted entry reached sync"),
        )
        .unwrap_err();
        assert_eq!(failure.1, DRIFT.1);
        assert_eq!(fs::read(substitution.unwrap()).unwrap(), b"foreign");
        assert_eq!(fs::read(moved).unwrap(), b"staged");
        assert_eq!(fs::read(paths.store).unwrap(), b"{}");
    }
}

#[test]
fn create_store_does_not_overwrite_a_writer_after_the_fence() {
    use std::fs;
    let dir = TemporaryDirectory::for_test();
    let profile = dir.path().join("profile");
    let workspace = dir.path().join("workspace");
    fs::create_dir(&profile).unwrap();
    fs::create_dir(&workspace).unwrap();
    let paths = Paths::new(&workspace, dir.path(), profile.clone(), ".claude.json").unwrap();
    let error = replace(
        &paths,
        || Ok(()),
        |file| file.write_all(b"{}"),
        |parent, from, to, replace| {
            assert!(!replace);
            fs::write(&paths.store, b"{\"other_writer\":true}")?;
            rename(parent, from, to, replace)
        },
        |_| panic!("publication unexpectedly replaced the competing store"),
    )
    .unwrap_err();
    assert_eq!(error.1, VERIFY.1);
    assert_eq!(fs::read(&paths.store).unwrap(), b"{\"other_writer\":true}");
    assert_eq!(fs::read_dir(profile).unwrap().count(), 1);
}

#[test]
fn replacement_uses_the_writer_uid_and_preserves_a_foreign_owned_store_mode() {
    use std::fs;
    // SAFETY: geteuid reads the current effective UID.
    let writer = unsafe { libc::geteuid() };
    if writer != 0 {
        eprintln!("This fixture requires a test process that can assign another UID.");
        return;
    }
    let dir = TemporaryDirectory::for_test();
    let profile = dir.path().join("profile");
    let workspace = dir.path().join("workspace");
    fs::create_dir(&profile).unwrap();
    fs::create_dir(&workspace).unwrap();
    let paths = Paths::new(&workspace, dir.path(), profile, ".claude.json").unwrap();
    fs::write(&paths.store, b"{}").unwrap();
    let original = File::open(&paths.store).unwrap();
    // SAFETY: the live descriptor owns only a disposable test fixture.
    assert_eq!(
        unsafe { libc::fchown(original.as_raw_fd(), 65534, u32::MAX) },
        0
    );
    original
        .set_permissions(fs::Permissions::from_mode(0o7640))
        .unwrap();
    commit(&paths, b"{\"updated\":true}", || Ok(())).unwrap();
    let replacement = fs::metadata(&paths.store).unwrap();
    assert_eq!(original.metadata().unwrap().uid(), 65534);
    assert_eq!(replacement.uid(), writer);
    assert_eq!(replacement.mode() & 0o7777, 0o7640);
    assert_eq!(fs::read(&paths.store).unwrap(), b"{\"updated\":true}");
}

#[test]
fn unix_mode_restore_only_accepts_claudes_creation_mode_fallback_errors() {
    for code in [libc::ENOTSUP, libc::ENOSYS, libc::EINVAL, libc::EPERM] {
        assert!(creation_mode_is_acceptable(&io::Error::from_raw_os_error(
            code
        )));
    }
    for code in [libc::EACCES, libc::EIO] {
        assert!(!creation_mode_is_acceptable(&io::Error::from_raw_os_error(
            code
        )));
    }
}
