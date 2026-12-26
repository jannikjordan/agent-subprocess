//! Bounded ordinary-source screening. Private until configured runs qualify.

pub(crate) mod claude;
pub(crate) mod codex;
use crate::system::claims::sha256 as digest;
#[cfg(test)]
mod tests;

use super::filesystem::{Identity, alias, folded_name, identity, open, resolve_nearest};
use crate::{base::failure::Failure, system::platform::Environment, providers::Provider};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    time::SystemTime,
};
use tokio::time::{Duration, Instant};

pub(crate) const MAX_FILE: usize = 1_048_576;
pub(crate) const MAX_TOTAL: usize = 8 * MAX_FILE;
pub(crate) const MAX_PATHS: usize = 256;
const MAX_ANCESTORS: usize = 128;
pub(crate) const WATCH_INTERVAL: Duration = Duration::from_millis(100);
type Result<T> = std::result::Result<T, Failure>;

#[derive(Clone, Copy)]
pub(crate) enum Source {
    User,
    Project,
    Local,
    Ancestor,
    System,
}
impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Local => "local",
            Self::Ancestor => "ancestor",
            Self::System => "system",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Refusal {
    Unsafe,
    Discovery,
    Stability,
    Federation,
}

/// Produce only closed registry messages, never parser details or file names.
pub(crate) fn refusal(provider: Provider, reason: Refusal) -> Failure {
    let name = match provider {
        Provider::Claude => "Claude",
        Provider::Codex => "Codex",
    };
    let message = match reason {
        Refusal::Unsafe => {
            "could not be screened safely. Check that applicable settings are readable, valid, unique-key regular files within the documented limits, or use a clean run."
        }
        Refusal::Discovery => {
            "discovery is ambiguous. Use a canonical workspace and an unambiguous configuration root, or use a clean run."
        }
        Refusal::Stability => {
            "changed during this operation. Keep the workspace and settings stable and start a new operation after reviewing them."
        }
        Refusal::Federation => {
            "uses an unverified profile or configuration source. Use a setup without that source or a clean run."
        }
    };
    Failure::new(
        "unsupported_setting",
        format!("{name} user configuration {message}"),
    )
}

pub(crate) fn risky(provider: Provider, source: Source, key: &str) -> Failure {
    let name = match provider {
        Provider::Claude => "Claude",
        Provider::Codex => "Codex",
    };
    Failure::new(
        "unsupported_setting",
        format!(
            "{name} user configuration contains unsupported {key} in {} settings. Remove that setting from this setup or use a clean run; the library will not change your files.",
            source.name()
        ),
    )
}

// Resolve Git's explicit relative pointers while rejecting aliases along the route.
fn git_directory(base: &Path, text: &str) -> Option<PathBuf> {
    if text.is_empty() || text.contains(['\n', '\r']) {
        return None;
    }
    let joined = base.join(text);
    if !joined.is_absolute() {
        return None;
    }
    let mut path = PathBuf::new();
    for component in joined.components() {
        path.push(component.as_os_str());
        // A Windows prefix (especially \\?\C:) is not a rooted directory yet.
        if matches!(component, std::path::Component::Prefix(_)) {
            continue;
        }
        let meta = fs::symlink_metadata(&path).ok()?;
        if alias(&meta) || !meta.is_dir() {
            return None;
        }
    }
    fs::canonicalize(joined).ok()
}

// Canonicalize both sides: Windows resolves verbatim, drive-case and 8.3 spellings.
// Distinct hard-link names still identify different checkout paths and must not merge.
fn same_source(left: &Path, right: &Path) -> bool {
    fs::canonicalize(left)
        .ok()
        .zip(fs::canonicalize(right).ok())
        .is_some_and(|(left, right)| left == right)
}

