use super::DirectoryAccess;
use crate::platform;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(crate) struct Namespace(u32);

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

    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: getuid takes no arguments and returns the current real UID.
        Ok(Self(unsafe { libc::getuid() }))
    }

    pub(crate) fn create_directory(&self, path: &Path) -> io::Result<()> {
        platform::create_private_directory(path)
    }

    pub(crate) fn verify_directory(&self, path: &Path, access: DirectoryAccess) -> io::Result<()> {
        let info = fs::symlink_metadata(path)?;
        // On Linux the group mode bits include the POSIX ACL mask, which bounds
        // write access for named users and groups as well as the owning group.
        let mode = info.mode() & 0o777;
        let private = |mask| info.uid() == self.0 && info.mode() & mask == 0o700;
        let ancestor = || (info.uid() == self.0 || info.uid() == 0) && mode & 0o022 == 0;
        // The sticky bit gives the directory owner and a child's owner control of
        // that entry. Both owners are checked before we traverse the child.
        #[cfg(test)]
        let sticky = || info.uid() == 0 && info.mode() & 0o1000 != 0;
        let allowed = match access {
            DirectoryAccess::Ancestor => ancestor(),
            DirectoryAccess::Private => private(0o777),
            #[cfg(test)]
            DirectoryAccess::Schema => private(0o7777),
            #[cfg(test)]
            DirectoryAccess::TemporaryAncestor => ancestor() || sticky(),
            #[cfg(test)]
            DirectoryAccess::TemporaryBase => private(0o7777) || sticky(),
        };
        if !info.is_dir() || !allowed {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        #[cfg(target_os = "macos")]
        darwin_acl::check_path(path)?;
        Ok(())
    }

    pub(super) fn open_file(&self, path: &Path) -> io::Result<File> {
        let file = no_follow()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        self.verify_file(&file, true)?;
        Ok(file)
    }

    fn verify_file(&self, file: &File, empty: bool) -> io::Result<()> {
        let info = file.metadata()?;
        let mode = if empty { 0o777 } else { 0o7777 };
        if !info.is_file()
            || info.uid() != self.0
            || info.mode() & mode != 0o600
            || (empty && info.len() != 0)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        #[cfg(target_os = "macos")]
        darwin_acl::check_file(file)?;
        Ok(())
    }
}

fn no_follow() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    options
}

#[cfg(test)]
impl Namespace {
    pub(crate) fn temporary_root(path: &Path) -> io::Result<&Path> {
        if path.is_absolute() {
            Ok(Path::new("/"))
        } else {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }

    pub(crate) fn create_schema_file(&self, path: &Path) -> io::Result<File> {
        no_follow().write(true).create_new(true).open(path)
    }

    pub(crate) fn reopen_schema_file(&self, path: &Path) -> io::Result<File> {
        no_follow().open(path)
    }

    pub(crate) fn verify_schema_file(&self, file: &File) -> io::Result<()> {
        self.verify_file(file, false)
    }
}

#[cfg(target_os = "macos")]
mod darwin_acl {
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

    pub(super) fn check_file(file: &File) -> io::Result<()> {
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
            let result = check_deny_entries(acl);
            acl_free(acl);
            result
        }
    }

    unsafe fn check_deny_entries(acl: Acl) -> io::Result<()> {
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
