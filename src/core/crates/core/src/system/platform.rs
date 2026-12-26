//! Host facts: the platform, the core's own environment and path resolution.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};

pub(crate) mod schema_file;

/// A platform the discovery rules know, named as in the reference package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Darwin,
    Linux,
    Win32,
}

impl Platform {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "darwin" => Some(Self::Darwin),
            "linux" => Some(Self::Linux),
            "win32" => Some(Self::Win32),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Darwin => "darwin",
            Self::Linux => "linux",
            Self::Win32 => "win32",
        }
    }
}

/// The host platform, or `None` where provider processes are unsupported.
pub fn current() -> Option<Platform> {
    if cfg!(target_os = "macos") {
        Some(Platform::Darwin)
    } else if cfg!(target_os = "linux") {
        Some(Platform::Linux)
    } else if cfg!(windows) {
        Some(Platform::Win32)
    } else {
        None
    }
}

/// The machine name used in provider package names.
pub fn machine() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// Environment variables as the OS passes them. Values stay native strings,
/// so a POSIX value that is not UTF-8 is kept, as Python's `os.environ`
/// keeps it.
pub type Environment = HashMap<OsString, OsString>;

/// The separator of PATH-style lists on this host.
pub const LIST_SEPARATOR: &str = if cfg!(windows) { ";" } else { ":" };

/// The core's own environment. Windows names are case-insensitive, so they
/// are upper-cased there.
pub fn environment() -> Environment {
    std::env::vars_os()
        .map(|(key, value)| {
            let key = if cfg!(windows) {
                key.to_ascii_uppercase()
            } else {
                key
            };
            (key, value)
        })
        .collect()
}

/// A native string rebuilt from a slice of another one's encoded bytes.
/// Private, so only the cuts below, all next to an ASCII byte, reach it.
fn from_encoded(bytes: &[u8]) -> &OsStr {
    // SAFETY: callers cut the bytes of a valid `OsStr` only next to an ASCII
    // byte, which keeps the encoding valid.
    unsafe { OsStr::from_encoded_bytes_unchecked(bytes) }
}

/// The entries of a list such as PATH, split at [`LIST_SEPARATOR`].
pub fn split_list(value: &OsStr) -> impl Iterator<Item = &OsStr> {
    let separator = LIST_SEPARATOR.as_bytes()[0];
    value
        .as_encoded_bytes()
        .split(move |&byte| byte == separator)
        .map(from_encoded)
}

/// `value` without the double quotes a Windows PATH entry may carry.
pub fn trim_quotes(value: &OsStr) -> &OsStr {
    let bytes = value.as_encoded_bytes();
    let start = bytes.iter().position(|&b| b != b'"').unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|&b| b != b'"')
        .map_or(start, |end| end + 1);
    from_encoded(&bytes[start..end])
}

/// A path as text for a reader, such as an executable in the inventory.
/// Bytes that are not Unicode become U+FFFD, so the text is for display
/// only; launches keep the native path.
pub fn display_path(path: &OsStr) -> String {
    path.to_string_lossy().into_owned()
}

/// Reads one environment variable.
type Lookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// The user's home directory as Python's `Path.home()` derives it.
pub fn home_directory() -> Option<PathBuf> {
    home_from(&|name| std::env::var_os(name))
}

fn home_from(var: Lookup) -> Option<PathBuf> {
    if cfg!(windows) {
        // An empty home is the current directory, as `Path("")` is.
        let home = windows_home_text(var)?;
        return Some(if home.is_empty() {
            ".".into()
        } else {
            home.into()
        });
    }
    let home = match var("HOME") {
        Some(home) => home,
        None => account_home()?,
    };
    // An empty home is the root, as in Python's `posixpath.expanduser`.
    Some(if home.is_empty() {
        "/".into()
    } else {
        home.into()
    })
}

/// The Windows home as Python's `ntpath.expanduser` writes it, before any
/// path handling. A set but empty variable counts, as it does there.
fn windows_home_text(var: Lookup) -> Option<OsString> {
    if let Some(profile) = var("USERPROFILE") {
        return Some(profile);
    }
    let path = var("HOMEPATH")?;
    let drive = var("HOMEDRIVE").unwrap_or_default();
    Some(PathBuf::from(drive).join(path).into_os_string())
}

