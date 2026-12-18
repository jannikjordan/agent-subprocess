use crate::platform;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(crate) struct Namespace(pub(crate) u32);

impl Namespace {
    pub(super) fn account_paths() -> Option<(PathBuf, PathBuf)> {
        Self::home_paths(PathBuf::from(platform::account_home()?))
    }

    pub(super) fn home_paths(home: PathBuf) -> Option<(PathBuf, PathBuf)> {
        let state = if cfg!(target_os = "linux") {
            ""
        } else if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/state"
        };
        home.is_absolute().then(|| ("/".into(), home.join(state)))
    }

    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: getuid takes no arguments and returns the current real UID.
        Ok(Self(unsafe { libc::getuid() }))
    }

    pub(crate) fn create_directory(&self, path: &Path) -> io::Result<()> {
        platform::create_private_directory(path)
    }

    pub(crate) fn verify_directory(&self, path: &Path, private: bool) -> io::Result<()> {
        let info = fs::symlink_metadata(path)?;
        // On Linux the group mode bits include the POSIX ACL mask, which bounds
        // write access for named users and groups as well as the owning group.
        let mode = info.mode() & 0o777;
        let allowed = if private {
            info.uid() == self.0 && mode == 0o700
        } else {
            (info.uid() == self.0 || info.uid() == 0) && mode & 0o022 == 0
        };
        if !info.is_dir() || !allowed {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        #[cfg(target_os = "macos")]
        darwin_acl::check_path(path)?;
        Ok(())
    }

    pub(crate) fn open_file(&self, path: &Path) -> io::Result<File> {
        let file = Self::lock_options().create(true).mode(0o600).open(path)?;
        Self::verify_lock(&file)?;
        let info = file.metadata()?;
        if info.uid() != self.0 || info.mode() & 0o777 != 0o600 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        #[cfg(target_os = "macos")]
        darwin_acl::check_file(&file)?;
        Ok(file)
    }

    /// Open a trust lock relative to the already verified profile directory.
    pub(crate) fn open_workspace_lock(&self, parent: &File, name: &OsStr) -> io::Result<File> {
        let profile = parent.metadata()?;
        if !profile.is_dir() || Path::new(name).file_name() != Some(name) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let name = CString::new(name.as_bytes())?;
        let open = |flags| {
            // SAFETY: parent and the terminated component stay live during openat.
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | flags,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: openat returned a new, owned descriptor.
            Ok(unsafe { File::from_raw_fd(fd) })
        };
        let file = match open(libc::O_CREAT | libc::O_EXCL) {
            Ok(file) => {
                Self::initialize_workspace_lock(
                    &file,
                    profile.mode(),
                    profile.gid(),
                    |file, group| {
                        // SAFETY: this is the newly created lock, and uid -1 leaves its owner alone.
                        if unsafe { libc::fchown(file.as_raw_fd(), u32::MAX, group) } == 0 {
                            Ok(())
                        } else {
                            Err(io::Error::last_os_error())
                        }
                    },
                )?;
                file
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let file = open(0)?;
                self.tighten_workspace_lock(&file, profile.gid())?;
                return Ok(file);
            }
            Err(error) => return Err(error),
        };
        Self::verify_lock(&file)?;
        Ok(file)
    }

    fn tighten_workspace_lock(&self, file: &File, profile_group: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let info = Self::verify_lock(file)?;
        let mode = info.mode() & 0o7777;
        if info.gid() != profile_group && mode & 0o060 != 0 && (mode >> 3) & 0o6 != mode & 0o6 {
            if info.uid() != self.0 || info.nlink() != 1 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            // Older versions copied the profile's group bits after a denied chgrp.
            file.set_permissions(fs::Permissions::from_mode(mode & !0o060))?;
        }
        Ok(())
    }

    fn initialize_workspace_lock(
        file: &File,
        profile_mode: u32,
        profile_group: u32,
        set_group: impl FnOnce(&File, u32) -> io::Result<()>,
    ) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mut mode = profile_mode & 0o666;
        if (mode >> 3) & 0o6 != mode & 0o6
            && file.metadata()?.gid() != profile_group
            && let Err(error) = set_group(file, profile_group)
        {
            if error.kind() != io::ErrorKind::PermissionDenied {
                return Err(error);
            }
            // A named ACL may allow creation without allowing chgrp.
            // The profile's group bits must never authorize the creator's group.
            mode &= !0o060;
        }
        file.set_permissions(fs::Permissions::from_mode(mode))
    }

    fn lock_options() -> OpenOptions {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        options
    }

    fn verify_lock(file: &File) -> io::Result<fs::Metadata> {
        let info = file.metadata()?;
        if !info.is_file() || info.len() != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(info)
    }
}

