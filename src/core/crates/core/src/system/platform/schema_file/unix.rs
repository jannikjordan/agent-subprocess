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

/// On Unix a held descriptor already pins the directory.
pub(super) fn open_pinned_root(path: &Path) -> io::Result<File> {
    open_root(path)
}

pub(super) fn open_pinned_child(parent: &File, name: &OsStr) -> io::Result<File> {
    open_child(parent, name, Kind::Directory)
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
    // See docs/reference/structured-output.md#linux-schema-file-storage for the OverlayFS analysis.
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

/// The filesystem of an entry of this account that no other account can write.
pub(super) fn verify_owned(
    namespace: &Namespace,
    file: &File,
    kind: Kind,
    private_group: bool,
) -> io::Result<u64> {
    let (filesystem, _) = identity(file, kind)?;
    let info = file.metadata()?;
    let group_writes = info.mode() & 0o020 != 0;
    #[cfg(target_os = "linux")]
    let tolerated = private_group && super::group::tolerates(file, info.gid());
    // Elsewhere the members of a group cannot be told from local files.
    #[cfg(not(target_os = "linux"))]
    let tolerated = private_group && false;
    if info.uid() != namespace.0 || info.mode() & 0o002 != 0 || group_writes && !tolerated {
        return Err(refused());
    }
    #[cfg(target_os = "macos")]
    crate::system::claims::check_schema_acl(file)?;
    Ok(filesystem)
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
    crate::system::claims::check_schema_acl(file)?;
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

pub(super) fn look_child(parent: &File, name: &OsStr) -> io::Result<libc::stat> {
    let name = CString::new(name.as_bytes())?;
    // SAFETY: the descriptor and terminated component are live, and the zeroed
    // buffer is written by fstatat.
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    if unsafe { libc::fstatat(parent.as_raw_fd(), name.as_ptr(), &mut info, flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

pub(super) fn open_read_file(parent: &File, name: &OsStr) -> io::Result<File> {
    open_child(parent, name, Kind::File)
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

pub(super) fn open_cleanup_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    open_at(parent, &name, libc::O_RDONLY | libc::O_DIRECTORY)
}

pub(super) fn remove_tree(parent: &File, name: &OsStr, root: &Node) -> io::Result<()> {
    remove_contents(&root.handle, root.id.0, 0)?;
    remove(parent, name, root, Kind::Directory)
}

struct DirectoryStream(*mut libc::DIR);

impl DirectoryStream {
    fn open(directory: &File) -> io::Result<Self> {
        use std::os::fd::IntoRawFd;

        let stream_file = open_at(directory, c".", libc::O_RDONLY | libc::O_DIRECTORY)?;
        // SAFETY: fdopendir takes ownership of the live fd only on success.
        let stream = unsafe { libc::fdopendir(stream_file.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _ = stream_file.into_raw_fd();
        Ok(Self(stream))
    }

    fn next(&mut self) -> io::Result<Option<&CStr>> {
        #[cfg(target_os = "linux")]
        use libc::__errno_location as errno;
        #[cfg(target_os = "macos")]
        use libc::__error as errno;

        // SAFETY: errno is thread-local and the stream is exclusively borrowed.
        unsafe {
            *errno() = 0;
            let entry = libc::readdir(self.0);
            if entry.is_null() {
                return if *errno() == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::last_os_error())
                };
            }
            // The borrowed entry is valid until the next read or stream close.
            Ok(Some(CStr::from_ptr((*entry).d_name.as_ptr())))
        }
    }
}

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: this stream is owned by self.
        unsafe { libc::closedir(self.0) };
    }
}

fn remove_contents(directory: &File, device: u64, depth: usize) -> io::Result<()> {
    if depth >= 128 {
        return Err(refused());
    }
    let mut stream = DirectoryStream::open(directory)?;
    while let Some(name) = stream.next()? {
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the live directory fd, terminated name and output buffer are valid.
        if unsafe {
            libc::fstatat(
                directory.as_raw_fd(),
                name.as_ptr(),
                metadata.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful fstatat initialized the buffer.
        let metadata = unsafe { metadata.assume_init() };
        if metadata.st_mode & libc::S_IFMT == libc::S_IFDIR {
            let child = Node::bind(
                open_at(directory, name, libc::O_RDONLY | libc::O_DIRECTORY)?,
                Kind::Directory,
            )?;
            #[cfg(target_os = "macos")]
            let entry_device = metadata.st_dev as u64;
            #[cfg(target_os = "linux")]
            let entry_device = metadata.st_dev;
            if child.id != (entry_device, metadata.st_ino) || child.id.0 != device {
                return Err(refused());
            }
            remove_contents(&child.handle, device, depth + 1)?;
            remove(
                directory,
                OsStr::from_bytes(name.to_bytes()),
                &child,
                Kind::Directory,
            )?;
        // SAFETY: the live directory fd and terminated name are valid. A leaf
        // symlink is unlinked as an entry, and unlinkat without flags refuses directories.
        } else if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
