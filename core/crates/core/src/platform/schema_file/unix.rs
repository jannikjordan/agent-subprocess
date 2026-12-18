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
    let info = filesystem(file)?;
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

fn filesystem(file: &File) -> io::Result<libc::statfs> {
    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: the live descriptor and output buffer are valid.
    if unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful fstatfs initialized the buffer.
    Ok(unsafe { info.assume_init() })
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
    unlink(parent, &name, flags)
}

fn unlink(parent: &File, name: &CStr, flags: i32) -> io::Result<()> {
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
    remove_contents(&root.handle, mount_id(parent)?, 0, &mount_id)?;
    remove_empty_profile_directory(parent, name, root)
}

pub(super) fn remove_empty_profile_directory(
    parent: &File,
    name: &OsStr,
    root: &Node,
) -> io::Result<()> {
    let name = CString::new(name.as_bytes())?;
    let tombstone = super::profile_directory::random_name("agent-subprocess-claude-cleanup");
    let tombstone = CString::new(tombstone.as_bytes())?;
    remove_tombstone(parent, &name, root, &tombstone, || {})
}

fn remove_tombstone(
    parent: &File,
    name: &CStr,
    expected: &Node,
    tombstone: &CStr,
    before_rename: impl FnOnce(),
) -> io::Result<()> {
    let mount = mount_id(parent)?;
    let check = |entry| {
        let opened = Node::bind(open_at(parent, entry, SEARCH_DIRECTORY)?, Kind::Directory)?;
        expected.require(&opened, Kind::Directory)?;
        if mount_id(&opened.handle)? != mount {
            return Err(refused());
        }
        Ok(())
    };
    check(name)?;
    before_rename();
    rename_exclusive(parent, name, tombstone)?;
    // The source may have been swapped just before rename. Preserve an
    // unexpected entry at the tombstone and report the incomplete cleanup.
    check(tombstone)?;
    unlink(parent, tombstone, libc::AT_REMOVEDIR)
}

