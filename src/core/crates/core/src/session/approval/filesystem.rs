//! Retained filesystem observations. These are not provider qualification or isolation.
#![allow(dead_code)] // Provider bundles consume this interface without enabling policy cells.

use crate::screening::user_cli::{
    filesystem::{Identity, alias, folded_name},
    screen::{Screen, Sources},
};
use std::{
    collections::HashMap,
    fs,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unsupported {
    PathForm,
    Metadata,
    OutsideWorkspace,
    NonRegular,
    ProtectedSource,
    Changed,
}

/// What granting a request lets the provider do with one file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileUse {
    /// Read an existing file.
    Read,
    /// Replace an existing file, or create one in an existing directory.
    Write,
    /// Change an existing file.
    Update,
    /// Create a file that does not exist, with any missing parent directories.
    Create,
}

/// Folders with repository or CLI data that can run code later, in upper case.
const METADATA: [&str; 5] = [".GIT", ".AGENTS", ".CODEX", ".AWS", ".CLAUDE"];

type Result<T> = std::result::Result<T, Unsupported>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Observation {
    path: PathBuf,
    resolved: PathBuf,
    id: Identity,
    links: u64,
    len: u64,
    modified: Option<SystemTime>,
    directory: bool,
    symlink: bool,
}

/// What one evaluation has seen on disk, so that many paths of one request do not look at
/// the same sources and folders again. Every evaluation starts with an empty one.
#[derive(Default)]
pub(crate) struct Pass {
    sources: Option<(Protection, Sources)>,
    /// Files are not kept: each target is observed on its own.
    folders: HashMap<PathBuf, Observation>,
}
impl Pass {
    fn holds(&self, protection: &Protection) -> bool {
        self.sources.as_ref().is_some_and(|(held, _)| held == protection)
    }
    fn sources(&mut self, protection: &Protection) -> &Sources {
        if !self.holds(protection) {
            self.sources = None;
        }
        &self
            .sources
            .get_or_insert_with(|| (protection.clone(), protection.0.sources()))
            .1
    }
    fn observe(&mut self, path: &Path) -> Result<Observation> {
        if let Some(seen) = self.folders.get(path) {
            return Ok(seen.clone());
        }
        let observed = observe(path)?;
        if observed.directory {
            self.folders.insert(path.into(), observed.clone());
        }
        Ok(observed)
    }
}

/// The core retains a canonical workspace instead of accepting a new base per request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Workspace(PathBuf);
impl Workspace {
    /// Retain the canonical directory once, at operation startup.
    pub(crate) fn retain(path: &Path) -> Result<Self> {
        let canonical = fs::canonicalize(path).map_err(|_| Unsupported::Metadata)?;
        if !fs::metadata(&canonical).is_ok_and(|m| m.is_dir()) {
            return Err(Unsupported::NonRegular);
        }
        Ok(Self(canonical))
    }

    /// Resolve a native absolute path and retain every existing ancestor identity.
    /// Missing suffixes are observations only; native creation semantics need qualification.
    pub(crate) fn resolve_in(&self, native: &Path, pass: &mut Pass) -> Result<PathEvidence> {
        validate_native_path(native)?;
        #[cfg(windows)]
        {
            // Reparse behavior has no qualification yet. Refuse before following it.
            let mut prefix = PathBuf::new();
            for component in native.components() {
                prefix.push(component.as_os_str());
                if matches!(component, Component::Prefix(_)) {
                    continue;
                }
                if pass.folders.get(&prefix).is_some_and(|seen| !seen.symlink) {
                    continue;
                }
                #[cfg(test)]
                work::note(work::Step::Prefix);
                match fs::symlink_metadata(&prefix) {
                    Ok(meta) if alias(&meta) => return Err(Unsupported::PathForm),
                    Ok(_) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(_) => return Err(Unsupported::Metadata),
                }
            }
        }
        let resolution = crate::screening::user_cli::filesystem::resolve_nearest(native)
            .map_err(|_| Unsupported::Metadata)?;
        let resolved = resolution.target;
        let nearest = resolution.canonical_existing;
        let existing = resolution.existing;
        let exists = resolution.exists;
        if !resolved.starts_with(&self.0) {
            return Err(Unsupported::OutsideWorkspace);
        }
        let mut observations = Vec::new();
        // Observe both names used by native reopening and the resolved directory chain. A
        // chain that differs only in the Windows canonical prefix names the same objects.
        let canonical = (!same_spelling(&existing, &nearest)).then(|| nearest.ancestors());
        for path in existing.ancestors().chain(canonical.into_iter().flatten()) {
            if !observations.iter().any(|o: &Observation| o.path == path) {
                observations.push(pass.observe(path)?);
            }
        }
        let target = &observations[0];
        if exists && target.directory {
            return Err(Unsupported::NonRegular);
        }
        if !exists && !target.directory {
            return Err(Unsupported::NonRegular);
        }
        Ok(PathEvidence {
            workspace: self.clone(),
            native: native.into(),
            resolved,
            nearest_parent: nearest,
            exists,
            observations,
            protection: None,
        })
    }

