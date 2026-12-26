use crate::{base::failure::Failure, system::platform, providers::Provider};
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// Keep the database that indexes native rollouts within the claimed home.
pub(super) fn verify_sqlite_home(
    requirements: &Value,
    config: &Value,
    environment: &[(OsString, OsString)],
    cwd: &Path,
    codex_home: &Path,
) -> Result<(), Failure> {
    let refused = || {
        Failure::new(
            "unsupported_setting",
            "Codex SQLite home must resolve inside its claimed session store.",
        )
    };
    // Managed requirements replace the configured value before Codex checks the
    // launch environment, which is already filtered by the core.
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/core/src/config/mod.rs#L4334-L4352
    let managed = requirements.get("requirements").ok_or_else(refused)?;
    if !managed.is_null() && !managed.is_object() {
        return Err(refused());
    }
    let path = if let Some(uri) = managed.get("sqliteHome").filter(|value| !value.is_null()) {
        local_file_uri(uri.as_str().ok_or_else(refused)?).ok_or_else(refused)?
    } else if !config.is_null() {
        PathBuf::from(config.as_str().ok_or_else(refused)?)
    } else if let Some(path) = environment
        .iter()
        .find(|(name, _)| name == "CODEX_SQLITE_HOME")
        .and_then(|(_, value)| value.to_str())
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        environment_path(Path::new(path), environment, cwd).ok_or_else(refused)?
    } else {
        return Ok(());
    };
    if !path.is_absolute()
        || !platform::resolve(&path).is_ok_and(|path| path.starts_with(codex_home) && path.is_dir())
    {
        return Err(refused());
    }
    Ok(())
}

fn environment_path(
    path: &Path,
    environment: &[(OsString, OsString)],
    cwd: &Path,
) -> Option<PathBuf> {
    let path = if let Ok(rest) = path.strip_prefix("~") {
        let defaults: Vec<_> = environment
            .iter()
            .filter(|(name, _)| name != "CODEX_HOME")
            .cloned()
            .collect();
        Provider::Codex.store(&defaults, cwd)?.parent()?.join(rest)
    } else {
        cwd.join(path)
    };
    // Codex folds components before resolving links, including relative env paths.
    let mut normalized = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            normalized.pop();
        } else {
            normalized.push(component.as_os_str());
        }
    }
    normalized.is_absolute().then_some(normalized)
}

fn local_file_uri(uri: &str) -> Option<PathBuf> {
    let path = uri.strip_prefix("file://")?;
    if path.contains(['?', '#']) || !cfg!(windows) && !path.starts_with('/') {
        return None;
    }
    let mut decoded = Vec::new();
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    let path = String::from_utf8(decoded).ok()?;
    #[cfg(windows)]
    let path = path
        .strip_prefix('/')
        .map_or_else(|| format!("//{path}"), str::to_owned);
    Some(PathBuf::from(path))
}
