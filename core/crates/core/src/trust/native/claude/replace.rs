use super::*;
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
    sync::atomic::{AtomicU64, Ordering},
};

type Access = (u32, u32, u32);

fn access(file: &File) -> Result<Access> {
    let metadata = file.metadata().map_err(|_| UNQUALIFIED)?;
    let owner = crate::claims::Namespace::new().map_err(|_| UNQUALIFIED)?.0;
    let mode = metadata.mode() & 0o7777;
    if metadata.uid() != owner || mode != 0o600 {
        return Err(UNQUALIFIED);
    }
    qualify_metadata(file)?;
    Ok((metadata.uid(), metadata.gid(), mode))
}

fn qualify_metadata(file: &File) -> Result<()> {
    let fd = file.as_raw_fd();
    // Reject metadata whose access semantics cannot be preserved by replacing the file.
    #[cfg(target_os = "linux")]
    {
        let mut info = std::mem::MaybeUninit::<libc::statx>::zeroed();
        // SAFETY: the live descriptor and empty path address this file. statx fills info on success.
        if unsafe {
            libc::statx(
                fd,
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                libc::STATX_BASIC_STATS,
                info.as_mut_ptr(),
            )
        } != 0
        {
            return Err(UNQUALIFIED);
        }
        // SAFETY: statx succeeded and initialized the output.
        let info = unsafe { info.assume_init() };
        let protected = (libc::STATX_ATTR_APPEND | libc::STATX_ATTR_IMMUTABLE) as u64;
        if info.stx_attributes & protected != 0 || info.stx_attributes_mask & protected != protected
        {
            return Err(UNQUALIFIED);
        }
        // SAFETY: the live descriptor is used only to ask for the list length.
        if unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0) } != 0 {
            return Err(UNQUALIFIED);
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as _;
        if file.metadata().map_err(|_| UNQUALIFIED)?.st_flags() != 0 {
            return Err(UNQUALIFIED);
        }
        // Provenance records the creating process. It cannot grant access to this data file.
        let mut names = [0u8; c"com.apple.provenance".to_bytes_with_nul().len()];
        // SAFETY: the live descriptor and output buffer match the stated length.
        let count = unsafe { libc::flistxattr(fd, names.as_mut_ptr().cast(), names.len(), 0) };
        if count != 0
            && (count != names.len() as isize
                || names != *c"com.apple.provenance".to_bytes_with_nul())
        {
            return Err(UNQUALIFIED);
        }
        crate::claims::check_empty_acl(file).map_err(|_| UNQUALIFIED)?;
    }
    Ok(())
}

pub(super) fn store_access(paths: &Paths) -> Result<Access> {
    access(&open(&paths.store).map_err(|_| CONFIG)?)
}

struct Staged<'a> {
    parent: &'a File,
    name: CString,
    file: File,
    owned: bool,
}

impl Staged<'_> {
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
        |file| {
            file.write_all(bytes)?;
            file.sync_all()
        },
        rename,
        File::sync_all,
    )
}

fn replace(
    paths: &Paths,
    begin: impl FnOnce() -> Result<()>,
    stage: impl FnOnce(&mut File) -> io::Result<()>,
    commit: impl FnOnce(&File, &CStr, &CStr) -> io::Result<()>,
    sync: impl FnOnce(&File) -> io::Result<()>,
) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = CString::new(format!(
        ".agent-subprocess-trust-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
    .map_err(|_| VERIFY)?;
    let parent = paths.open_parent()?;
    qualify_metadata(&parent)?;
    let target =
        CString::new(paths.store.file_name().ok_or(CONFIG)?.as_bytes()).map_err(|_| CONFIG)?;
    let original_access = store_access(paths)?;
    // SAFETY: the parent handle and name are live, and a successful descriptor is ours.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(VERIFY);
    }
    let mut staged = Staged {
        parent: &parent,
        name,
        // SAFETY: openat returned a new owned descriptor.
        file: unsafe { File::from_raw_fd(fd) },
        owned: true,
    };
    let outcome = (|| {
        if access(&staged.file)? != original_access {
            return Err(UNQUALIFIED);
        }
        stage(&mut staged.file).map_err(|_| VERIFY)?;
        begin()?;
        if !staged.names_staged_file().map_err(|_| VERIFY)? {
            return Err(DRIFT);
        }
        commit(&parent, &staged.name, &target).map_err(|_| VERIFY)?;
        staged.owned = false;
        sync(&parent).map_err(|_| DURABILITY)
    })();
    staged.remove().map_err(|_| {
        Problem(
            VERIFY.0,
            VERIFY.1,
            "The private workspace trust staging file could not be removed.",
            None,
        )
    })?;
    outcome
}

fn rename(parent: &File, from: &CStr, to: &CStr) -> io::Result<()> {
    let fd = parent.as_raw_fd();
    // SAFETY: the parent directory and both names are live through renameat.
    if unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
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
    let original_access = store_access(&paths).unwrap();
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
            |parent, from, to| {
                if boundary == "rename" {
                    Err(failed())
                } else {
                    rename(parent, from, to)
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
        assert_eq!(store_access(&paths).unwrap(), original_access);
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
            |_, _, _| panic!("the substituted entry reached rename"),
            |_| panic!("the substituted entry reached sync"),
        )
        .unwrap_err();
        assert_eq!(failure.1, DRIFT.1);
        assert_eq!(fs::read(substitution.unwrap()).unwrap(), b"foreign");
        assert_eq!(fs::read(moved).unwrap(), b"staged");
        assert_eq!(fs::read(paths.store).unwrap(), b"{}");
    }
}
