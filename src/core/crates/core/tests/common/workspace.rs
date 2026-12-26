//! Temporary bases for tests whose confined home must not expose host config.

use std::io;
use std::path::{Path, PathBuf};

/// Writable candidates are tried by the caller after checking config ancestry.
pub fn bases() -> impl Iterator<Item = PathBuf> {
    let mut bases = vec![std::env::temp_dir()];
    #[cfg(unix)]
    bases.push(PathBuf::from("/tmp"));
    #[cfg(windows)]
    if let Some(system) = std::env::var_os("SystemRoot") {
        bases.push(PathBuf::from(system).join("Temp"));
    }
    bases
        .into_iter()
        .filter_map(|base| base.canonicalize().ok())
        .filter(|base| config_free(base))
}

/// Missing .codex is safe; links, files and inaccessible ancestors are rejected.
pub fn config_free(base: &Path) -> bool {
    base.ancestors().all(|ancestor| {
        matches!(ancestor.join(".codex").symlink_metadata(), Err(error)
            if error.kind() == io::ErrorKind::NotFound)
    })
}