#[cfg(target_os = "macos")]
pub(crate) mod darwin_acl {
    use std::ffi::{CString, c_char, c_int, c_void};
    use std::fs::File;
    use std::io;
    use std::os::unix::{ffi::OsStrExt, io::AsRawFd};
    use std::path::Path;
    use std::ptr::null_mut;

    // Darwin sys/acl.h. The libc crate does not expose these interfaces.
    const ACL_TYPE_EXTENDED: c_int = 0x100;
    const ACL_FIRST_ENTRY: c_int = 0;
    const ACL_NEXT_ENTRY: c_int = -1;
    const ACL_EXTENDED_DENY: c_int = 2;
    type Acl = *mut c_void;
    type Entry = *mut c_void;

    unsafe extern "C" {
        fn acl_get_link_np(path: *const c_char, kind: c_int) -> Acl;
        fn acl_get_fd_np(fd: c_int, kind: c_int) -> Acl;
        fn acl_valid(acl: Acl) -> c_int;
        fn acl_get_entry(acl: Acl, which: c_int, entry: *mut Entry) -> c_int;
        fn acl_get_tag_type(entry: Entry, tag: *mut c_int) -> c_int;
        fn acl_free(acl: Acl) -> c_int;
    }

    pub(super) fn check_path(path: &Path) -> io::Result<()> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: path is a NUL-terminated native path. The call does not follow its final link.
        check(unsafe { acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED) })
    }

    pub(crate) fn check_file(file: &File) -> io::Result<()> {
        // SAFETY: file owns the descriptor for this call.
        check(unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) })
    }

    fn check(acl: Acl) -> io::Result<()> {
        if acl.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::ENOENT) {
                Ok(())
            } else {
                Err(error)
            };
        }
        // SAFETY: the ACL was allocated by Darwin and stays live until acl_free.
        unsafe {
            let result = check_entries(acl);
            acl_free(acl);
            result
        }
    }

    unsafe fn check_entries(acl: Acl) -> io::Result<()> {
        // SAFETY: caller provides a live ACL. Check its validity before treating
        // Darwin's EINVAL from the iterator as the end of the entry list.
        unsafe {
            if acl_valid(acl) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut cursor = ACL_FIRST_ENTRY;
            let mut entry = null_mut();
            while acl_get_entry(acl, cursor, &mut entry) == 0 {
                let mut tag = 0;
                if acl_get_tag_type(entry, &mut tag) != 0 || tag != ACL_EXTENDED_DENY {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                cursor = ACL_NEXT_ENTRY;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINVAL) {
                return Err(error);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_group_change_drops_permissions_for_the_unrelated_group() {
        let directory = platform::TemporaryDirectory::new().unwrap();
        let security = Namespace::new().unwrap();
        let path = directory.path().join("trust.lock");
        let file = Namespace::lock_options()
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let created_group = file.metadata().unwrap().gid();
        let profile_group = created_group ^ 1;
        let mut attempted = false;
        Namespace::initialize_workspace_lock(&file, 0o770, profile_group, |_, group| {
            attempted = true;
            assert_eq!(group, profile_group);
            Err(io::Error::from_raw_os_error(libc::EPERM))
        })
        .unwrap();
        assert!(attempted);
        let reopened = security
            .open_workspace_lock(
                &File::open(directory.path()).unwrap(),
                OsStr::new("trust.lock"),
            )
            .unwrap()
            .metadata()
            .unwrap();
        assert_eq!(reopened.mode() & 0o777, 0o600);
        assert_eq!(reopened.gid(), created_group);
    }

    #[test]
    fn reopening_a_legacy_lock_removes_unrelated_group_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let directory = platform::TemporaryDirectory::new().unwrap();
        let security = Namespace::new().unwrap();
        let path = directory.path().join("trust.lock");
        let file = File::create(&path).unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o664))
            .unwrap();
        let info = file.metadata().unwrap();
        let profile_group = info.gid() ^ 1;
        let other = Namespace(info.uid() ^ 1);
        assert!(other.tighten_workspace_lock(&file, profile_group).is_err());
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o664);
        security
            .tighten_workspace_lock(&file, profile_group)
            .unwrap();
        let tightened = file.metadata().unwrap();
        assert_eq!(tightened.gid(), info.gid());
        assert_eq!(tightened.mode() & 0o777, 0o604);
    }

    #[test]
    fn workspace_lock_open_remains_bound_to_the_verified_profile() {
        use std::os::unix::fs::PermissionsExt;
        let temp = platform::TemporaryDirectory::for_test();
        let profile = temp.path().join("profile");
        fs::create_dir(&profile).unwrap();
        let name = OsStr::new("trust.lock");
        let original = File::create(profile.join(name)).unwrap();
        let parent = File::open(&profile).unwrap();

        fs::rename(&profile, temp.path().join("moved")).unwrap();
        fs::create_dir(&profile).unwrap();
        let substitute = File::create(profile.join(name)).unwrap();
        substitute
            .set_permissions(fs::Permissions::from_mode(0o660))
            .unwrap();

        let reopened = Namespace::new()
            .unwrap()
            .open_workspace_lock(&parent, name)
            .unwrap();
        assert_eq!(
            reopened.metadata().unwrap().ino(),
            original.metadata().unwrap().ino()
        );
        assert_ne!(
            reopened.metadata().unwrap().ino(),
            substitute.metadata().unwrap().ino()
        );
        assert_eq!(substitute.metadata().unwrap().mode() & 0o777, 0o660);
    }

    #[test]
    fn ownership_and_exact_modes_remain_required() {
        use std::os::unix::fs::PermissionsExt;
        let directory = platform::TemporaryDirectory::new().unwrap();
        let security = Namespace::new().unwrap();
        let other = Namespace(security.0.wrapping_add(1));
        let path = directory.path();
        assert!(other.verify_directory(path, true).is_err());
        if security.0 != 0 {
            assert!(other.verify_directory(path, false).is_err());
        }
        let file = path.join("claim.lock");
        security.open_file(&file).unwrap();
        assert!(other.open_file(&file).is_err());
        for mode in [0o750, 0o770, 0o775] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(security.verify_directory(path, true).is_err());
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        security.verify_directory(path, true).unwrap();
        // Root administration remains trusted for non-private ancestry.
        security.verify_directory(Path::new("/"), false).unwrap();
    }
}

#[test]
#[cfg_attr(not(target_os = "linux"), ignore = "requires Linux POSIX ACL xattrs")]
fn linux_acl_write_mask_is_refused() {
    #[cfg(target_os = "linux")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let directory = platform::TemporaryDirectory::new().unwrap();
        let security = Namespace::new().unwrap();
        let path = directory.path();
        // A named-user write grant is bounded by the ACL mask, not group_obj.
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, uid) in [
            (1u16, 7u16, u32::MAX),
            (2, 2, security.0.wrapping_add(1)),
            (4, 0, u32::MAX),
            (16, 2, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(uid.to_le_bytes());
        }
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: both C strings and the ACL buffer are live for the call.
        let status = unsafe {
            libc::setxattr(
                name.as_ptr(),
                c"system.posix_acl_access".as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        assert_eq!(status, 0, "{}", io::Error::last_os_error());
        assert_ne!(fs::metadata(path).unwrap().mode() & 0o020, 0);
        assert!(security.verify_directory(path, false).is_err());
        assert!(security.verify_directory(path, true).is_err());
    }
}
