//! Codex ordinary sources. Managed policy is never opened or rewritten.

use super::*;
use crate::system::platform::Platform;
use toml::de::{DeTable, DeValue};

pub(super) const REFUSED: &str = "model_provider model_providers openai_base_url chatgpt_base_url
model_catalog_json cli_auth_credentials_store forced_login_method analytics feedback otel";
pub(super) const REDIRECTIONS: &str =
    "include includes extends config config_file config_path config_root
config_dir config_files settings_file settings_sources";

#[derive(Clone, Copy, Default)]
pub(crate) struct Selection<'a> {
    pub(crate) model: Option<&'a str>,
}

fn unsafe_file() -> Failure {
    refusal(Provider::Codex, Refusal::Unsafe)
}

#[derive(Clone, Copy)]
struct Context {
    depth: usize,
    dots: usize,
    value_depth: usize,
    key: bool,
    inline: bool,
}
impl Context {
    const fn new(depth: usize, inline: bool) -> Self {
        Self {
            depth,
            dots: 0,
            value_depth: depth + 1,
            key: inline,
            inline,
        }
    }
}

// Only the lexical boundary is needed here; the TOML parser validates escapes/content.
fn string_end(b: &[u8], start: usize) -> Result<usize> {
    let quote = b[start];
    let triple = b.get(start..start + 3) == Some(&[quote, quote, quote]);
    let mut i = start + if triple { 3 } else { 1 };
    while i < b.len() {
        if quote == b'"' && b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == quote {
            if !triple {
                return Ok(i + 1);
            }
            let count = b[i..].iter().take_while(|&&c| c == quote).count();
            if count >= 3 {
                // Four/five closing quotes include one/two literal trailing quotes.
                if count > 5 {
                    return Err(unsafe_file());
                }
                return Ok(i + count);
            }
            i += count;
        } else {
            i += 1;
        }
    }
    Err(unsafe_file())
}

// Count lexical units before allocation. Each container retains its own key path,
// so siblings do not consume depth; a dotted parent still contributes to its value.
fn budget(text: &str) -> Result<()> {
    let b = text.as_bytes();
    let (mut i, mut units, mut level) = (0, 0, 0);
    let mut context = Context::new(0, true);
    let mut stack = [context; 32];
    let (mut line_start, mut header, mut header_brackets) = (true, false, 0usize);
    while i < b.len() {
        let c = b[i];
        if c == b'#' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c.is_ascii_whitespace() {
            if c == b'\n' && level == 0 && !header {
                context = Context::new(context.depth, true);
                line_start = true;
            }
            i += 1;
            continue;
        }
        if line_start && level == 0 && c == b'[' {
            header = true;
            context = Context::new(0, true);
        }
        line_start = false;
        units += 1;
        if units > 16_384 {
            return Err(unsafe_file());
        }
        match c {
            b'\'' | b'"' => {
                i = string_end(b, i)?;
            }
            b'[' if header => {
                header_brackets += 1;
                i += 1;
            }
            b']' if header => {
                header_brackets = header_brackets.saturating_sub(1);
                if header_brackets == 0 {
                    // Each header component can inherit an array-of-tables container.
                    let depth = 2 * (context.dots + 1);
                    if depth > 32 {
                        return Err(unsafe_file());
                    }
                    context = Context::new(depth, true);
                    header = false;
                }
                i += 1;
            }
            b'[' | b'{' => {
                if level == stack.len() {
                    return Err(unsafe_file());
                }
                stack[level] = context;
                level += 1;
                context = Context::new(context.value_depth, c == b'{');
                i += 1;
            }
            b']' | b'}' => {
                if level == 0 {
                    return Err(unsafe_file());
                }
                level -= 1;
                context = stack[level];
                i += 1;
            }
            b'.' => {
                if context.key {
                    context.dots += 1;
                }
                i += 1;
            }
            b'=' => {
                context.value_depth = context.depth + context.dots + 1;
                context.dots = 0;
                context.key = false;
                i += 1;
            }
            b',' => {
                context = Context::new(context.depth, context.inline);
                i += 1;
            }
            _ => {
                i += 1;
                while i < b.len() && !b[i].is_ascii_whitespace() && !b"#\"'[]{}.=,".contains(&b[i])
                {
                    i += 1;
                }
            }
        }
        let depth = if context.key {
            context.depth + context.dots + 1
        } else {
            context.value_depth
        };
        if depth > 32 {
            return Err(unsafe_file());
        }
    }
    Ok(())
}