/// The account's home directory from the user database.
#[cfg(unix)]
pub(crate) fn account_home() -> Option<OsString> {
    account_field(|account| account.pw_dir)
}

#[cfg(target_os = "macos")]
pub(crate) fn account_name() -> Option<OsString> {
    account_field(|account| account.pw_name)
}

#[cfg(target_os = "macos")]
pub(crate) fn account_shell() -> Option<OsString> {
    account_field(|account| account.pw_shell)
}

#[cfg(unix)]
fn account_field(field: impl Fn(&libc::passwd) -> *const libc::c_char) -> Option<OsString> {
    use std::os::unix::ffi::OsStrExt;
    let mut buffer: Vec<libc::c_char> = vec![0; 4096];
    loop {
        // SAFETY: an all-zero passwd is a valid value for the call to fill.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call and the length matches
        // the buffer, which holds the strings `entry` points to.
        let code = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                &mut entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut found,
            )
        };
        // A record above 1 MiB is not realistic; it cannot attest an account field.
        if code == libc::ERANGE && buffer.len() < 1 << 20 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if code != 0 || found.is_null() {
            return None;
        }
        let value = field(&entry);
        if value.is_null() {
            return None;
        }
        // SAFETY: passwd strings are NUL-terminated and the buffer is alive.
        let value = unsafe { std::ffi::CStr::from_ptr(value) };
        return Some(OsStr::from_bytes(value.to_bytes()).to_os_string());
    }
}

#[cfg(not(unix))]
fn account_home() -> Option<OsString> {
    None
}

/// Read a folder from the current Windows user profile.
#[cfg(windows)]
pub(crate) fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    known_folder_for_token(id, std::ptr::null_mut())
}

/// Read the known folder registered to the process account.
#[cfg(windows)]
pub(crate) fn account_known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY};

    // The null-token lookup can expand profile settings using the process environment.
    // https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shgetknownfolderpath
    let token = process_token(TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_DUPLICATE).ok()?;
    known_folder_for_token(id, token.as_raw_handle())
}

#[cfg(windows)]
fn known_folder_for_token(
    id: &windows_sys::core::GUID,
    token: windows_sys::Win32::Foundation::HANDLE,
) -> Option<PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath};

    let mut path = std::ptr::null_mut();
    // SAFETY: callers supply either a live token or null. The out pointer is valid.
    let status = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as u32, token, &mut path) };
    let directory = if status >= 0 && !path.is_null() {
        // SAFETY: success returned a NUL-terminated UTF-16 allocation.
        Some(PathBuf::from(unsafe { wide_string(path) }))
    } else {
        None
    };
    // SAFETY: the API requires freeing the returned allocation even on failure.
    unsafe { CoTaskMemFree(path.cast()) };
    directory
}

/// Open the process account's token with the requested access.
#[cfg(windows)]
pub(crate) fn process_token(
    access: windows_sys::Win32::Security::TOKEN_ACCESS_MASK,
) -> io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    // SAFETY: the out pointer is valid and success returns an owned token.
    if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

/// Copy a live NUL-terminated Windows string.
#[cfg(windows)]
pub(crate) unsafe fn wide_string(path: *const u16) -> OsString {
    use std::os::windows::ffi::OsStringExt;
    // SAFETY: the caller guarantees the allocation extends through the NUL.
    unsafe {
        let mut end = path;
        while *end != 0 {
            end = end.add(1);
        }
        OsString::from_wide(std::slice::from_raw_parts(
            path,
            end.offset_from(path) as usize,
        ))
    }
}

/// Where temporary directories may go, in the order Python's `tempfile`
/// tries them: TMPDIR, TEMP and TMP, the platform defaults, then the
/// current directory.
fn temp_bases() -> Vec<PathBuf> {
    temp_bases_from(&|name| std::env::var_os(name), std::env::current_dir().ok())
}

