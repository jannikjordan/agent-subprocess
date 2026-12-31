//! Where the claims of this account lie, and how that folder is opened.

use super::{CLAIM_DIRECTORY_COMPONENTS, Namespace};
use std::fs::File;
use std::io;
use std::path::{Component, PathBuf};

pub(super) fn namespace_paths() -> Option<(PathBuf, PathBuf)> {
    #[cfg(all(debug_assertions, target_os = "linux"))]
    if let Some(home) = crate::base::hooks::get(crate::base::hooks::CLAIM_ACCOUNT_HOME) {
        return Namespace::home_paths(PathBuf::from(home));
    }
    #[cfg(debug_assertions)]
    if let Some(path) = crate::base::hooks::get(crate::base::hooks::CONFINE).map(PathBuf::from) {
        return Some((path.clone(), path));
    }
    Namespace::account_paths()
}

pub(crate) fn open_claim(key: &str) -> io::Result<File> {
    let (anchor, base) = namespace_paths().ok_or(io::ErrorKind::PermissionDenied)?;
    open_claim_in(anchor, &base, key)
}

pub(super) fn open_claim_in(anchor: PathBuf, base: &std::path::Path, key: &str) -> io::Result<File> {
    let directory = claim_directory_in(anchor, base)?;
    Namespace::new()?.open_file(&directory.join(key))
}

/// The claim directory below `base`, created and verified from `anchor` down.
pub(super) fn claim_directory_in(mut anchor: PathBuf, base: &std::path::Path) -> io::Result<PathBuf> {
    let relative = base
        .strip_prefix(&anchor)
        .map_err(|_| io::ErrorKind::PermissionDenied)?;
    let security = Namespace::new()?;
    security.verify_directory(&anchor, false)?;
    for part in relative.components().chain(
        CLAIM_DIRECTORY_COMPONENTS
            .into_iter()
            .map(|name| Component::Normal(name.as_ref())),
    ) {
        let Component::Normal(name) = part else {
            return Err(io::ErrorKind::PermissionDenied.into());
        };
        anchor.push(name);
        let private = !base.starts_with(&anchor);
        match security.verify_directory(&anchor, private) {
            Ok(()) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match security.create_directory(&anchor) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        security.verify_directory(&anchor, private)?;
    }
    Ok(anchor)
}
