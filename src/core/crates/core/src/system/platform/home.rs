//! The user's home directory and account record.

#[cfg(unix)]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::PathBuf;

/// Reads one environment variable.
pub(super) type Lookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// The user's home directory as Python's `Path.home()` derives it.
pub fn home_directory() -> Option<PathBuf> {
    home_from(&|name| std::env::var_os(name))
}

pub(super) fn home_from(var: Lookup) -> Option<PathBuf> {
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
pub(super) fn windows_home_text(var: Lookup) -> Option<OsString> {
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