fn temp_bases_from(var: Lookup, cwd: Option<PathBuf>) -> Vec<PathBuf> {
    raw_temp_bases_from(var, cwd)
        .iter()
        .filter_map(|base| absolute_normalized(base).ok())
        .collect()
}

fn raw_temp_bases_from(var: Lookup, cwd: Option<PathBuf>) -> Vec<PathBuf> {
    let set = |name| var(name).filter(|value| !value.is_empty());
    let mut bases: Vec<PathBuf> = ["TMPDIR", "TEMP", "TMP"]
        .into_iter()
        .filter_map(set)
        .map(PathBuf::from)
        .collect();
    if cfg!(windows) {
        // Python expands `~\AppData\Local\Temp` as text, so an empty or
        // drive-only home keeps the root, and no home keeps the `~`.
        let mut local = windows_home_text(var).unwrap_or_else(|| "~".into());
        local.push(r"\AppData\Local\Temp");
        bases.push(local.into());
        bases.extend(set("SYSTEMROOT").map(|root| PathBuf::from(root).join("Temp")));
        bases.extend([r"c:\temp", r"c:\tmp", r"\temp", r"\tmp"].map(PathBuf::from));
    } else {
        bases.extend(["/tmp", "/var/tmp", "/usr/tmp"].map(PathBuf::from));
    }
    bases.push(cwd.unwrap_or_else(|| ".".into()));
    bases
}

/// An absolute path with `.` and `..` removed lexically, as Python's
/// `os.path.abspath` makes it.
fn absolute_normalized(path: &Path) -> io::Result<PathBuf> {
    let mut normal = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            Component::CurDir => {}
            // `pop` keeps a root, as `..` at the root stays there.
            Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    Ok(normal)
}

/// A name no other probe of this process uses at the same time.
/// 128 random bits as hex, for names that must not be guessed or reused.
pub(crate) fn random_hex() -> String {
    use std::hash::{BuildHasher, RandomState};
    let part = |value: u8| RandomState::new().hash_one(value);
    format!("{:016x}{:016x}", part(0), part(1))
}

/// Rename inside `parent`, or between absolute paths without one. Without
/// `replace`, an existing target fails the call.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename_at(
    parent: Option<&std::fs::File>,
    from: &std::ffi::CStr,
    to: &std::ffi::CStr,
    replace: bool,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    // SAFETY: the live directory descriptor and terminated names stay valid.
    let status = unsafe {
        if replace {
            libc::renameat(fd, from.as_ptr(), fd, to.as_ptr())
        } else {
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

/// Move a directory to a new name in one step, never replacing anything.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    rename_new_with(from, to, |from, to| rename_at(None, from, to, false))
}

/// A file system without the no-replace call falls back to a plain rename. That
/// one can only replace an empty directory, so no data can be lost.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_new_with(
    from: &Path,
    to: &Path,
    exclusive: impl FnOnce(&std::ffi::CStr, &std::ffi::CStr) -> io::Result<()>,
) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other);
    match exclusive(&name(from)?, &name(to)?) {
        Err(error) if error.raw_os_error().is_some_and(|code| {
            [libc::ENOSYS, libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code)
        }) => std::fs::rename(from, to),
        outcome => outcome,
    }
}

/// Move a directory to a new name in one step, never replacing anything.
#[cfg(windows)]
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let (from, to) = (wide_path(from), wide_path(to));
    // SAFETY: both paths are NUL-terminated and live for the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn unique_name(prefix: &str, attempt: u32) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    format!("{prefix}-{}-{nanos:x}-{attempt}", std::process::id())
}

/// Whether a file can be created in `base`: the test Python's `tempfile`
/// applies before it uses a directory.
fn holds_files(base: &Path) -> bool {
    use std::io::Write;
    for attempt in 0u32..100 {
        let path = base.join(unique_name("provider-cli-probe", attempt));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&path) {
            Ok(mut file) => {
                let written = file.write_all(b"blat").is_ok();
                drop(file);
                return std::fs::remove_file(&path).is_ok() && written;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return false,
        }
    }
    false
}

