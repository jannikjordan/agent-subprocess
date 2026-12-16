//! Codex ordinary sources. Managed policy is never opened or rewritten.

use super::*;
use crate::platform::Platform;
use toml::de::{DeTable, DeValue};

pub(super) const REFUSED: &str = "model_provider model_providers openai_base_url chatgpt_base_url
model_catalog_json cli_auth_credentials_store forced_login_method service_tier analytics feedback otel";
pub(super) const REDIRECTIONS: &str =
    "include includes extends config config_file config_path config_root
config_dir config_files settings_file settings_sources";

#[derive(Clone, Copy, Default)]
pub(crate) struct Selection<'a> {
    pub(crate) model: Option<&'a str>,
    pub(crate) effort: Option<&'a str>,
}

fn unsafe_file() -> Failure {
    refusal(Provider::Codex, Refusal::Unsafe)
}

// Count lexical units before the parser allocates its token/event/tree vectors.
// This is deliberately conservative: punctuation is charged as an entry too.
// Quoted strings and comments do not contribute structural punctuation.
fn budget(text: &str) -> Result<()> {
    let b = text.as_bytes();
    let (mut i, mut units, mut brackets, mut dots, mut header_depth) = (0, 0, 0usize, 0, 0);
    let (mut line_start, mut header) = (true, false);
    while i < b.len() {
        let c = b[i];
        if c == b'#' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c.is_ascii_whitespace() {
            if c == b'\n' && brackets == 0 {
                dots = 0;
                header = false;
                line_start = true;
            }
            i += 1;
            continue;
        }
        if line_start && brackets == 0 {
            header = c == b'[';
        }
        line_start = false;
        units += 1;
        if units > 16_384 {
            return Err(unsafe_file());
        }
        match c {
            b'\'' | b'"' => {
                let triple = b.get(i..i + 3) == Some(&[c, c, c]);
                i += if triple { 3 } else { 1 };
                let mut closed = false;
                while i < b.len() {
                    if c == b'"' && b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == c && (!triple || b.get(i..i + 3) == Some(&[c, c, c])) {
                        i += if triple { 3 } else { 1 };
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(unsafe_file());
                }
            }
            b'[' | b'{' => {
                brackets += 1;
                i += 1;
            }
            b']' | b'}' => {
                brackets = brackets.saturating_sub(1);
                if header && brackets == 0 {
                    // Each component can inherit an array-of-tables container.
                    header_depth = 2 * (dots + 1);
                    if header_depth > 32 {
                        return Err(unsafe_file());
                    }
                }
                i += 1;
            }
            b'.' => {
                dots += 1;
                i += 1;
            }
            b'=' | b',' => {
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
        // Header brackets are syntax, but charging them keeps the estimate conservative.
        if brackets + dots + if header { 0 } else { header_depth } > 31 {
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

/// Screen one source independently, including decoded dotted/quoted paths.
pub(crate) fn settings(bytes: &[u8], source: Source, selection: Selection<'_>) -> Result<()> {
    if bytes.len() > MAX_FILE {
        return Err(unsafe_file());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| unsafe_file())?;
    if text.starts_with('\u{feff}') {
        return Err(unsafe_file());
    }
    budget(text)?;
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
        for (key, label) in [
            ("fast_mode", "features.fast_mode"),
            ("ultrafast_mode", "features.ultrafast_mode"),
        ] {
            if get(features, key).is_some() {
                return Err(risky(Provider::Codex, source, label));
            }
        }
    }
    for (key, chosen) in [
        ("model", selection.model),
        ("model_reasoning_effort", selection.effort),
    ] {
        if let Some(value) = get(table, key) {
            if value
                .as_str()
                .is_none_or(|v| chosen.is_some_and(|c| c != v))
            {
                return Err(risky(Provider::Codex, source, key));
            }
        }
    }
    // Alias resolution is not qualified, so it cannot establish the requested tier/model.
    for key in ["model_aliases", "model_alias"] {
        if get(table, key).is_some_and(|v| !v.as_table().is_some_and(|t| t.is_empty())) {
            return Err(risky(Provider::Codex, source, "model_aliases"));
        }
    }
    Ok(())
}

/// Resolve system ordinary config independently of spoofable environment variables.
pub(crate) fn system_root(platform: Platform) -> Result<PathBuf> {
    if platform != Platform::Win32 {
        return Ok(PathBuf::from("/etc/codex"));
    }
    #[cfg(windows)]
    {
        crate::platform::known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_ProgramData)
            .map(|p| p.join("OpenAI/Codex"))
            .ok_or_else(|| refusal(Provider::Codex, Refusal::Discovery))
    }
    #[cfg(not(windows))]
    {
        Err(refusal(Provider::Codex, Refusal::Discovery))
    }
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
