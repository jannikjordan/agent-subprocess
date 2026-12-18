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

#[cfg(test)]
type Access = (u32, u32, u32);

#[cfg(test)]
fn access(file: &File) -> Result<Access> {
    let metadata = file.metadata().map_err(|_| UNQUALIFIED)?;
    Ok((metadata.uid(), metadata.gid(), metadata.mode() & 0o7777))
}

#[cfg(test)]
fn store_access(paths: &Paths) -> Result<Access> {
    access(&open(&paths.store).map_err(|_| CONFIG)?)
}

pub(super) fn qualify(paths: &Paths) -> Result<()> {
    let source = open(&paths.store).map_err(|_| CONFIG)?;
    qualify_file(&source)?;
    #[cfg(target_os = "linux")]
    {
        let parent = paths.open_parent()?;
        let mut probe = Staged::new(&parent)?;
        let result = compare_labels(&source, &probe.file, selinux_label);
        probe.remove().map_err(|_| STAGE_CLEANUP)?;
        result?;
    }
    Ok(())
}

fn qualify_file(source: &File) -> Result<()> {
    let refuse = |message| Problem::new(UNQUALIFIED.0, UNQUALIFIED.1, Cow::Borrowed(message), None);
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as _;
        if source.metadata().map_err(|_| CONFIG)?.st_flags() != 0 {
            return Err(refuse(
                "The Claude store has BSD file flags that atomic replacement cannot preserve.",
            ));
        }
    }
    #[cfg(target_os = "linux")]
    {
        check_store_attributes(source).map_err(|_| {
            refuse(
                "The Claude store has extended metadata that atomic replacement cannot preserve.",
            )
        })?;
    }
    Ok(())
}

fn copy_access(source: &File, staged: &File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let original = source.metadata()?;
    let created = staged.metadata()?;
    if (created.uid(), created.gid()) != (original.uid(), original.gid()) {
        // An ordinary CLI writer may be unable to retain another account's ownership.
        // SAFETY: staged is our open temporary file.
        let status = unsafe { libc::fchown(staged.as_raw_fd(), original.uid(), original.gid()) };
        if status != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::PermissionDenied {
                return Err(error);
            }
        }
    }
    // A JSON store needs no set-id or sticky bits on its replacement.
    staged.set_permissions(std::fs::Permissions::from_mode(original.mode() & 0o777))?;
    copy_acl(source, staged)
}

#[cfg(target_os = "macos")]
fn copy_acl(source: &File, staged: &File) -> io::Result<()> {
    // SAFETY: both descriptors stay open and only extended metadata is copied.
    if unsafe {
        libc::fcopyfile(
            source.as_raw_fd(),
            staged.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn selinux_label(file: &File) -> io::Result<Option<Vec<u8>>> {
    let mut label = vec![0; 65_536];
    // SAFETY: the descriptor is live and the buffer has the given capacity.
    let count = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            c"security.selinux".as_ptr(),
            label.as_mut_ptr().cast(),
            label.len(),
        )
    };
    if count >= 0 {
        label.truncate(count as usize);
        return Ok(Some(label));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOTSUP) => Ok(None),
        Some(libc::ENODATA) if !check_store_attributes(file)? => Ok(None),
        _ => Err(error),
    }
}