/// Create a directory only the current user can use: mode 0700 on POSIX,
/// and on Windows the protected ACL Python 3.13's `os.mkdir(path, 0o700)`
/// sets, instead of the parent's inherited one.
#[cfg(unix)]
#[doc(hidden)]
pub fn create_private_directory(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

/// Create a directory with the core's protected private ACL.
#[cfg(windows)]
#[doc(hidden)]
pub fn create_private_directory(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    let descriptor =
        SecurityDescriptor::new("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)")?;
    let path = wide_path(path);
    // SAFETY: the path and security attributes remain alive through this call.
    if unsafe { CreateDirectoryW(path.as_ptr(), &descriptor.attributes()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) struct SecurityDescriptor(windows_sys::Win32::Security::PSECURITY_DESCRIPTOR);

#[cfg(windows)]
impl SecurityDescriptor {
    pub(crate) fn new(sddl: &str) -> io::Result<Self> {
        use windows_sys::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: the string is NUL-terminated and the out pointer is valid.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }

    pub(crate) fn attributes(&self) -> windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

#[cfg(windows)]
impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from the conversion above.
        unsafe { windows_sys::Win32::Foundation::LocalFree(self.0) };
    }
}

#[cfg(windows)]
pub(crate) fn wide_path(path: &Path) -> Vec<u16> {
    extended_length(path).into_iter().chain([0]).collect()
}

/// An absolute path in the extended-length form, so a direct Win32 call
/// accepts it beyond 260 units, as the standard library's own calls do.
#[cfg(windows)]
fn extended_length(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let wide = path.as_os_str().encode_wide();
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) => r"\\?\".encode_utf16().chain(wide).collect(),
            // `\\server\share` becomes `\\?\UNC\server\share`.
            Prefix::UNC(..) => r"\\?\UNC".encode_utf16().chain(wide.skip(1)).collect(),
            _ => wide.collect(),
        },
        _ => wide.collect(),
    }
}

/// A directory's file-system identity, without following a final link.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Identity(pub(crate) u64, pub(crate) u64);

impl Identity {
    #[cfg(unix)]
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            return Err(io::Error::other("not a directory"));
        }
        Ok(Self(metadata.dev(), metadata.ino()))
    }

    #[cfg(windows)]
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
        };
        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        // SAFETY: zero is a valid value for the plain struct the call fills.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open and the out pointer is valid.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let attributes = info.dwFileAttributes;
        if attributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(io::Error::other("not a directory"));
        }
        let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
        Ok(Self(u64::from(info.dwVolumeSerialNumber), index))
    }
}

struct DirectoryBinding<I> {
    path: PathBuf,
    identity: I,
}

impl<I: PartialEq> DirectoryBinding<I> {
    fn matches(&self, identity: &I) -> bool {
        &self.identity == identity
    }
}

/// A private, uniquely named directory for probes. It is bound to the
/// directory it created: whatever replaces that path is never used or
/// removed. Like Python's `mkdtemp`, it trusts the parent: a principal that
/// can replace entries there can still swap the directory between the
/// identity checks.
pub struct TemporaryDirectory(DirectoryBinding<Identity>);

fn create_unique_directory<T>(
    prefix: &str,
    mut attempt: impl FnMut(&str) -> io::Result<T>,
) -> io::Result<T> {
    for index in 0..100 {
        match attempt(&unique_name(prefix, index)) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            result => return result,
        }
    }
    Err(io::Error::other("no unique probe directory"))
}

#[cfg(test)]
#[path = "../../tests/common/workspace.rs"]
mod test_workspace;