    /// Resolve one path on its own.
    #[cfg(test)]
    pub(crate) fn resolve(&self, native: &Path) -> Result<PathEvidence> {
        self.resolve_in(native, &mut Pass::default())
    }

    /// Resolve the native spelling of one file and apply every path rule of an automatic
    /// grant. A refused or unsupported target is absent.
    pub(crate) fn file_target(
        &self,
        native: &str,
        usage: FileUse,
        screen: &Arc<Screen>,
        pass: &mut Pass,
    ) -> Option<PathEvidence> {
        #[cfg(not(windows))]
        if native.contains(['\0', '\\', ':'])
            || native.starts_with("//")
            || native.split('/').any(|part| matches!(part, "." | ".."))
        {
            return None;
        }
        let path = self.resolve_in(Path::new(native), pass).ok()?;
        // Exact spelling avoids native normalization and symlink interpretation assumptions.
        if !same_spelling(Path::new(native), path.resolved()) {
            return None;
        }
        if usage != FileUse::Read
            && (path.in_metadata() || path.exists() && path.link_count() != Some(1))
        {
            return None;
        }
        let allowed = match usage {
            FileUse::Read | FileUse::Update => path.exists(),
            FileUse::Write => {
                path.exists()
                    || same_spelling(Path::new(native).parent()?, path.nearest_existing())
            }
            // The nearest ancestor is a directory, but not inside a removed workspace.
            FileUse::Create => !path.exists() && path.nearest_existing().starts_with(&self.0),
        };
        if !allowed {
            return None;
        }
        path.excluding_screened(screen, pass).ok()
    }
}

/// Retain the same screened inventory, not a second list of protected paths.
#[derive(Clone)]
struct Protection(Arc<Screen>);
impl std::fmt::Debug for Protection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScreenedSources")
    }
}
impl PartialEq for Protection {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Protection {}

/// An immutable snapshot rechecked by the shared evaluator before native submission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PathEvidence {
    workspace: Workspace,
    native: PathBuf,
    resolved: PathBuf,
    nearest_parent: PathBuf,
    exists: bool,
    observations: Vec<Observation>,
    protection: Option<Protection>,
}
impl PathEvidence {
    /// Resolved target, including the missing suffix for new files.
    pub(crate) fn resolved(&self) -> &Path {
        &self.resolved
    }
    /// Nearest existing target or parent. Missing suffixes do not prove creation safety.
    pub(crate) fn nearest_existing(&self) -> &Path {
        &self.nearest_parent
    }
    /// Whether the original target existed as a regular file.
    pub(crate) fn exists(&self) -> bool {
        self.exists
    }
    /// Existing regular-file link count, absent for a new target.
    pub(crate) fn link_count(&self) -> Option<u64> {
        self.exists.then_some(self.observations[0].links)
    }
    /// Existing regular-file native identity, absent for a new target.
    pub(crate) fn identity(&self) -> Option<&Identity> {
        self.exists.then_some(&self.observations[0].id)
    }
    /// Whether a component below the workspace root names repository or CLI metadata,
    /// at any depth and existing or not. The root's own location does not count.
    pub(crate) fn in_metadata(&self) -> bool {
        self.resolved
            .strip_prefix(&self.workspace.0)
            .is_ok_and(|below| {
                below
                    .components()
                    .any(|component| names_metadata(&component.as_os_str().to_string_lossy()))
            })
    }
    /// Compare both screened paths and IDs. The source inventory remains owned by Screen.
    pub(crate) fn protected_by(&self, sources: &Sources) -> bool {
        sources.protect(self.resolved(), self.identity())
    }
    /// Attach the existing screened source inventory and reject protected aliases.
    /// The evaluator rechecks the sources themselves before every use of this evidence.
    pub(crate) fn excluding_screened(
        mut self,
        screen: &Arc<Screen>,
        pass: &mut Pass,
    ) -> Result<Self> {
        let protection = Protection(Arc::clone(screen));
        if self.protected_by(pass.sources(&protection)) {
            return Err(Unsupported::ProtectedSource);
        }
        self.protection = Some(protection);
        Ok(self)
    }
    /// Recheck all targets of one request against the current disk. They share one look
    /// at the screened sources and at their folders.
    pub(crate) fn revalidate_all(paths: &[Self]) -> Result<()> {
        let mut pass = Pass::default();
        for path in paths {
            if let Some(protection) = &path.protection {
                if !pass.holds(protection) {
                    protection
                        .0
                        .recheck_retained()
                        .map_err(|_| Unsupported::Changed)?;
                }
                if path.protected_by(pass.sources(protection)) {
                    return Err(Unsupported::ProtectedSource);
                }
            }
            path.revalidate_in(&mut pass)?;
        }
        Ok(())
    }
    /// Re-resolve the original native spelling and compare target and ancestor observations.
    /// Native reopening remains non-atomic and requires a trusted stable workspace.
    fn revalidate_in(&self, pass: &mut Pass) -> Result<()> {
        let mut expected = self.clone();
        expected.protection = None;
        let current = self.workspace.resolve_in(&self.native, pass)?;
        if current != expected {
            return Err(Unsupported::Changed);
        }
        Ok(())
    }
}