fn table_limits(table: &DeTable<'_>, depth: usize, entries: &mut usize) -> Result<()> {
    for (_, value) in table.iter() {
        *entries += 1;
        value_limits(value.get_ref(), depth + 1, entries)?;
    }
    Ok(())
}
fn value_limits(value: &DeValue<'_>, depth: usize, entries: &mut usize) -> Result<()> {
    *entries += 1;
    if depth > 32 || *entries > 16_384 {
        return Err(unsafe_file());
    }
    match value {
        DeValue::Table(t) => table_limits(t, depth, entries),
        DeValue::Array(a) => {
            for v in a.iter() {
                value_limits(v.get_ref(), depth + 1, entries)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
fn get<'a, 'i>(table: &'a DeTable<'i>, key: &str) -> Option<&'a DeValue<'i>> {
    table
        .iter()
        .find(|(k, _)| k.get_ref().as_ref() == key)
        .map(|(_, v)| v.get_ref())
}

/// Check the lexical allocation and nesting budget before parsing TOML.
pub(crate) fn bounded_toml(bytes: &[u8]) -> Result<&str> {
    if bytes.len() > MAX_FILE {
        return Err(unsafe_file());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| unsafe_file())?;
    if text.starts_with('\u{feff}') {
        return Err(unsafe_file());
    }
    budget(text)?;
    Ok(text)
}

/// Preserve every comment from the prior file, including its order and spelling.
pub(crate) fn comments(mut bytes: &[u8]) -> Result<Vec<&[u8]>> {
    let mut comments = Vec::new();
    while let Some(index) = bytes.iter().position(|b| matches!(b, b'\'' | b'"' | b'#')) {
        bytes = &bytes[index..];
        if bytes[0] == b'#' {
            let end = bytes
                .iter()
                .position(|b| *b == b'\n')
                .unwrap_or(bytes.len());
            comments.push(&bytes[..end]);
            bytes = &bytes[end..];
        } else {
            bytes = &bytes[string_end(bytes, 0)?..];
        }
    }
    Ok(comments)
}

/// Screen one source independently, including decoded dotted/quoted paths.
pub(crate) fn settings(bytes: &[u8], source: Source, selection: Selection<'_>) -> Result<()> {
    let text = bounded_toml(bytes)?;
    let parsed = DeTable::parse(text).map_err(|_| unsafe_file())?;
    let table = parsed.get_ref();
    table_limits(table, 0, &mut 0)?;
    for key in REDIRECTIONS.split_ascii_whitespace() {
        if get(table, key).is_some() {
            return Err(refusal(Provider::Codex, Refusal::Federation));
        }
    }
    for key in ["profile", "profiles"] {
        if let Some(value) = get(table, key) {
            if value.as_str() != Some("") && !value.as_table().is_some_and(|t| t.is_empty()) {
                return Err(refusal(Provider::Codex, Refusal::Federation));
            }
        }
    }
    for key in REFUSED.split_ascii_whitespace() {
        if get(table, key).is_some() {
            return Err(risky(Provider::Codex, source, key));
        }
    }
    if let Some(features) = get(table, "features") {
        let features = features.as_table().ok_or_else(unsafe_file)?;
        for key in ["fast_mode", "ultrafast_mode"] {
            if get(features, key).is_some_and(|v| v.as_bool().is_none()) {
                return Err(unsafe_file());
            }
        }
    }
    for key in ["model", "model_reasoning_effort", "service_tier"] {
        if get(table, key).is_some_and(|v| v.as_str().is_none()) {
            return Err(risky(Provider::Codex, source, key));
        }
    }
    // A source-local default can be replaced by another layer. Only an explicit
    // caller selection can establish that every screened alias map leaves it unused.
    let selected = selection.model;
    for key in ["model_aliases", "model_alias"] {
        if let Some(value) = get(table, key) {
            let affects_selection = match value.as_table() {
                Some(aliases) if aliases.is_empty() => false,
                Some(aliases) => selected.is_none_or(|name| get(aliases, name).is_some()),
                None => true,
            };
            if affects_selection {
                return Err(risky(Provider::Codex, source, "model_aliases"));
            }
        }
    }
    Ok(())
}

/// Resolve system ordinary config independently of spoofable environment variables.
pub(crate) fn system_root(platform: Platform) -> Result<PathBuf> {
    if platform == Platform::Darwin {
        #[cfg(target_os = "macos")]
        validate_darwin_root()?;
        return Ok(PathBuf::from("/private/etc/codex"));
    }
    if platform != Platform::Win32 {
        return Ok(PathBuf::from("/etc/codex"));
    }
    #[cfg(windows)]
    {
        // Screen the folder Codex reads. It asks Windows the same way, with the
        // drive of Windows as its SystemDrive. This answer is expanded with the
        // core's own variable, so it counts only when that names the same drive
        // and Windows gives an existing absolute folder.
        let drive = crate::system::platform::system_drive();
        std::env::var_os("SystemDrive")
            .filter(|own| drive.is_some_and(|drive| own.eq_ignore_ascii_case(drive)))
            .and_then(|_| {
                crate::system::platform::existing_known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_ProgramData)
            })
            .filter(|p| p.is_absolute())
            .map(|p| p.join("OpenAI/Codex"))
            .ok_or_else(|| refusal(Provider::Codex, Refusal::SystemFolder))
    }
    #[cfg(not(windows))]
    {
        Err(refusal(Provider::Codex, Refusal::Discovery))
    }
}

/// Verify only the fixed OS alias, never resolve user-selected symlinks.
#[cfg(target_os = "macos")]
fn validate_darwin_root() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let bad = || refusal(Provider::Codex, Refusal::Discovery);
    let link = fs::symlink_metadata("/etc").map_err(|_| bad())?;
    let target = fs::read_link("/etc").map_err(|_| bad())?;
    let mut parents = Vec::new();
    for path in ["/private", "/private/etc"] {
        let meta = fs::symlink_metadata(path).map_err(|_| bad())?;
        parents.push((
            meta.is_dir() && !meta.file_type().is_symlink(),
            meta.uid(),
            meta.mode(),
        ));
    }
    if !darwin_mapping_safe(&target, link.file_type().is_symlink(), link.uid(), &parents) {
        return Err(bad());
    }
    Ok(())
}

/// Check the fixed OS layout from inspected metadata, also usable by fixtures.
#[cfg(any(target_os = "macos", test))]
pub(super) fn darwin_mapping_safe(
    target: &Path,
    symlink: bool,
    owner: u32,
    parents: &[(bool, u32, u32)],
) -> bool {
    target == Path::new("private/etc")
        && symlink
        && owner == 0
        && parents.len() == 2
        && parents
            .iter()
            .all(|(directory, owner, mode)| *directory && *owner == 0 && mode & 0o022 == 0)
}

/// Bind all ordinary sources and effective store to this operation's environment.
/// The system root is resolved by known-folder API (or supplied by isolated fixtures).
pub(crate) fn discover(
    cwd: &Path,
    home: &Path,
    system: &Path,
    environment: Environment,
    selection: Selection<'_>,
    deadline: Instant,
) -> Result<Screen> {
    let mut screen = Screen::new(Provider::Codex, environment.clone(), deadline);
    screen.sandbox_mount_points = cfg!(target_os = "linux");
    screen.directory(home)?;
    let (root, _) = screen.roots(cwd)?;
    let user = environment
        .get(OsStr::new("CODEX_HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    let mut paths = vec![
        (system.join("config.toml"), Source::System),
        (user.join("config.toml"), Source::User),
    ];
    let ancestors: Vec<_> = cwd.ancestors().collect();
    for ancestor in ancestors.into_iter().rev() {
        paths.push((ancestor.join(".codex/config.toml"), Source::Ancestor));
    }
    paths.push((cwd.join("config.toml"), Source::Project));
    paths.push((root.join(".codex/config.toml"), Source::Project));
    for (path, source) in paths {
        if let Some(bytes) = screen.read(&path)? {
            settings(&bytes, source, selection)?;
        }
    }
    screen.recheck(&environment)?;
    Ok(screen)
}
