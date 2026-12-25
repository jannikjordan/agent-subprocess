use super::*;
use crate::user_cli::screen::{MAX_FILE, MAX_PATHS, MAX_TOTAL, claude::parse, json_entries};
use crate::providers::claude_session::configured::Sources;
use std::io;

// https://code.claude.com/docs/en/managed-settings
// https://code.claude.com/docs/en/server-managed-settings#fetch-and-caching-behavior
pub(super) fn attest(paths: &Paths, fixture: Option<&Path>) -> Result<Value> {
    let root = Sources(fixture.map(|root| root.join("policy")))
        .root()
        .ok_or(MANAGED)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut screen = Screen::new(Provider::Claude, Default::default(), deadline);
    let mut settings = vec![root.join("managed-settings.json")];
    settings.extend(
        screen
            .json_directory(&root.join("managed-settings.d"))
            .map_err(|_| MANAGED)?,
    );
    for path in settings {
        if let Some(bytes) = screen.read(&path).map_err(|_| MANAGED)?
            && !bytes.is_empty()
        {
            classify(&bytes)?;
        }
    }
    if let Some(bytes) = screen
        .read(&root.join("managed-mcp.json"))
        .map_err(|_| MANAGED)?
    {
        let config = parse(&bytes).map_err(|_| MANAGED)?;
        if config.iter().any(|(key, value)| {
            key != "mcpServers" || !value.as_object().is_some_and(|servers| servers.is_empty())
        }) {
            return Err(MANAGED);
        }
    }
    let mut remote = Screen::new(Provider::Claude, Default::default(), deadline);
    let remote_config = remote
        .read(&paths.settings.join("remote-settings.json"))
        .map_err(|_| Problem::new(
            MANAGED.0,
            MANAGED.1,
            Cow::Borrowed("The Claude server-managed policy cache could not be read safely. Open Claude Code in this profile to refresh remote-settings.json, then close it before retrying."),
            None,
        ))?;
    if let Some(bytes) = &remote_config {
        classify(bytes)?;
    }
    let os = os_policy(&mut screen, fixture)?;
    screen.recheck_namespace(deadline).map_err(|_| MANAGED)?;
    remote.recheck_namespace(deadline).map_err(|_| MANAGED)?;
    // Creating an empty profile adds directory witnesses without adding a policy source.
    let remote_revision = remote_config.is_some().then(|| remote.namespace_revision());
    Ok(json!([screen.namespace_revision(), os, remote_revision]))
}

fn classify(bytes: &[u8]) -> Result<()> {
    for (name, value) in parse(bytes).map_err(|_| MANAGED)? {
        // Only settings with a known, trust-independent value shape can pass.
        let harmless = match name.as_str() {
            "showTurnDuration" | "alwaysThinkingEnabled" => value.is_boolean(),
            "managedSourcesBehavior" => matches!(value.as_str(), Some("first-wins" | "merge")),
            "wslInheritsWindowsSettings" => value.as_bool() == Some(false),
            _ => false,
        };
        if !harmless {
            return Err(MANAGED);
        }
    }
    Ok(())
}

/// The device and user preference files of the managed policy domain.
#[cfg(target_os = "macos")]
fn preference_paths(fixture: Option<&Path>) -> Result<[PathBuf; 2]> {
    let (root, account) = if let Some(fixture) = fixture {
        (fixture.join("managed-preferences"), "worker".into())
    } else {
        (
            PathBuf::from("/Library/Managed Preferences"),
            platform::account_name().ok_or(MANAGED)?,
        )
    };
    if !matches!(
        Path::new(&account)
            .components()
            .collect::<Vec<_>>()
            .as_slice(),
        [std::path::Component::Normal(_)]
    ) {
        return Err(MANAGED);
    }
    let domain = "com.anthropic.claudecode.plist";
    Ok([root.join(domain), root.join(account).join(domain)])
}

#[cfg(target_os = "macos")]
fn os_policy(screen: &mut Screen, fixture: Option<&Path>) -> Result<Value> {
    for path in preference_paths(fixture)? {
        if let Some(bytes) = screen.read_bytes(&path).map_err(|_| MANAGED)? {
            classify(&plist_json(&bytes)?)?;
        }
    }
    Ok(Value::Null)
}

#[cfg(target_os = "macos")]
fn plist_json(bytes: &[u8]) -> Result<Vec<u8>> {
    use std::{
        io::{Read, Write},
        process::{Command, Stdio},
    };

    // Pass the guarded snapshot to plutil on stdin so it cannot reopen the path.
    let mut child = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-", "--", "-"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| MANAGED)?;
    let mut input = child.stdin.take().expect("piped stdin");
    let output = child.stdout.take().expect("piped stdout");
    let mut json = Vec::new();
    let result = std::thread::scope(|scope| {
        let writer = std::thread::Builder::new()
            .spawn_scoped(scope, move || input.write_all(bytes))
            .map_err(|_| MANAGED)?;
        let read = output.take((MAX_FILE + 1) as u64).read_to_end(&mut json);
        let write = writer.join().map_err(|_| MANAGED)?;
        read.and(write).map_err(|_| MANAGED)
    });
    let status = child.wait().map_err(|_| MANAGED)?;
    result?;
    if !status.success() || json.len() > MAX_FILE {
        return Err(MANAGED);
    }
    Ok(json)
}

