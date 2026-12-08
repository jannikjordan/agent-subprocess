//! Host facts: the platform, the core's own environment and path resolution.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};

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

/// `value` without leading and trailing copies of the ASCII byte `byte`.
pub fn trim_ascii(value: &OsStr, byte: u8) -> &OsStr {
    let bytes = value.as_encoded_bytes();
    let start = bytes.iter().position(|&b| b != byte).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|&b| b != byte)
        .map_or(start, |end| end + 1);
    from_encoded(&bytes[start..end])
}

/// Reads one environment variable.
type Lookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// The user's home directory as Python's `Path.home()` derives it.
pub fn home_directory() -> Option<PathBuf> {
    home_from(&|name| std::env::var_os(name))
}

fn home_from(var: Lookup) -> Option<PathBuf> {
    if cfg!(windows) {
        let set = |name| var(name).filter(|value| !value.is_empty());
        if let Some(profile) = set("USERPROFILE") {
            return Some(profile.into());
        }
        let path = set("HOMEPATH")?;
        return Some(PathBuf::from(var("HOMEDRIVE").unwrap_or_default()).join(path));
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

/// The account's home directory from the user database.
#[cfg(unix)]
fn account_home() -> Option<OsString> {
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
        if code == libc::ERANGE && buffer.len() < 1 << 20 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if code != 0 || found.is_null() || entry.pw_dir.is_null() {
            return None;
        }
        // SAFETY: a found entry's directory is a NUL-terminated string in
        // `buffer`, which is still alive.
        let directory = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
        return Some(OsStr::from_bytes(directory.to_bytes()).to_os_string());
    }
}

#[cfg(not(unix))]
fn account_home() -> Option<OsString> {
    None
}

/// Where temporary directories may go, in the order Python's `tempfile`
/// tries them: TMPDIR, TEMP and TMP, then the platform defaults.
pub fn temp_bases() -> Vec<PathBuf> {
    temp_bases_from(&|name| std::env::var_os(name))
}

fn temp_bases_from(var: Lookup) -> Vec<PathBuf> {
    let set = |name| var(name).filter(|value| !value.is_empty());
    let mut bases: Vec<PathBuf> = ["TMPDIR", "TEMP", "TMP"]
        .into_iter()
        .filter_map(set)
        .map(PathBuf::from)
        .collect();
    if cfg!(windows) {
        bases.extend(home_from(var).map(|home| home.join(r"AppData\Local\Temp")));
        bases.extend(set("SYSTEMROOT").map(|root| PathBuf::from(root).join("Temp")));
        bases.extend([r"c:\temp", r"c:\tmp", r"\temp", r"\tmp"].map(PathBuf::from));
    } else {
        bases.extend(["/tmp", "/var/tmp", "/usr/tmp"].map(PathBuf::from));
    }
    bases
        .into_iter()
        .filter_map(|base| std::path::absolute(base).ok())
        .collect()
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

    #[test]
    fn lists_split_and_trim() {
        let list = ["/a", "\"/b\"", "", ""].join(LIST_SEPARATOR);
        let parts: Vec<&OsStr> = split_list(OsStr::new(&list)).collect();
        assert_eq!(parts, ["/a", "\"/b\"", "", ""].map(OsStr::new));
        assert_eq!(trim_ascii(OsStr::new("\"/b\""), b'"'), "/b");
        assert_eq!(trim_ascii(OsStr::new("\"\""), b'"'), "");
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

    #[test]
    fn temp_bases_follow_python_order() {
        let bases = temp_bases_from(&lookup(&[("TMP", "/c"), ("TMPDIR", "/a"), ("TEMP", "")]));
        let first = ["/a", "/c"].map(|base| std::path::absolute(base).unwrap());
        assert_eq!(bases[..2], first);
        if cfg!(unix) {
            assert_eq!(
                bases[2..],
                ["/tmp", "/var/tmp", "/usr/tmp"].map(PathBuf::from)
            );
        }
    }
}