impl TemporaryDirectory {
    /// A test workspace with confined discovery and no host config ancestors.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self::new_in(test_workspace::bases(), true).expect("configuration-free test workspace")
    }

    /// Create one in the first usable temporary base.
    pub fn new() -> io::Result<Self> {
        Self::new_in(temp_bases(), false)
    }

    /// Like `new`, but skip a directory whose path is not Unicode. Codex
    /// settings name the directory in text and must not point elsewhere.
    pub fn new_unicode() -> io::Result<Self> {
        Self::new_in(temp_bases(), true)
    }

    /// Create a private directory under a base the caller chose.
    #[cfg(windows)]
    pub(crate) fn new_within(base: PathBuf) -> io::Result<Self> {
        Self::new_in([base], false)
    }

    /// Create a private directory under a parent the caller has verified.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn under_trusted_parent(parent: &Path) -> io::Result<Self> {
        Self::create_in(parent, true, resolve)
    }

    /// Like Python's `tempfile`, skip bases that cannot hold files.
    fn new_in(bases: impl IntoIterator<Item = PathBuf>, unicode: bool) -> io::Result<Self> {
        bases
            .into_iter()
            .filter(|base| holds_files(base))
            .find_map(|base| Self::create_in(&base, unicode, resolve).ok())
            .ok_or_else(|| {
                // Python's tempfile raises FileNotFoundError here too.
                io::Error::new(io::ErrorKind::NotFound, "no usable temporary directory")
            })
    }

    fn create_in(
        base: &Path,
        unicode: bool,
        resolve: impl FnOnce(&Path) -> io::Result<PathBuf>,
    ) -> io::Result<Self> {
        let path = create_unique_directory("provider-cli-check", |name| {
            let path = base.join(name);
            create_private_directory(&path)?;
            Ok(path)
        })?;
        Self::bind(path, unicode, resolve)
    }

    /// Own the new directory by identity before anything else can fail,
    /// then resolve its path and confirm it still names that directory.
    fn bind(
        created: PathBuf,
        unicode: bool,
        resolve: impl FnOnce(&Path) -> io::Result<PathBuf>,
    ) -> io::Result<Self> {
        let identity = match Identity::of(&created) {
            Ok(identity) => identity,
            Err(error) => {
                // Only an empty directory can go, so nothing else is lost.
                let _ = std::fs::remove_dir(&created);
                return Err(error);
            }
        };
        let mut directory = Self(DirectoryBinding {
            path: created,
            identity,
        });
        let resolved = resolve(directory.path())?;
        if !directory.0.matches(&Identity::of(&resolved)?) {
            return Err(io::Error::other("the probe directory changed"));
        }
        if unicode && resolved.to_str().is_none() {
            return Err(io::Error::other("the probe directory is not Unicode"));
        }
        directory.0.path = resolved;
        Ok(directory)
    }

    /// The resolved directory. From `new_unicode`, its path is Unicode.
    pub fn path(&self) -> &Path {
        &self.0.path
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        if Identity::of(self.path()).is_ok_and(|identity| self.0.matches(&identity)) {
            let _ = std::fs::remove_dir_all(self.path());
        }
    }
}

/// Remove the `\\?\` prefix Windows adds to canonical paths when the plain
/// form means the same file, so paths compare and display normally.
pub fn simplify(path: PathBuf) -> PathBuf {
    let mut components = path.components();
    match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(drive) => {
                let rest = components.as_path();
                let plain = PathBuf::from(format!("{}:\\", drive as char)).join(rest);
                if plain.as_os_str().len() < 260 {
                    plain
                } else {
                    path
                }
            }
            Prefix::VerbatimUNC(server, share) => {
                let mut plain = PathBuf::from(r"\\");
                plain.push(server);
                plain.push(share);
                plain.push(components.as_path());
                plain
            }
            _ => path,
        },
        _ => path,
    }
}

/// Resolve every link and require that the path exists.
pub fn resolve(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path).map(simplify)
}

/// Resolve the longest existing ancestor and keep the missing remainder.
pub fn resolve_lenient(path: &Path) -> PathBuf {
    resolve_ancestor(path, resolve)
}

/// Like `resolve_lenient`, but in the form `canonicalize` writes, so two
/// results compare whatever their casing or length.
pub fn canonical_lenient(path: &Path) -> PathBuf {
    resolve_ancestor(path, |path| std::fs::canonicalize(path))
}