// Recognize the local Git config forms we can attest without following includes.
fn ordinary_git_config(raw: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    let mut section = String::new();
    for line in text.lines() {
        if line.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return false;
        }
        let mut quoted = false;
        let mut escaped = false;
        let mut end = line.len();
        for (index, byte) in line.bytes().enumerate() {
            if escaped {
                escaped = false;
            } else {
                match byte {
                    b'\\' => escaped = true,
                    b'"' => quoted = !quoted,
                    b'#' | b';' if !quoted => {
                        end = index;
                        break;
                    }
                    _ => {}
                }
            }
        }
        // Outside a comment, a continuation can obscure the next directive.
        if escaped || quoted {
            return false;
        }
        let line = line[..end].trim_ascii();
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            let Some((header, trailing)) = header.rsplit_once(']') else {
                return false;
            };
            if !trailing.trim_ascii().is_empty() {
                return false;
            }
            let name_end = header
                .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '.'))
                .unwrap_or(header.len());
            let (name, subsection) = header.split_at(name_end);
            let name = name.split('.').next().unwrap_or_default();
            if name.is_empty()
                || (!subsection.is_empty()
                    && !subsection
                        .trim_ascii()
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .is_some_and(|s| !s.contains('"')))
            {
                return false;
            }
            section = name.to_ascii_lowercase();
            if matches!(section.as_str(), "include" | "includeif") {
                return false;
            }
            continue;
        }
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        let key = key.trim_ascii();
        if section.is_empty()
            || !key.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
        let key = key.to_ascii_lowercase();
        match (section.as_str(), key.as_str()) {
            ("core", "worktree") | ("extensions", "worktreeconfig" | "relativeworktrees") => {
                return false;
            }
            ("core", "bare") => {
                let value = value.trim_ascii();
                let value = value
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(value);
                if !matches!(
                    value.to_ascii_lowercase().as_str(),
                    "false" | "no" | "off" | "0"
                ) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    id: Identity,
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
}
fn stamp(file: &File) -> std::io::Result<Stamp> {
    let meta = file.metadata()?;
    Ok(Stamp {
        id: identity(file)?,
        len: meta.len(),
        modified: meta.modified()?,
        created: meta.created().ok(),
    })
}
#[derive(Clone)]
struct Witness {
    path: PathBuf,
    handle: Option<std::sync::Arc<File>>,
    stamp: Option<Stamp>,
    digest: Option<String>,
    directory: bool,
}

/// Screened files, including absent ones, by path and by identity.
#[derive(Default)]
pub(crate) struct Sources {
    paths: Vec<PathBuf>,
    folded: Vec<Vec<String>>,
    ids: Vec<Identity>,
}
impl Sources {
    /// Whether the target is a source or an alias of one.
    pub(crate) fn protect(&self, path: &Path, id: Option<&Identity>) -> bool {
        self.paths.iter().any(|source| source == path)
            || match id {
                Some(id) => self.ids.contains(id),
                // An absent target has no identity to compare, but once created it can be
                // opened under the name of an absent source.
                None => self.folded.contains(&folded(path)),
            }
    }
}

fn folded(path: &Path) -> Vec<String> {
    path.components()
        .map(|part| folded_name(&part.as_os_str().to_string_lossy()))
        .collect()
}

/// The settings fragments of one folder in name order, none when it is absent.
/// Bounded in entries, and stopped when `alive` turns false.
pub(crate) fn json_entries(path: &Path, alive: impl Fn() -> bool) -> std::io::Result<Vec<PathBuf>> {
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error),
    };
    let mut paths = Vec::new();
    for (index, entry) in entries.enumerate() {
        if !alive() || index >= MAX_PATHS {
            return Err(invalid());
        }
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(invalid)?;
        if !name.starts_with('.') && name.ends_with(".json") {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

/// Own all source witnesses and budgets for one operation, reusable by adapters.
#[derive(Clone)]
pub(crate) struct Screen {
    provider: Provider,
    deadline: Instant,
    bytes: usize,
    candidates: HashSet<PathBuf>,
    witnesses: Vec<Witness>,
    listings: Vec<(PathBuf, Vec<PathBuf>)>,
    empty_worktree_registry: Option<PathBuf>,
    /// Codex's Linux sandbox creates empty folders for absent `.git` and `.codex`
    /// paths while a command runs, and removes them afterwards.
    sandbox_mount_points: bool,
    environment: Environment,
    slow_check: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}
impl Screen {
    /// Bind the effective launch environment without reading the real host.
    pub(crate) fn new(provider: Provider, environment: Environment, deadline: Instant) -> Self {
        Self {
            provider,
            deadline,
            bytes: 0,
            candidates: HashSet::new(),
            witnesses: vec![],
            listings: vec![],
            empty_worktree_registry: None,
            sandbox_mount_points: false,
            environment,
            slow_check: None,
        }
    }
    fn error(&self, reason: Refusal) -> Failure {
        refusal(self.provider, reason)
    }
    pub(crate) fn time(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            Err(Failure::timeout())
        } else {
            Ok(())
        }
    }
    /// Require an absolute, resolved directory with no loader aliases.
    pub(crate) fn directory(&mut self, path: &Path) -> Result<()> {
        self.time()?;
        if !path.is_absolute()
            || path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
        {
            return Err(self.error(Refusal::Discovery));
        }
        for parent in path.ancestors().take(MAX_ANCESTORS + 1) {
            let meta = fs::symlink_metadata(parent).map_err(|_| self.error(Refusal::Discovery))?;
            if alias(&meta) || !meta.is_dir() {
                return Err(self.error(Refusal::Discovery));
            }
            self.witness(parent, true)?;
        }
        Ok(())
    }
    /// Bind fragment membership as well as file contents, including an absent directory.
    pub(crate) fn json_directory(&mut self, path: &Path) -> Result<Vec<PathBuf>> {
        self.parents(path)?;
        self.witness(path, true)?;
        let paths = self.list_json(path)?;
        self.listings.push((path.to_owned(), paths.clone()));
        Ok(paths)
    }
    fn list_json(&self, path: &Path) -> Result<Vec<PathBuf>> {
        let paths = json_entries(path, || self.time().is_ok()).map_err(|_| {
            self.time()
                .err()
                .unwrap_or_else(|| self.error(Refusal::Unsafe))
        })?;
        Ok(paths)
    }
    fn witness(&mut self, path: &Path, directory: bool) -> Result<()> {
        if self.witnesses.iter().any(|w| w.path == path) {
            return Ok(());
        }
        if self.witnesses.len() >= 4096
            || (!directory && self.witnesses.iter().filter(|w| !w.directory).count() >= MAX_PATHS)
        {
            return Err(self.error(Refusal::Unsafe));
        }
        let (handle, state) = match fs::symlink_metadata(path) {
            Ok(meta) => {
                if alias(&meta) || (directory && !meta.is_dir()) || (!directory && !meta.is_file())
                {
                    return Err(self.error(Refusal::Unsafe));
                }
                let file = open(path).map_err(|_| self.error(Refusal::Unsafe))?;
                let state = stamp(&file).map_err(|_| self.error(Refusal::Unsafe))?;
                (Some(std::sync::Arc::new(file)), Some(state))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
            Err(_) => return Err(self.error(Refusal::Unsafe)),
        };
        self.witnesses.push(Witness {
            path: path.into(),
            handle,
            stamp: state,
            digest: None,
            directory,
        });
        Ok(())
    }
    /// Inspect parents, preserving absent-path witnesses instead of assuming absence.
    fn parents(&mut self, path: &Path) -> Result<()> {
        let parents: Vec<_> = path
            .parent()
            .ok_or_else(|| self.error(Refusal::Discovery))?
            .ancestors()
            .take(MAX_ANCESTORS + 1)
            .collect();
        if parents.len() > MAX_ANCESTORS {
            return Err(self.error(Refusal::Discovery));
        }
        for parent in parents.into_iter().rev() {
            self.witness(parent, true)?;
        }
        Ok(())
    }
    /// Read a UTF-8 source under the ordinary file guards.
    pub(crate) fn read(&mut self, path: &Path) -> Result<Option<Vec<u8>>> {
        let bytes = self.read_bytes(path)?;
        if bytes
            .as_deref()
            .is_some_and(|bytes| std::str::from_utf8(bytes).is_err())
        {
            return Err(self.error(Refusal::Unsafe));
        }
        Ok(bytes)
    }

    /// Read one source at most once, with bounded allocation and stability.
    pub(crate) fn read_bytes(&mut self, path: &Path) -> Result<Option<Vec<u8>>> {
        self.time()?;
        if !path.is_absolute()
            || path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
        {
            return Err(self.error(Refusal::Discovery));
        }
        self.parents(path)?;
        self.witness(path, false)?;
        let exists = self
            .witnesses
            .iter()
            .find(|w| w.path == path)
            .unwrap()
            .handle
            .is_some();
        let canonical = if exists {
            fs::canonicalize(path).map_err(|_| self.error(Refusal::Discovery))?
        } else {
            path.to_owned()
        };
        if self.candidates.contains(&canonical) {
            return Ok(None);
        }
        if self.candidates.len() >= MAX_PATHS {
            return Err(self.error(Refusal::Unsafe));
        }
        self.candidates.insert(canonical);
        if !exists {
            return Ok(None);
        }
        let data = self.read_file(path)?;
        self.bytes += data.len();
        let digest = digest::hex(data.clone());
        self.witnesses
            .iter_mut()
            .find(|w| w.path == path)
            .unwrap()
            .digest = Some(digest);
        self.recheck(&self.environment)?;
        Ok(Some(data))
    }
    fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        self.time()?;
        let mut file = open(path).map_err(|_| self.error(Refusal::Unsafe))?;
        let meta = file.metadata().map_err(|_| self.error(Refusal::Unsafe))?;
        if !meta.is_file()
            || alias(&meta)
            || meta.len() > MAX_FILE as u64
            || meta.len() as usize > MAX_TOTAL.saturating_sub(self.bytes)
        {
            return Err(self.error(Refusal::Unsafe));
        }
        let mut data = Vec::new();
        file.by_ref()
            .take((MAX_FILE.min(MAX_TOTAL.saturating_sub(self.bytes)) + 1) as u64)
            .read_to_end(&mut data)
            .map_err(|_| self.error(Refusal::Unsafe))?;
        if data.len() > MAX_FILE || data.len() > MAX_TOTAL.saturating_sub(self.bytes) {
            return Err(self.error(Refusal::Unsafe));
        }
        self.time()?;
        Ok(data)
    }
    /// Check before every spawn, after attestation, before prompt and every watch tick.
    pub(crate) fn recheck(&self, environment: &Environment) -> Result<()> {
        self.time()?;
        if environment != &self.environment {
            return Err(self.error(Refusal::Stability));
        }
        self.recheck_namespace(self.deadline)
    }

    pub(crate) fn recheck_namespace(&self, deadline: Instant) -> Result<()> {
        let time = || crate::system::process::check_deadline(deadline);
        time()?;
        for (path, previous) in &self.listings {
            if &self.list_json(path)? != previous {
                return Err(self.error(Refusal::Stability));
            }
        }
        for witness in &self.witnesses {
            let changed = || self.error(Refusal::Stability);
            let meta = match fs::symlink_metadata(&witness.path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && witness.handle.is_none() => {
                    continue;
                }
                Ok(meta) if witness.handle.is_some() => meta,
                Ok(meta) if self.is_sandbox_mount_point(witness, &meta) => continue,
                _ => return Err(changed()),
            };
            if alias(&meta) || meta.is_dir() != witness.directory {
                return Err(changed());
            }
            let file = open(&witness.path).map_err(|_| changed())?;
            let current = stamp(&file).map_err(|_| changed())?;
            let previous = witness.stamp.as_ref().unwrap();
            if current.id != previous.id
                || stamp(witness.handle.as_ref().unwrap())
                    .map_err(|_| changed())?
                    .id
                    != previous.id
            {
                return Err(changed());
            }
            if !witness.directory {
                if &current != previous {
                    return Err(changed());
                }
                if let Some(digest) = &witness.digest {
                    // Hash every check, including same-size writes with restored timestamps.
                    let mut data = Vec::new();
                    file.take((MAX_FILE + 1) as u64)
                        .read_to_end(&mut data)
                        .map_err(|_| changed())?;
                    if data.len() > MAX_FILE || &digest::hex(data) != digest {
                        return Err(changed());
                    }
                }
            }
            time()?;
        }
        if let Some(path) = &self.empty_worktree_registry
            && !self.is_empty_or_absent(path)?
        {
            return Err(self.error(Refusal::Stability));
        }
        Ok(())
    }
    /// An empty folder holds no setting, and Codex ignores a `.git` folder without
    /// `HEAD`. The first entry in it is a change again.
    fn is_sandbox_mount_point(&self, witness: &Witness, meta: &fs::Metadata) -> bool {
        self.sandbox_mount_points
            && (witness.directory || witness.path.ends_with(".git"))
            && meta.is_dir()
            && !alias(meta)
            && self.is_empty_or_absent(&witness.path).unwrap_or(false)
    }

    /// Revalidate the retained source inventory with its original launch environment.
    pub(crate) fn recheck_retained(&self) -> Result<()> {
        self.recheck(&self.environment)
    }

    /// The names and identities of the screened sources as the disk resolves them now.
    /// The approval evaluator rechecks the sources before it uses this result, so an old
    /// inventory cannot qualify a new target.
    pub(crate) fn sources(&self) -> Sources {
        let mut sources = Sources::default();
        for witness in self.witnesses.iter().filter(|w| !w.directory) {
            sources.paths.push(witness.path.clone());
            sources.paths.extend(resolve_nearest(&witness.path).ok().map(|r| r.target));
            sources.ids.extend(witness.stamp.as_ref().map(|s| s.id.clone()));
        }
        sources.folded = sources.paths.iter().map(|path| folded(path)).collect();
        sources
    }

    /// Keep filesystem reads and hashing off the lifecycle executor.
    pub(crate) async fn check_async(&self, environment: Environment) -> Result<()> {
        let screen = self.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(check) = &screen.slow_check {
                check();
            }
            screen.recheck(&environment)
        })
        .await
        .map_err(|_| self.error(Refusal::Stability))?
    }
    /// Wait for observed drift without overdue scans monopolizing the executor.
    pub(crate) async fn watch(&self, environment: impl Fn() -> Environment) -> Failure {
        let mut interval = tokio::time::interval(WATCH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if let Err(failure) = self.check_async(environment()).await {
                return failure;
            }
            tokio::task::yield_now().await;
        }
    }
    /// Bind the membership of a worktree registry, including its absence.
    pub(crate) fn empty_registry(&mut self, path: &Path) -> Result<bool> {
        self.witness(path, true)?;
        let empty = self.is_empty_or_absent(path)?;
        if empty {
            self.empty_worktree_registry = Some(path.to_owned());
        }
        Ok(empty)
    }

    fn is_empty_or_absent(&self, path: &Path) -> Result<bool> {
        let unreadable = |_| self.error(Refusal::Unsafe);
        match fs::read_dir(path) {
            Ok(mut entries) => Ok(entries.next().transpose().map_err(unreadable)?.is_none()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(unreadable(e)),
        }
    }

    /// The trust operation accepts ordinary main metadata and hashes the HEAD it used.
    pub(crate) fn attest_main_checkout(&mut self, root: &Path) -> Result<()> {
        let git = root.join(".git");
        if !git
            .try_exists()
            .map_err(|_| self.error(Refusal::Discovery))?
        {
            return self.recheck_retained();
        }
        let malformed = refusal(self.provider, Refusal::Discovery);
        self.directory(&git.join("objects"))?;
        self.directory(&git.join("refs"))?;
        if self
            .read(&git.join("config"))?
            .is_some_and(|raw| !ordinary_git_config(&raw))
            || self.read(&git.join("config.worktree"))?.is_some()
        {
            return Err(malformed);
        }
        let head = self
            .read(&git.join("HEAD"))?
            .ok_or_else(|| malformed.clone())?;
        let head = head
            .strip_suffix(b"\r\n")
            .or_else(|| head.strip_suffix(b"\n"))
            .unwrap_or(&head);
        let valid = if let Some(name) = head.strip_prefix(b"ref: refs/heads/") {
            !name.is_empty()
                && !name.windows(2).any(|p| p == b".." || p == b"@{")
                && name.split(|b| *b == b'/').all(|part| {
                    !part.is_empty()
                        && !part.starts_with(b".")
                        && !part.ends_with(b".")
                        && !part.ends_with(b".lock")
                })
                && !name
                    .iter()
                    .any(|b| *b <= b' ' || *b == 0x7f || b"~^:?*[\\".contains(b))
        } else {
            matches!(head.len(), 40 | 64) && head.iter().all(u8::is_ascii_hexdigit)
        };
        // A separate common directory or a worktree backlink changes the root model.
        if !valid
            || self.read(&git.join("commondir"))?.is_some()
            || self.read(&git.join("gitdir"))?.is_some()
        {
            return Err(malformed);
        }
        Ok(())
    }

    pub(crate) fn namespace_revision(&self) -> impl serde::Serialize + '_ {
        self.witnesses
            .iter()
            .map(|w| (&w.path, w.stamp.as_ref().map(|s| &s.id), &w.digest))
            .collect::<Vec<_>>()
    }

    /// Find a single nearest Git root and its main checkout without invoking Git.
    pub(crate) fn roots(&mut self, cwd: &Path) -> Result<(PathBuf, PathBuf)> {
        self.directory(cwd)?;
        let ancestors: Vec<_> = cwd.ancestors().take(MAX_ANCESTORS + 1).collect();
        if ancestors.len() > MAX_ANCESTORS {
            return Err(self.error(Refusal::Discovery));
        }
        for root in ancestors {
            let marker = root.join(".git");
            self.parents(&marker)?;
            match fs::symlink_metadata(&marker) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.witness(&marker, false)?;
                }
                Ok(meta) if meta.is_dir() && !alias(&meta) => {
                    self.directory(&marker)?;
                    return Ok((root.into(), root.into()));
                }
                Ok(meta) if meta.is_file() && !alias(&meta) => {
                    let pointer = self
                        .read(&marker)?
                        .ok_or_else(|| self.error(Refusal::Discovery))?;
                    let text = std::str::from_utf8(&pointer)
                        .map_err(|_| self.error(Refusal::Discovery))?;
                    let target = text
                        .trim()
                        .strip_prefix("gitdir: ")
                        .filter(|s| !s.contains(['\n', '\r']))
                        .ok_or_else(|| self.error(Refusal::Discovery))?;
                    let gitdir = git_directory(root, target)
                        .ok_or_else(|| self.error(Refusal::Discovery))?;
                    self.directory(&gitdir)?;
                    let common = self
                        .read(&gitdir.join("commondir"))?
                        .ok_or_else(|| self.error(Refusal::Discovery))?;
                    let common = std::str::from_utf8(&common)
                        .map_err(|_| self.error(Refusal::Discovery))?
                        .trim();
                    if common.is_empty() || common.contains(['\n', '\r']) {
                        return Err(self.error(Refusal::Discovery));
                    }
                    let common = git_directory(&gitdir, common)
                        .ok_or_else(|| self.error(Refusal::Discovery))?;
                    self.directory(&common)?;
                    let main = common
                        .parent()
                        .ok_or_else(|| self.error(Refusal::Discovery))?;
                    self.directory(&main.join(".git"))?;
                    if !same_source(&common, &main.join(".git")) {
                        return Err(self.error(Refusal::Discovery));
                    }
                    // Backlink prevents accepting an unrelated worktree's administration directory.
                    let backlink = self
                        .read(&gitdir.join("gitdir"))?
                        .ok_or_else(|| self.error(Refusal::Discovery))?;
                    let backlink = std::str::from_utf8(&backlink)
                        .map_err(|_| self.error(Refusal::Discovery))?
                        .trim();
                    let backlink = gitdir.join(backlink);
                    if !backlink.is_absolute() {
                        return Err(self.error(Refusal::Discovery));
                    }
                    self.parents(&backlink)?;
                    self.witness(&backlink, false)?;
                    if !same_source(&backlink, &marker) {
                        return Err(self.error(Refusal::Discovery));
                    }
                    return Ok((root.into(), main.into()));
                }
                _ => return Err(self.error(Refusal::Discovery)),
            }
        }
        Ok((cwd.into(), cwd.into()))
    }
}