#[cfg(test)]
impl PathEvidence {
    fn revalidate(&self) -> Result<()> {
        self.revalidate_in(&mut Pass::default())
    }
}

/// Compare ordinary native names with canonical names without admitting namespaces.
fn same_spelling(native: &Path, resolved: &Path) -> bool {
    #[cfg(not(windows))]
    {
        native.as_os_str() == resolved.as_os_str()
    }
    #[cfg(windows)]
    {
        let resolved = crate::system::platform::simplify(resolved.to_path_buf());
        // Preserve component case rather than assuming Unicode case folding matches Windows.
        native.components().eq(resolved.components())
    }
}

/// Whether a file system can open one of these folders under this component name.
/// Linux keeps the given spelling of aliases on Windows volumes, so names decide.
fn names_metadata(name: &str) -> bool {
    let name = folded_name(name);
    // FAT and NTFS add short names such as `GIT~1`.
    let short = name
        .split_once('~')
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    METADATA
        .iter()
        .any(|m| name == *m || short.is_some_and(|(stem, _)| stem == &m[1..]))
}

fn observe(path: &Path) -> Result<Observation> {
    #[cfg(test)]
    work::note(work::Step::Observe);
    let lexical = fs::symlink_metadata(path).map_err(|_| Unsupported::Metadata)?;
    let resolved = fs::canonicalize(path).map_err(|_| Unsupported::Metadata)?;
    let meta = fs::metadata(&resolved).map_err(|_| Unsupported::Metadata)?;
    // Never open a FIFO, socket or device to discover its type or identity.
    if !meta.is_file() && !meta.is_dir() {
        return Err(Unsupported::NonRegular);
    }
    #[cfg(unix)]
    let (id, links) = {
        use std::os::unix::fs::MetadataExt;
        (Identity::from_metadata(&meta), meta.nlink())
    };
    #[cfg(windows)]
    let (id, links) = {
        use crate::screening::user_cli::filesystem::{identity, open};
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        // Resolve first; shared open refuses following a substituted reparse point.
        let file = open(&resolved).map_err(|_| Unsupported::Metadata)?;
        let current = file.metadata().map_err(|_| Unsupported::Metadata)?;
        if alias(&current)
            || current.is_dir() != meta.is_dir()
            || (!current.is_dir() && !current.is_file())
        {
            return Err(Unsupported::Metadata);
        }
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the live file handle and output buffer are valid for this call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(Unsupported::Metadata);
        }
        (
            identity(&file).map_err(|_| Unsupported::Metadata)?,
            u64::from(info.nNumberOfLinks),
        )
    };
    Ok(Observation {
        path: path.into(),
        resolved,
        id,
        links: if meta.is_dir() { 0 } else { links },
        // Directory content changes are not file identity changes.
        len: if meta.is_dir() { 0 } else { meta.len() },
        modified: if meta.is_dir() {
            None
        } else {
            Some(meta.modified().map_err(|_| Unsupported::Metadata)?)
        },
        directory: meta.is_dir(),
        symlink: alias(&lexical),
    })
}

/// Refuse unqualified native spellings before filesystem access.
pub(crate) fn validate_native_path(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(Unsupported::PathForm);
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let spelling = path.to_str().ok_or(Unsupported::PathForm)?;
        if spelling.split(['/', '\\']).any(|s| matches!(s, "." | "..")) {
            return Err(Unsupported::PathForm);
        }
        if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        {
            return Err(Unsupported::PathForm);
        }
        for component in path.components() {
            if let Component::Normal(name) = component {
                let name = name.to_str().ok_or(Unsupported::PathForm)?;
                let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
                let reserved = matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                ) || ["COM", "LPT"].iter().any(|p| {
                    stem.strip_prefix(p).is_some_and(|s| {
                        matches!(
                            s,
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        )
                    })
                });
                if reserved || name.ends_with(['.', ' ']) || name.contains([':', '\0']) {
                    return Err(Unsupported::PathForm);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
use crate::screening::user_cli::filesystem::work;

#[cfg(test)]
mod tests;