#[cfg(any(target_os = "linux", test))]
fn compare_labels(
    source: &File,
    staged: &File,
    read: impl Fn(&File) -> io::Result<Option<Vec<u8>>>,
) -> Result<()> {
    let refuse = |message| Problem::new(UNQUALIFIED.0, UNQUALIFIED.1, Cow::Borrowed(message), None);
    let unreadable =
        |_| refuse("Could not compare the Claude store and replacement security.selinux labels.");
    if read(source).map_err(unreadable)? != read(staged).map_err(unreadable)? {
        return Err(refuse(
            "The Claude store and its replacement have different security.selinux labels.",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_store_attributes(source: &File) -> io::Result<bool> {
    let acl = c"system.posix_acl_access".to_bytes();
    let label = c"security.selinux".to_bytes();
    let mut names = [0; c"system.posix_acl_access".to_bytes_with_nul().len()
        + c"security.selinux".to_bytes_with_nul().len()];
    // SAFETY: the live descriptor and writable buffer have the stated capacity.
    let count =
        unsafe { libc::flistxattr(source.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut names = names[..count as usize].split(|byte| *byte == 0);
    if names
        .clone()
        .all(|name| name.is_empty() || name == acl || name == label)
    {
        Ok(names.any(|name| name == label))
    } else {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(target_os = "linux")]
fn copy_acl(source: &File, staged: &File) -> io::Result<()> {
    let name = c"system.posix_acl_access".as_ptr();
    // Linux xattr values are bounded to 64 KiB.
    let mut value = vec![0u8; 65_536];
    // SAFETY: the descriptors and xattr name are live, and the buffer is writable.
    let size = unsafe {
        libc::fgetxattr(
            source.as_raw_fd(),
            name,
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    let status = if size >= 0 {
        // SAFETY: fgetxattr initialized size bytes of value.
        unsafe {
            libc::fsetxattr(
                staged.as_raw_fd(),
                name,
                value.as_ptr().cast(),
                size as usize,
                0,
            )
        }
    } else {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOTSUP) {
            return Ok(());
        }
        if error.raw_os_error() != Some(libc::ENODATA) {
            return Err(error);
        }
        // SAFETY: remove any default ACL inherited from the profile.
        let status = unsafe { libc::fremovexattr(staged.as_raw_fd(), name) };
        if status != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ENODATA) {
            return Ok(());
        }
        status
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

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
    fn new(parent: &'a File) -> Result<Self> {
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
                0o600,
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
    let parent = paths.open_parent()?;
    let target =
        CString::new(paths.store.file_name().ok_or(CONFIG)?.as_bytes()).map_err(|_| CONFIG)?;
    let source = open(&paths.store).map_err(|_| CONFIG)?;
    qualify_file(&source)?;
    let mut staged = Staged::new(&parent)?;
    let outcome = (|| {
        copy_access(&source, &staged.file).map_err(|_| Problem::new(
            VERIFY.0,
            VERIFY.1,
            Cow::Borrowed("Could not copy the Claude trust store's access settings to its replacement file."),
            None,
        ))?;
        #[cfg(target_os = "linux")]
        compare_labels(&source, &staged.file, selinux_label)?;
        stage(&mut staged.file).map_err(|_| VERIFY)?;
        begin()?;
        if !staged.names_staged_file().map_err(|_| VERIFY)? {
            return Err(DRIFT);
        }
        commit(&parent, &staged.name, &target).map_err(|_| VERIFY)?;
        staged.owned = false;
        sync(&parent).map_err(|_| DURABILITY)
    })();
    staged.remove().map_err(|_| STAGE_CLEANUP)?;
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

#[cfg(test)]
#[test]
fn selinux_comparison_accepts_matching_inherited_labels_only() {
    let dir = TemporaryDirectory::for_test();
    let source = File::create(dir.path().join("store")).unwrap();
    let staged = File::create(dir.path().join("replacement")).unwrap();
    let standard = Some(b"unconfined_u:object_r:user_home_t:s0\0".to_vec());
    let custom = Some(b"unconfined_u:object_r:var_t:s0\0".to_vec());
    for (original, inherited, accepted) in [
        (standard.clone(), standard.clone(), true),
        (standard.clone(), custom, false),
        (standard.clone(), None, false),
        (None, standard, false),
        (None, None, true),
    ] {
        let result = compare_labels(&source, &staged, |file| {
            Ok(if file.as_raw_fd() == source.as_raw_fd() {
                original.clone()
            } else {
                inherited.clone()
            })
        });
        assert_eq!(result.is_ok(), accepted);
        if let Err(problem) = result {
            assert!(problem.2.contains("different security.selinux labels"));
        }
    }
}