fn rename_exclusive(parent: &File, name: &CStr, tombstone: &CStr) -> io::Result<()> {
    let fd = parent.as_raw_fd();
    // SAFETY: both names are terminated and the parent descriptor stays live.
    let status = unsafe {
        #[cfg(target_os = "linux")]
        {
            libc::syscall(
                libc::SYS_renameat2,
                fd,
                name.as_ptr(),
                fd,
                tombstone.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        }
        #[cfg(target_os = "macos")]
        {
            libc::renameatx_np(fd, name.as_ptr(), fd, tombstone.as_ptr(), libc::RENAME_EXCL)
        }
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
type MountId = (u64, u64);
#[cfg(target_os = "macos")]
type MountId = (u64, [i32; 2]);

#[cfg(target_os = "linux")]
fn mount_id(file: &File) -> io::Result<MountId> {
    let mut info = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: AT_EMPTY_PATH queries the live fd and the output buffer is valid.
    if unsafe {
        libc::syscall(
            libc::SYS_statx,
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_BASIC_STATS | libc::STATX_MNT_ID,
            info.as_mut_ptr(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the buffer was zero-initialized and statx succeeded.
    let info = unsafe { info.assume_init() };
    (info.stx_mask & libc::STATX_MNT_ID != 0)
        .then_some((
            libc::makedev(info.stx_dev_major, info.stx_dev_minor),
            info.stx_mnt_id,
        ))
        .ok_or_else(refused)
}

#[cfg(target_os = "macos")]
fn mount_id(file: &File) -> io::Result<MountId> {
    let fsid = filesystem(file)?.f_fsid;
    // SAFETY: Darwin's fsid_t is a C struct containing two initialized i32s.
    let fsid = unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(fsid) };
    Ok((file.metadata()?.dev(), fsid))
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

fn remove_contents(
    directory: &File,
    mount: MountId,
    depth: usize,
    identify_mount: &impl Fn(&File) -> io::Result<MountId>,
) -> io::Result<()> {
    if depth >= 128 || identify_mount(directory)? != mount {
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
            if child.id != (entry_device, metadata.st_ino) {
                return Err(refused());
            }
            remove_contents(&child.handle, mount, depth + 1, identify_mount)?;
            remove_empty_profile_directory(directory, OsStr::from_bytes(name.to_bytes()), &child)?;
        // SAFETY: the live directory fd and terminated name are valid. A leaf
        // symlink is unlinked as an entry, and unlinkat without flags refuses directories.
        } else if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::TemporaryDirectory;
    use std::fs;

    #[test]
    fn a_swap_at_the_rename_preserves_both_directories_and_reports_residue() {
        let temp = TemporaryDirectory::for_test();
        let dir = temp.path();
        let original = dir.join("profile");
        let moved = dir.join("moved");
        let renamed = dir.join("tombstone");
        fs::create_dir(&original).unwrap();
        let parent = File::open(dir).unwrap();
        let expected = Node::bind(File::open(&original).unwrap(), Kind::Directory).unwrap();
        let mut substitute = None;
        let outcome = remove_tombstone(&parent, c"profile", &expected, c"tombstone", || {
            fs::rename(&original, &moved).unwrap();
            fs::create_dir(&original).unwrap();
            substitute = Some(identity(&File::open(&original).unwrap(), Kind::Directory).unwrap());
        });
        assert!(outcome.is_err());
        assert_eq!(
            identity(&File::open(moved).unwrap(), Kind::Directory).unwrap(),
            expected.id
        );
        assert_eq!(
            identity(&File::open(renamed).unwrap(), Kind::Directory).unwrap(),
            substitute.unwrap(),
        );
    }

    #[test]
    fn an_occupied_tombstone_is_never_replaced() {
        let temp = TemporaryDirectory::for_test();
        let dir = temp.path();
        fs::create_dir(dir.join("profile")).unwrap();
        fs::create_dir(dir.join("tombstone")).unwrap();
        let parent = File::open(dir).unwrap();
        let expected =
            Node::bind(File::open(dir.join("profile")).unwrap(), Kind::Directory).unwrap();
        let occupied = File::open(dir.join("tombstone")).unwrap();
        let outcome = remove_tombstone(&parent, c"profile", &expected, c"tombstone", || {});
        assert_eq!(outcome.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            identity(&File::open(dir.join("profile")).unwrap(), Kind::Directory).unwrap(),
            expected.id
        );
        assert_eq!(
            identity(&File::open(dir.join("tombstone")).unwrap(), Kind::Directory).unwrap(),
            identity(&occupied, Kind::Directory).unwrap(),
        );
    }

    #[test]
    fn cleanup_stops_before_enumerating_a_same_device_foreign_mount() {
        let temp = TemporaryDirectory::for_test();
        let dir = temp.path().join("profile");
        let nested = dir.join("mount");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&nested).unwrap();
        let sentinel = nested.join("sentinel");
        fs::write(&sentinel, b"preserve").unwrap();
        let root = File::open(&dir).unwrap();
        let expected_mount = mount_id(&root).unwrap();
        let mounted = identity(&File::open(nested).unwrap(), Kind::Directory).unwrap();
        assert_eq!(mounted.0, root.metadata().unwrap().dev());
        let identify_mount = |file: &File| {
            let mut observed = mount_id(file)?;
            if identity(file, Kind::Directory)? == mounted {
                #[cfg(target_os = "linux")]
                {
                    observed.1 ^= 1;
                }
                #[cfg(target_os = "macos")]
                {
                    observed.1[0] ^= 1;
                }
            }
            Ok(observed)
        };
        assert!(remove_contents(&root, expected_mount, 0, &identify_mount).is_err());
        assert_eq!(fs::read(sentinel).unwrap(), b"preserve");
    }
}