#[cfg(windows)]
fn os_policy(_: &mut Screen, fixture: Option<&Path>) -> Result<Value> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    if fixture.is_some() {
        return Ok(Value::Null);
    }
    // SOFTWARE\Policies is shared by the Windows registry views.
    Ok(json!([
        registry_policy(HKEY_LOCAL_MACHINE)?,
        registry_policy(HKEY_CURRENT_USER)?,
    ]))
}

#[cfg(windows)]
fn registry_settings(hive: windows_sys::Win32::System::Registry::HKEY) -> Result<Option<String>> {
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW},
    };

    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<_>>();
    let key = wide(r"SOFTWARE\Policies\ClaudeCode");
    let value = wide("Settings");
    let mut bytes = vec![0u16; MAX_FILE / 2];
    let mut size = MAX_FILE as u32;
    // SAFETY: the names are NUL terminated and the output buffer holds size bytes.
    let status = unsafe {
        RegGetValueW(
            hive,
            key.as_ptr(),
            value.as_ptr(),
            RRF_NOEXPAND | RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            std::ptr::null_mut(),
            bytes.as_mut_ptr().cast(),
            &mut size,
        )
    };
    match status {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(None),
        ERROR_SUCCESS if size >= 2 && size as usize <= MAX_FILE && size % 2 == 0 => {}
        _ => return Err(MANAGED),
    }
    registry_text(&bytes[..size as usize / 2])
        .map(Some)
        .ok_or(MANAGED)
}

/// The text of a NUL-terminated registry string value.
#[cfg(any(windows, test))]
pub(crate) fn registry_text(value: &[u16]) -> Option<String> {
    String::from_utf16(value.strip_suffix(&[0])?).ok()
}

#[cfg(windows)]
fn registry_policy(hive: windows_sys::Win32::System::Registry::HKEY) -> Result<Option<String>> {
    let Some(text) = registry_settings(hive)? else {
        return Ok(None);
    };
    classify(text.as_bytes())?;
    Ok(Some(sha256::hex(text.into_bytes())))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_policy(_: &mut Screen, fixture: Option<&Path>) -> Result<Value> {
    if hides_windows_policy(fixture) {
        return Err(MANAGED);
    }
    Ok(Value::Null)
}

/// WSL can inherit Windows-managed policy, which a Unix process cannot attest here.
#[cfg(not(any(windows, target_os = "macos")))]
fn hides_windows_policy(fixture: Option<&Path>) -> bool {
    fixture.is_none() && crate::providers::codex_app_server::trust::detect_wsl(&[]) != Some(false)
}

/// What all sources of one read may take together: bytes and entries.
pub(crate) struct Budget {
    bytes: usize,
    entries: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            bytes: MAX_TOTAL,
            entries: MAX_PATHS,
        }
    }
}

impl Budget {
    fn take(&mut self, bytes: usize) -> io::Result<()> {
        let over = || io::Error::from(io::ErrorKind::InvalidData);
        self.entries = self.entries.checked_sub(1).ok_or_else(over)?;
        self.bytes = self.bytes.checked_sub(bytes).ok_or_else(over)?;
        Ok(())
    }
}

/// Every managed settings source that applies to `profile` as a JSON document,
/// read without the trust screen's judgment of its keys. An error means a
/// source exists, or may exist, that could not be read.
pub(crate) fn managed_sources(
    profile: &Path,
    fixture: Option<&Path>,
    budget: &mut Budget,
) -> io::Result<Vec<Vec<u8>>> {
    let unread = || io::Error::from(io::ErrorKind::PermissionDenied);
    #[cfg(not(any(windows, target_os = "macos")))]
    if hides_windows_policy(fixture) {
        return Err(unread());
    }
    let root = Sources(fixture.map(|root| root.join("policy")))
        .root()
        .ok_or_else(unread)?;
    let mut paths = vec![
        root.join("managed-settings.json"),
        profile.join("remote-settings.json"),
    ];
    let fragments = root.join("managed-settings.d");
    paths.extend(json_entries(&fragments, || true)?);
    // A dangling link lists like an absent folder.
    if fragments.symlink_metadata().is_ok() && fragments.metadata().is_err() {
        return Err(unread());
    }
    let mut documents = Vec::new();
    for path in paths {
        documents.extend(read_document(&path, budget)?);
    }
    #[cfg(target_os = "macos")]
    for path in preference_paths(fixture).map_err(|_| unread())? {
        if let Some(list) = read_document(&path, budget)? {
            let json = plist_json(&list).map_err(|_| unread())?;
            budget.take(json.len())?;
            documents.push(json);
        }
    }
    #[cfg(windows)]
    if fixture.is_none() {
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
        for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
            if let Some(text) = registry_settings(hive).map_err(|_| unread())? {
                budget.take(text.len())?;
                documents.push(text.into_bytes());
            }
        }
    }
    Ok(documents)
}

/// One bounded settings file as the CLI would read it, None when nothing is
/// there. An empty file and a dangling link are errors. Links are followed;
/// owner and mode are not judged.
pub(crate) fn read_document(path: &Path, budget: &mut Budget) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read;

    match path.symlink_metadata() {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut bytes = Vec::new();
    if std::fs::metadata(path)?.is_file() {
        std::fs::File::open(path)?
            .take(MAX_FILE.min(budget.bytes) as u64 + 1)
            .read_to_end(&mut bytes)?;
    }
    if bytes.is_empty() || bytes.len() > MAX_FILE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    budget.take(bytes.len())?;
    Ok(Some(bytes))
}
