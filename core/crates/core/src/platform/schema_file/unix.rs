use super::{Access, Kind, Location, Namespace, Node, refused};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::Path;

pub(super) type Id = (u64, u64);

#[cfg(target_os = "linux")]
const SEARCH_DIRECTORY: i32 = libc::O_DIRECTORY | libc::O_PATH;
#[cfg(target_os = "macos")]
const SEARCH_DIRECTORY: i32 = libc::O_SEARCH;

pub(super) fn location(path: &Path) -> io::Result<Location> {
    // Resolve the standard Darwin /var alias before walking from the root.
    let actual = super::super::resolve(path)?;
    Ok(Location {
        root: "/".into(),
        relative: actual.strip_prefix("/").map_err(|_| refused())?.to_owned(),
        profile_drive: false,
    })
}

pub(super) fn open_root(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(SEARCH_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

pub(super) fn open_workspace(path: &Path) -> io::Result<File> {
    open_root(&super::super::resolve(path)?)
}

pub(super) fn verify_mount(file: &File, _access: Access) -> io::Result<()> {
    // SAFETY: the live descriptor and initialized out buffer are valid.
    let mut info: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut info) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(target_os = "linux")]
    return verify_linux_filesystem(info.f_type, _access);
    #[cfg(target_os = "macos")]
    let supported = info.f_flags & libc::MNT_LOCAL as u32 != 0
        && info.f_flags & libc::MNT_IGNORE_OWNERSHIP as u32 == 0
        // SAFETY: fstatfs supplies the filesystem name as a terminated string.
        && matches!(unsafe { CStr::from_ptr(info.f_fstypename.as_ptr()) }.to_bytes(), b"apfs" | b"hfs");
    #[cfg(target_os = "macos")]
    supported.then_some(()).ok_or_else(refused)
}

#[cfg(target_os = "linux")]
pub(super) fn verify_linux_filesystem(magic: impl Into<i128>, access: Access) -> io::Result<()> {
    // Widen losslessly because the supported musl and glibc targets differ
    // in the signedness of statfs::f_type.
    let magic = magic.into();
    let supported = [
        i128::from(libc::EXT4_SUPER_MAGIC),
        i128::from(libc::BTRFS_SUPER_MAGIC),
        i128::from(libc::XFS_SUPER_MAGIC),
        i128::from(libc::TMPFS_MAGIC),
    ];
    verify_linux_storage(
        supported.contains(&magic),
        magic == i128::from(libc::OVERLAYFS_SUPER_MAGIC),
        access,
    )
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn verify_linux_storage(native: bool, overlay: bool, access: Access) -> io::Result<()> {
    // Ancestor DAC checks protect traversal. Storage additionally needs stable
    // device/inode identity for launch binding and identity-checked cleanup.
    // See docs/providers.md#linux-schema-file-storage for the OverlayFS analysis.
    if overlay && access != Access::Ancestor {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            super::OverlayStorageRefused,
        ));
    }
    (native || overlay && access == Access::Ancestor)
        .then_some(())
        .ok_or_else(refused)
}

pub(super) fn identity(file: &File, kind: Kind) -> io::Result<Id> {
    let info = file.metadata()?;
    match kind {
        Kind::Directory if info.is_dir() => Ok((info.dev(), info.ino())),
        Kind::File if info.is_file() && info.nlink() == 1 => Ok((info.dev(), info.ino())),
        _ => Err(refused()),
    }
}

pub(super) fn verify(
    namespace: &Namespace,
    file: &File,
    kind: Kind,
    access: Access,
    _profile_container: bool,
) -> io::Result<()> {
    let info = file.metadata()?;
    verify_permissions(namespace.0, info.uid(), info.mode() & 0o7777, kind, access)?;
    #[cfg(target_os = "macos")]
    crate::claims::check_schema_acl(file)?;
    Ok(())
}

pub(super) fn verify_permissions(
    user: u32,
    owner: u32,
    mode: u32,
    kind: Kind,
    access: Access,
) -> io::Result<()> {
    // The local Linux filesystems above expose the POSIX access ACL mask in
    // the group mode bits. In a sticky directory, the directory owner can
    // replace children, so that owner must also be trusted.
    let trusted = owner == 0 || owner == user;
    let sticky = trusted && mode & 0o1000 != 0;
    let private = owner == user && mode == 0o700;
    let allowed = match (kind, access) {
        (Kind::Directory, Access::Ancestor) => sticky || trusted && mode & 0o022 == 0,
        (Kind::Directory, Access::Base) => sticky || private,
        (Kind::Directory, Access::Private) => private,
        (Kind::File, _) => owner == user && mode == 0o600,
    };
    if !allowed {
        return Err(refused());
    }
    Ok(())
}

pub(super) fn open_child(parent: &File, name: &OsStr, kind: Kind) -> io::Result<File> {
    let flags = match kind {
        Kind::Directory => SEARCH_DIRECTORY,
        Kind::File => libc::O_RDONLY,
    };
    let name = CString::new(name.as_bytes())?;
    open_at(parent, &name, flags)
}

pub(super) fn create(
    _namespace: &Namespace,
    parent: &File,
    name: &OsStr,
    kind: Kind,
) -> io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    if kind == Kind::Directory {
        // The verified parent protects this exclusive entry between mkdir and open.
        // SAFETY: the descriptor and terminated component are live.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        open_at(parent, &name, libc::O_RDONLY | libc::O_DIRECTORY)
            .inspect_err(|_| super::cleanup_diagnostic())
    } else {
        open_at(parent, &name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
    }
}

fn open_at(parent: &File, name: &CStr, flags: i32) -> io::Result<File> {
    // SAFETY: the descriptor and terminated component are live. openat returns an owned fd.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

pub(super) fn remove(parent: &File, name: &OsStr, expected: &Node, kind: Kind) -> io::Result<()> {
    // POSIX unlinks a name. The verified parent excludes replacement by other
    // principals, and the retained descriptor prevents inode reuse during the check.
    expected.require(&Node::bind(open_child(parent, name, kind)?, kind)?, kind)?;
    let name = CString::new(name.as_bytes())?;
    let flags = if kind == Kind::Directory {
        libc::AT_REMOVEDIR
    } else {
        0
    };
    // SAFETY: the parent descriptor and terminated component are live.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
