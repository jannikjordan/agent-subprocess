use super::*;
use crate::screening::user_cli::screen::{MAX_FILE, MAX_PATHS, MAX_TOTAL, claude::parse, json_entries};
use crate::providers::claude_session::configured::Sources;
#[cfg(target_os = "macos")]
use crate::base::failure::Failure;
use std::io;

// https://code.claude.com/docs/en/managed-settings
// https://code.claude.com/docs/en/server-managed-settings#fetch-and-caching-behavior
/// Preference files with their JSON form, converted before the synchronous
/// screen reads them.
pub(super) type Converted = Vec<(Vec<u8>, Vec<u8>)>;

#[cfg(target_os = "macos")]
pub(super) async fn convert_preferences(
    fixture: Option<&Path>,
    deadline: Instant,
) -> Result<Converted> {
    // The caller's cancel must not end the readback after a commit, so the
    // conversion is bounded by its deadline alone. The transaction checks for
    // a cancel before it dispatches.
    let (_handle, stop) = crate::system::process::stop_channel();
    let mut screen = Screen::new(Provider::Claude, Default::default(), deadline);
    let mut converted = Converted::new();
    for path in preference_paths(fixture)? {
        if let Some(list) = screen.read_bytes(&path).map_err(|_| MANAGED)? {
            match plist_json(list.clone(), &stop, deadline).await {
                Ok(json) => converted.push((list, json)),
                Err(_) => {
                    stopped(&stop, deadline)?;
                    return Err(MANAGED);
                }
            }
        }
    }
    Ok(converted)
}

pub(super) fn attest(
    paths: &Paths,
    fixture: Option<&Path>,
    converted: &Converted,
) -> Result<Value> {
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
    let os = os_policy(&mut screen, fixture, converted)?;
    screen.recheck_namespace(deadline).map_err(|_| MANAGED)?;
    remote.recheck_namespace(deadline).map_err(|_| MANAGED)?;
    // Creating an empty profile adds directory witnesses without adding a policy source.
    let remote_revision = remote_config.is_some().then(|| remote.namespace_revision());
    Ok(json!([screen.namespace_revision(), os, remote_revision]))
}

fn classify(bytes: &[u8]) -> Result<()> {
    for (name, value) in parse(bytes).map_err(|_| MANAGED)? {
        if !harmless_setting(&name, &value) {
            return Err(MANAGED);
        }
    }
    Ok(())
}

