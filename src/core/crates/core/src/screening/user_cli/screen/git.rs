//! The Git metadata a screen accepts: pointers, config files and HEAD.

use super::*;

// Resolve Git's explicit relative pointers while rejecting aliases along the route.
pub(super) fn git_directory(base: &Path, text: &str) -> Option<PathBuf> {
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
pub(super) fn same_source(left: &Path, right: &Path) -> bool {
    fs::canonicalize(left)
        .ok()
        .zip(fs::canonicalize(right).ok())
        .is_some_and(|(left, right)| left == right)
}

// Recognize the local Git config forms we can attest without following includes.
pub(super) fn ordinary_git_config(raw: &[u8]) -> bool {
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

impl Screen {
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
}