fn resolve_ancestor(path: &Path, resolve: impl Fn(&Path) -> io::Result<PathBuf>) -> PathBuf {
    let Ok(absolute) = std::path::absolute(path) else {
        return path.to_path_buf();
    };
    let mut existing = absolute.as_path();
    let mut missing = Vec::new();
    loop {
        if let Ok(resolved) = resolve(existing) {
            return missing
                .iter()
                .rev()
                .fold(resolved, |path, name| path.join(name));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                existing = parent;
            }
            _ => return absolute,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_new_name_is_never_taken_from_existing_content() {
        let base = TemporaryDirectory::for_test();
        let unsupported = |_: &std::ffi::CStr, _: &std::ffi::CStr| {
            Err(io::Error::from_raw_os_error(libc::ENOSYS))
        };
        for fallback in [false, true] {
            let from = base.path().join(format!("from-{fallback}"));
            let to = base.path().join(format!("to-{fallback}"));
            std::fs::create_dir(&from).unwrap();
            std::fs::create_dir(&to).unwrap();
            std::fs::write(to.join("kept"), "kept").unwrap();
            let moved = if fallback {
                rename_new_with(&from, &to, unsupported)
            } else {
                rename_new(&from, &to)
            };
            assert!(moved.is_err(), "{fallback}");
            assert!(from.exists(), "{fallback}");
            assert_eq!(std::fs::read(to.join("kept")).unwrap(), b"kept", "{fallback}");
        }
        // Without content the exclusive call still refuses an existing name.
        let (from, empty) = (base.path().join("from-false"), base.path().join("empty"));
        std::fs::create_dir(&empty).unwrap();
        assert!(rename_new(&from, &empty).is_err());
        rename_new_with(&from, &empty, unsupported).unwrap();
        assert!(!from.exists());
    }

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let pairs: Vec<(String, OsString)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).into()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    /// A fresh, resolved directory for one test, removed by the test.
    fn scratch(name: &str) -> PathBuf {
        let base = resolve(&std::env::temp_dir()).unwrap();
        let path = base.join(format!("platform-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn lists_split_and_trim() {
        let list = ["/a", "\"/b\"", "", ""].join(LIST_SEPARATOR);
        let parts: Vec<&OsStr> = split_list(OsStr::new(&list)).collect();
        assert_eq!(parts, ["/a", "\"/b\"", "", ""].map(OsStr::new));
        assert_eq!(trim_quotes(OsStr::new("\"/b\"")), "/b");
        assert_eq!(trim_quotes(OsStr::new("\"\"")), "");
        assert_eq!(trim_quotes(OsStr::new("\"caf\u{e9}\"")), "caf\u{e9}");
    }

    #[cfg(unix)]
    #[test]
    fn lists_keep_bytes_that_are_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let value = OsStr::from_bytes(b"/bad\xff:/usr/bin");
        let parts: Vec<&[u8]> = split_list(value).map(OsStr::as_bytes).collect();
        assert_eq!(parts, [&b"/bad\xff"[..], b"/usr/bin"]);
    }

    #[cfg(unix)]
    #[test]
    fn home_falls_back_to_the_account_database() {
        let home = home_from(&lookup(&[])).expect("the account has a home");
        assert!(home.is_absolute());
        assert_eq!(home_from(&lookup(&[("HOME", "/h")])), Some("/h".into()));
        assert_eq!(home_from(&lookup(&[("HOME", "")])), Some("/".into()));
    }

    #[cfg(windows)]
    #[test]
    fn an_empty_windows_home_variable_counts_as_set() {
        let home = |pairs| home_from(&lookup(pairs));
        assert_eq!(
            home(&[("USERPROFILE", ""), ("HOMEPATH", r"\h")]),
            Some(".".into())
        );
        assert_eq!(
            home(&[("HOMEDRIVE", "D:"), ("HOMEPATH", r"\h")]),
            Some(r"D:\h".into())
        );
        assert_eq!(home(&[("HOMEPATH", "")]), Some(".".into()));
        assert_eq!(home(&[]), None);
        // The temp candidate expands the home as text, as Python does.
        let local = |pairs| temp_bases_from(&lookup(pairs), None)[0].clone();
        let rooted = absolute_normalized(Path::new(r"\AppData\Local\Temp")).unwrap();
        assert_eq!(local(&[("USERPROFILE", "")]), rooted);
        assert_eq!(
            local(&[("HOMEDRIVE", "D:"), ("HOMEPATH", "")]),
            PathBuf::from(r"D:\AppData\Local\Temp")
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_long_base_holds_private_directories() {
        let root = scratch("long");
        let base = (0..6).fold(root.clone(), |path, index| {
            path.join(format!("{index}{}", "x".repeat(50)))
        });
        std::fs::create_dir_all(&base).unwrap();
        assert!(base.as_os_str().len() > 260);
        let directory = TemporaryDirectory::new_in([base], false).unwrap();
        assert!(directory.path().is_dir());
        drop(directory);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_unicode_probes_skip_a_base_that_is_not_unicode() {
        use std::os::unix::ffi::OsStrExt;
        let root = scratch("native");
        let native = root.join(OsStr::from_bytes(b"caf\xe9"));
        let text = root.join("text");
        std::fs::create_dir(&native).unwrap();
        std::fs::create_dir(&text).unwrap();
        let bases = [native.clone(), text.clone()];
        let any = TemporaryDirectory::new_in(bases.clone(), false).unwrap();
        assert!(any.path().starts_with(&native));
        let unicode = TemporaryDirectory::new_in(bases, true).unwrap();
        assert!(unicode.path().starts_with(&text));
        drop((any, unicode));
        assert_eq!(std::fs::read_dir(&native).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn temp_bases_follow_python_order() {
        let cwd = std::path::absolute("work").unwrap();
        let var = lookup(&[("TMP", "/c/./d/.."), ("TMPDIR", "/a"), ("TEMP", "")]);
        let bases = temp_bases_from(&var, Some(cwd.clone()));
        let first = ["/a", "/c"].map(|base| std::path::absolute(base).unwrap());
        assert_eq!(bases[..2], first);
        assert_eq!(bases.last(), Some(&cwd));
        if cfg!(unix) {
            assert_eq!(
                bases[2..5],
                ["/tmp", "/var/tmp", "/usr/tmp"].map(PathBuf::from)
            );
            assert_eq!(bases.len(), 6);
        }
    }

    #[test]
    fn temp_directories_fall_back_to_a_usable_base() {
        let usable = scratch("usable");
        let stale = usable.join("missing");
        let directory = TemporaryDirectory::new_in([stale.clone(), usable.clone()], false).unwrap();
        assert!(directory.path().starts_with(&usable) && directory.path().is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(directory.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let path = directory.path().to_owned();
        drop(directory);
        assert!(!path.exists());
        let error = TemporaryDirectory::new_in([stale], false).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        std::fs::remove_dir_all(&usable).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_base_that_cannot_hold_files_is_skipped() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // Root writes everywhere.
        }
        let root = scratch("read-only");
        let locked = root.join("locked");
        let open = root.join("open");
        std::fs::create_dir(&locked).unwrap();
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let directory = TemporaryDirectory::new_in([locked.clone(), open.clone()], false).unwrap();
        assert!(directory.path().starts_with(&open));
        drop(directory);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failed_resolution_removes_the_created_directory() {
        let base = scratch("unresolved");
        let result =
            TemporaryDirectory::create_in(&base, false, |_| Err(io::Error::other("injected")));
        assert!(result.is_err());
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 0);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_resolution_to_another_directory_is_refused() {
        let base = scratch("redirected");
        let other = base.join("other");
        std::fs::create_dir(&other).unwrap();
        let result = TemporaryDirectory::create_in(&base, false, |_| Ok(other.clone()));
        assert!(result.is_err());
        let left: Vec<PathBuf> = std::fs::read_dir(&base)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(left, [other]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_replaced_directory_is_not_removed() {
        let base = scratch("replaced");
        let directory = TemporaryDirectory::create_in(&base, false, resolve).unwrap();
        let path = directory.path().to_owned();
        std::fs::rename(&path, base.join("moved")).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), "data").unwrap();
        drop(directory);
        assert!(path.join("keep").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