/// Only settings with a known, trust-independent value shape are harmless.
pub(crate) fn harmless_setting(name: &str, value: &Value) -> bool {
    match name {
        "showTurnDuration" | "alwaysThinkingEnabled" => value.is_boolean(),
        "managedSourcesBehavior" => matches!(value.as_str(), Some("first-wins" | "merge")),
        "wslInheritsWindowsSettings" => value.as_bool() == Some(false),
        _ => false,
    }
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
fn os_policy(screen: &mut Screen, fixture: Option<&Path>, converted: &Converted) -> Result<Value> {
    for path in preference_paths(fixture)? {
        if let Some(bytes) = screen.read_bytes(&path).map_err(|_| MANAGED)? {
            // A list that changed since its conversion has no JSON form.
            let (_, json) = converted
                .iter()
                .find(|(list, _)| *list == bytes)
                .ok_or(MANAGED)?;
            classify(json)?;
        }
    }
    Ok(Value::Null)
}

/// A property list as JSON of at most [`MAX_FILE`] bytes, converted by the
/// system tool in the contained process tree. The list goes to its stdin, so
/// the tool never reopens a path.
#[cfg(target_os = "macos")]
pub(crate) async fn plist_json(
    input: Vec<u8>,
    stop: &Stop,
    deadline: Instant,
) -> std::result::Result<Vec<u8>, Failure> {
    use crate::system::process::{self, Invocation, RecordMode, Reply};

    let failed = Failure::preferences_unreadable;
    let argv = ["/usr/bin/plutil", "-convert", "json", "-o", "-", "--", "-"].map(Into::into);
    let mut json = Vec::new();
    let exit = process::run_child_in(
        (Invocation {
            argv: &argv,
            cwd: Path::new("/"),
            input,
            interactive: false,
            records: RecordMode::Text,
            label: hook_label!("plist-convert"),
        }, process::StartGate::outside_local_only()),
        &mut |record: &[u8]| {
            if json.len() + record.len() > MAX_FILE {
                return Err(failed());
            }
            json.extend_from_slice(record);
            Ok(Reply::Nothing)
        },
        stop,
        deadline,
        None::<&mut fn()>,
        Vec::new(),
        std::convert::identity,
    )
    .await;
    process::settle_orphans(deadline).await?;
    let exit = exit
        .and_then(|exit| exit.complete())
        .map_err(|error| error.into_failure())?;
    if exit.code != 0 {
        return Err(failed());
    }
    Ok(json)
}

#[cfg(windows)]
fn os_policy(
    _: &mut Screen,
    fixture: Option<&Path>,
    _: &Converted,
) -> Result<Value> {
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
fn os_policy(
    _: &mut Screen,
    fixture: Option<&Path>,
    _: &Converted,
) -> Result<Value> {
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
    pub(crate) fn take(&mut self, bytes: usize) -> io::Result<()> {
        let over = || io::Error::from(io::ErrorKind::InvalidData);
        self.entries = self.entries.checked_sub(1).ok_or_else(over)?;
        self.bytes = self.bytes.checked_sub(bytes).ok_or_else(over)?;
        Ok(())
    }
}

/// The managed sources that apply to one profile, unjudged.
pub(crate) struct ManagedSources {
    /// JSON settings documents.
    pub(crate) documents: Vec<Vec<u8>>,
    /// Preference files, still in their property list form.
    #[cfg(target_os = "macos")]
    pub(crate) preferences: Vec<Vec<u8>>,
}

/// Every managed settings source that applies to `profile`, read without the trust screen's judgment of its keys. An error means a
/// source exists, or may exist, that could not be read.
pub(crate) fn managed_sources(
    profile: &Path,
    fixture: Option<&Path>,
    budget: &mut Budget,
) -> io::Result<ManagedSources> {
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
    let mut preferences = Vec::new();
    #[cfg(target_os = "macos")]
    for path in preference_paths(fixture).map_err(|_| unread())? {
        preferences.extend(read_document(&path, budget)?);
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
    Ok(ManagedSources {
        documents,
        #[cfg(target_os = "macos")]
        preferences,
    })
}

/// What "local calls only" judges before a Claude process starts. The screen
/// holds a witness of every file and folder that was read, absent ones too.
pub(crate) struct LocalSources {
    pub(crate) screen: Screen,
    pub(crate) cache: Option<Vec<u8>>,
    /// Whether this computer has a `managed-mcp.json`.
    pub(crate) servers: bool,
    pub(crate) managed: ManagedSources,
    /// The Windows registry values, which no witness covers.
    pub(crate) registry: Vec<String>,
}

/// Read every source once, without following a link.
pub(crate) fn local_sources(
    profile: &Path,
    fixture: Option<&Path>,
    deadline: Instant,
) -> std::result::Result<LocalSources, crate::base::failure::Failure> {
    let unread = || crate::screening::user_cli::screen::refusal(
        Provider::Claude,
        crate::screening::user_cli::screen::Refusal::Unsafe,
    );
    let root = Sources(fixture.map(|root| root.join("policy"))).root().ok_or_else(unread)?;
    let mut screen = Screen::new(Provider::Claude, Default::default(), deadline);
    let cache = screen.read(&profile.join("remote-settings.json"))?;
    let servers = screen.read(&root.join("managed-mcp.json"))?.is_some();
    let mut paths = vec![root.join("managed-settings.json")];
    paths.extend(screen.json_directory(&root.join("managed-settings.d"))?);
    let mut documents = Vec::new();
    for path in paths {
        documents.extend(screen.read(&path)?);
    }
    #[cfg(target_os = "macos")]
    let mut preferences = Vec::new();
    #[cfg(target_os = "macos")]
    for path in preference_paths(fixture).map_err(|_| unread())? {
        preferences.extend(screen.read_bytes(&path)?);
    }
    let registry = registry_documents(fixture).map_err(|_| unread())?;
    documents.extend(registry.iter().map(|text| text.clone().into_bytes()));
    let managed = ManagedSources {
        documents,
        #[cfg(target_os = "macos")]
        preferences,
    };
    Ok(LocalSources { screen, cache, servers, managed, registry })
}

/// The managed settings in the Windows registry, none elsewhere or in a test.
pub(crate) fn registry_documents(fixture: Option<&Path>) -> io::Result<Vec<String>> {
    #[cfg(windows)]
    if fixture.is_none() {
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
        let mut documents = Vec::new();
        for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
            documents.extend(registry_settings(hive).map_err(|_| io::ErrorKind::InvalidData)?);
        }
        return Ok(documents);
    }
    let _ = fixture;
    Ok(Vec::new())
}

/// Where a test lays out the managed sources, None on a real computer.
pub(crate) fn managed_fixture() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    let fixture = crate::base::hooks::get(crate::base::hooks::CONFINE).map(PathBuf::from);
    #[cfg(not(debug_assertions))]
    let fixture = None;
    fixture
}

/// The documents of `managed` with each preference list in its JSON form,
/// None when they exceed the budget.
pub(crate) async fn managed_documents(
    managed: ManagedSources,
    budget: Budget,
    stop: &Stop,
    deadline: Instant,
) -> std::result::Result<Option<Vec<Vec<u8>>>, crate::base::failure::Failure> {
    #[cfg(target_os = "macos")]
    {
        // Converted here, so a stop returns only after the tool is gone.
        let (mut documents, mut budget) = (managed.documents, budget);
        for list in managed.preferences {
            let json = plist_json(list, stop, deadline).await?;
            if budget.take(json.len()).is_err() {
                return Ok(None);
            }
            documents.push(json);
        }
        Ok(Some(documents))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (budget, stop, deadline);
        Ok(Some(managed.documents))
    }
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
