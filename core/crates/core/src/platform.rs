//! Host facts: the platform, the core's own environment and path resolution.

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

/// The core's own environment as UTF-8 pairs. Windows names are
/// case-insensitive, so they are upper-cased there.
pub fn environment() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .map(|(key, value)| {
            if cfg!(windows) {
                (key.to_uppercase(), value)
            } else {
                (key, value)
            }
        })
        .collect()
}

/// The user's home directory as the reference package derives it.
pub fn home_directory() -> Option<PathBuf> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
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
