//! CLI discovery: absolute PATH entries first, then known install layouts.
//!
//! Discovery reads a trusted environment (PATH, HOME and install roots) that
//! stays separate from the sanitized environment every probe and run gets.
//! The search is a pure function of that environment and a [`Host`], so the
//! conformance suite can simulate any platform layout.

#[cfg(debug_assertions)]
use crate::base::hooks;
use crate::system::platform::{self, Environment, Platform};
use crate::providers::Provider;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

const MAX_WINGET_PACKAGES: usize = 16;
const MAC_BUNDLE_ENTRIES: [&str; 3] = [
    "codex-cli/bin/codex",
    "codex-cli/CodexCLI.app/Contents/MacOS/codex",
    "codex",
];

/// The host facts discovery depends on.
#[derive(Clone, Debug)]
pub struct Host {
    pub platform: Platform,
    /// `x64` or `arm64`; other machines have no npm payload.
    pub machine: String,
    /// Fixed system binary directories searched after the user locations.
    pub system_bin_dirs: Vec<PathBuf>,
    /// The macOS system applications directory.
    pub mac_applications: PathBuf,
}

impl Host {
    /// The running host. Test builds can redirect the fixed roots.
    pub fn current(platform: Platform) -> Self {
        let defaults: &[&str] = match platform {
            Platform::Darwin => &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"],
            Platform::Linux => &[
                "/home/linuxbrew/.linuxbrew/bin",
                "/usr/local/bin",
                "/usr/bin",
                "/bin",
            ],
            Platform::Win32 => &[],
        };
        let system_bin_dirs = defaults.iter().map(PathBuf::from).collect();
        let mac_applications = PathBuf::from("/Applications");
        #[cfg(debug_assertions)]
        let system_bin_dirs = hooks::get(hooks::SYSTEM_BIN_DIRS).map_or(system_bin_dirs, |value| {
            std::env::split_paths(&value)
                .filter(|path| !path.as_os_str().is_empty())
                .collect()
        });
        #[cfg(debug_assertions)]
        let mac_applications =
            hooks::get(hooks::APPLICATIONS).map_or(mac_applications, PathBuf::from);
        Self {
            platform,
            machine: platform::machine().to_owned(),
            system_bin_dirs,
            mac_applications,
        }
    }

    fn npm_target(&self) -> Option<&'static str> {
        Some(match (self.platform, self.machine.as_str()) {
            (Platform::Darwin, "arm64") => "aarch64-apple-darwin",
            (Platform::Linux, "x64") => "x86_64-unknown-linux-musl",
            (Platform::Linux, "arm64") => "aarch64-unknown-linux-musl",
            (Platform::Win32, "x64") => "x86_64-pc-windows-msvc",
            (Platform::Win32, "arm64") => "aarch64-pc-windows-msvc",
            _ => return None,
        })
    }
}

fn absolute_path(value: Option<&OsStr>) -> Option<PathBuf> {
    let value = value.filter(|value| !value.is_empty())?;
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

/// Keep the first occurrence of each path.
fn unique(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    paths
        .into_iter()
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

struct Search<'a> {
    provider: Provider,
    host: &'a Host,
    target: Option<&'static str>,
    names: Vec<String>,
    out: Vec<PathBuf>,
}

impl Search<'_> {
    fn binary_names(provider: Provider, host: &Host, target: Option<&str>) -> Vec<String> {
        let suffix = if host.platform == Platform::Win32 {
            ".exe"
        } else {
            ""
        };
        let name = format!("{}{suffix}", provider.name());
        match (provider, target) {
            (Provider::Codex, Some(target)) => vec![name, format!("codex-{target}{suffix}")],
            _ => vec![name],
        }
    }

    fn names_in(&mut self, directory: &Path) {
        for name in &self.names {
            self.out.push(directory.join(name));
        }
    }

    fn winget(&mut self, root: &Path) {
        self.out.push(root.join("Links").join(&self.names[0]));
        let package = match self.provider {
            Provider::Codex => "OpenAI.Codex_",
            Provider::Claude => "Anthropic.ClaudeCode_",
        };
        // A machine-wide package directory can be inaccessible to this worker.
        let Ok(entries) = std::fs::read_dir(root.join("Packages")) else {
            return;
        };
        let mut matches: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(package))
            .map(|entry| entry.path())
            .take(MAX_WINGET_PACKAGES)
            .collect();
        matches.sort();
        for directory in matches {
            self.names_in(&directory);
        }
    }

    fn npm(&mut self, modules: &Path) {
        match self.provider {
            // The npm installer uses this filename on POSIX as well as Windows.
            Provider::Claude => self.out.push(
                modules
                    .join("@anthropic-ai")
                    .join("claude-code")
                    .join("bin")
                    .join("claude.exe"),
            ),
            Provider::Codex => {
                let Some(target) = self.target else { return };
                let scope = modules.join("@openai");
                let package = scope.join("codex");
                let payload = format!("codex-{}-{}", self.host.platform.name(), self.host.machine);
                for directory in [
                    package.join("node_modules").join("@openai").join(&payload),
                    scope.join(&payload),
                    package,
                ] {
                    self.out.push(
                        directory
                            .join("vendor")
                            .join(target)
                            .join("bin")
                            .join(&self.names[0]),
                    );
                }
            }
        }
    }

    fn npm_modules(&self, bin_dir: &Path) -> PathBuf {
        if self.host.platform == Platform::Win32 {
            bin_dir.join("node_modules")
        } else {
            bin_dir
                .parent()
                .unwrap_or(bin_dir)
                .join("lib")
                .join("node_modules")
        }
    }
}

/// The folders installers put binaries in, outside `PATH`.
fn binary_directories(
    provider: Provider,
    host: &Host,
    env: &Environment,
    home: Option<&PathBuf>,
) -> Vec<PathBuf> {
    let windows = host.platform == Platform::Win32;
    let get = |key: &str| env.get(OsStr::new(key)).map(OsString::as_os_str);
    let mut bin_dirs = Vec::new();
    if let Some(home) = home {
        bin_dirs.extend([home.join(".local").join("bin"), home.join("bin")]);
    }
    if provider == Provider::Codex
        && let Some(install) = absolute_path(get("CODEX_INSTALL_DIR"))
    {
        bin_dirs.push(install);
    }
    if !windows {
        if let Some(brew) = absolute_path(get("HOMEBREW_PREFIX")) {
            bin_dirs.push(brew.join("bin"));
        }
        if host.platform == Platform::Linux
            && let Some(home) = home
        {
            bin_dirs.push(home.join(".linuxbrew").join("bin"));
        }
        bin_dirs.extend(host.system_bin_dirs.iter().cloned());
    } else if provider == Provider::Codex
        && let Some(local) = absolute_path(get("LOCALAPPDATA"))
    {
        bin_dirs.push(
            local
                .join("Programs")
                .join("OpenAI")
                .join("Codex")
                .join("bin"),
        );
    }
    unique(bin_dirs)
}

/// The Codex binaries the desktop apps of macOS carry.
fn mac_app_binaries(host: &Host, home: Option<&PathBuf>) -> Vec<PathBuf> {
    let mut applications = vec![host.mac_applications.clone()];
    if let Some(home) = home {
        applications.push(home.join("Applications"));
    }
    let mut out = Vec::new();
    for directory in applications {
        for app in ["ChatGPT.app", "Codex.app"] {
            for entry in MAC_BUNDLE_ENTRIES {
                out.push(
                    directory
                        .join(app)
                        .join("Contents")
                        .join("Resources")
                        .join(entry),
                );
            }
        }
    }
    out
}

/// Candidate paths in search order, before resolution.
fn candidate_paths(provider: Provider, env: &Environment, host: &Host) -> Vec<PathBuf> {
    let windows = host.platform == Platform::Win32;
    let target = host.npm_target();
    let mut search = Search {
        provider,
        host,
        target,
        names: Search::binary_names(provider, host, target),
        out: Vec::new(),
    };
    let get = |key: &str| env.get(OsStr::new(key)).map(OsString::as_os_str);
    let home = absolute_path(get(if windows { "USERPROFILE" } else { "HOME" }));
    let path_dirs = unique(
        get("PATH")
            .into_iter()
            .flat_map(platform::split_list)
            .filter_map(|entry| {
                absolute_path(Some(if windows {
                    platform::trim_quotes(entry)
                } else {
                    entry
                }))
            }),
    );
    for directory in &path_dirs {
        search.names_in(directory);
    }
    for directory in &path_dirs {
        let modules = search.npm_modules(directory);
        search.npm(&modules);
    }

    let bin_dirs = binary_directories(provider, host, env, home.as_ref());
    for directory in &bin_dirs {
        search.names_in(directory);
    }

    if provider == Provider::Codex
        && let Some(home) = &home
    {
        let standalone = home
            .join(".codex")
            .join("packages")
            .join("standalone")
            .join("current");
        search
            .out
            .push(standalone.join("bin").join(&search.names[0]));
        search.out.push(standalone.join(&search.names[0]));
    }

    if windows {
        if let Some(local) = absolute_path(get("LOCALAPPDATA")) {
            search.winget(&local.join("Microsoft").join("WinGet"));
        }
        for key in ["PROGRAMFILES", "PROGRAMW6432"] {
            if let Some(program_files) = absolute_path(get(key)) {
                search.winget(&program_files.join("WinGet"));
            }
        }
    }

    if host.platform == Platform::Darwin && provider == Provider::Codex {
        search.out.extend(mac_app_binaries(host, home.as_ref()));
    }

    let mut modules_dirs: Vec<PathBuf> = bin_dirs
        .iter()
        .map(|directory| search.npm_modules(directory))
        .collect();
    if let Some(prefix) = absolute_path(get("NPM_CONFIG_PREFIX")) {
        modules_dirs.push(if windows {
            prefix.join("node_modules")
        } else {
            prefix.join("lib").join("node_modules")
        });
    }
    if windows && let Some(app_data) = absolute_path(get("APPDATA")) {
        modules_dirs.push(app_data.join("npm").join("node_modules"));
    }
    for modules in unique(modules_dirs) {
        search.npm(&modules);
    }
    search.out
}

#[cfg(unix)]
pub(in crate::install) fn executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: access reads a NUL-terminated path and has no other effects.
    unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(not(unix))]
pub(in crate::install) fn executable(_path: &Path) -> bool {
    true
}

/// Resolved, existing launchers in search order, without duplicates.
pub fn candidates(provider: Provider, env: &Environment, host: &Host) -> Vec<PathBuf> {
    launchers(provider, env, host)
        .into_iter()
        .map(|(_, binary)| binary)
        .collect()
}

/// Each candidate's launcher path together with the file it resolves to.
type Launchers = Vec<(PathBuf, PathBuf)>;

fn launchers(provider: Provider, env: &Environment, host: &Host) -> Launchers {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for path in candidate_paths(provider, env, host) {
        let Ok(binary) = platform::resolve(&path) else {
            continue;
        };
        if seen.contains(&binary) || !binary.is_file() {
            continue;
        }
        let usable = if host.platform == Platform::Win32 {
            binary
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        } else {
            executable(&binary)
        };
        if !usable {
            continue;
        }
        seen.insert(binary.clone());
        found.push((path, binary));
    }
    found
}

/// Discovery on the running host with the core's own trusted environment.
pub fn host_candidates(provider: Provider, platform: Platform) -> Vec<PathBuf> {
    host_launchers(provider, platform)
        .into_iter()
        .map(|(_, binary)| binary)
        .collect()
}

/// [`host_candidates`] with the launcher path that found each file.
pub(crate) fn host_launchers(provider: Provider, platform: Platform) -> Launchers {
    let found = find_on_host(provider, platform);
    #[cfg(debug_assertions)]
    let found = {
        let (kept, dropped) = confined(found);
        for _ in dropped {
            eprintln!("{}", hooks::ESCAPE_MARKER);
        }
        kept
    };
    found
}

fn find_on_host(provider: Provider, platform: Platform) -> Launchers {
    launchers(provider, &platform::environment(), &Host::current(platform))
}

/// Resolved discovery candidates whose first launcher belongs to a known package manager.
#[cfg(target_os = "macos")]
pub(crate) fn macos_package_candidates(
    provider: Provider,
    env: &Environment,
    host: &Host,
) -> HashSet<PathBuf> {
    let package_bins: Vec<_> = [
        ("HOMEBREW_PREFIX", "bin"),
        ("VOLTA_HOME", "bin"),
        ("PNPM_HOME", ""),
    ]
    .into_iter()
    .filter_map(|(name, bin)| {
        absolute_path(env.get(OsStr::new(name)).map(OsString::as_os_str))
            .map(|prefix| prefix.join(bin))
    })
    .collect();
    let package_path = |path: &Path| {
        path.components().any(|component| {
            matches!(
                component.as_os_str().to_str(),
                Some("Caskroom" | "Cellar" | "node_modules" | ".pnpm" | ".volta")
            )
        })
    };
    let mut seen = HashSet::new();
    candidate_paths(provider, env, host)
        .into_iter()
        .filter_map(|path| {
            let binary = platform::resolve(&path).ok()?;
            (binary.is_file()
                && executable(&binary)
                && seen.insert(binary.clone())
                && (path.starts_with("/opt/homebrew/bin")
                    || package_bins.iter().any(|bin| path.starts_with(bin))
                    || package_path(&path)
                    || package_path(&binary)))
            .then_some(binary)
        })
        .collect()
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn macos_package_installations_are_detected_without_running_them() {
    use std::os::unix::fs::PermissionsExt;
    let home = platform::TemporaryDirectory::new().unwrap();
    let bin = home.path().join("bin");
    let cask = home.path().join("Caskroom/codex/current/codex");
    let npm = home
        .path()
        .join(".local/lib/node_modules/@openai/codex/vendor/aarch64-apple-darwin/bin/codex");
    let env = Environment::from([
        ("HOME".into(), home.path().as_os_str().into()),
        ("PATH".into(), bin.as_os_str().into()),
    ]);
    let host = Host {
        platform: Platform::Darwin,
        machine: "arm64".into(),
        system_bin_dirs: vec![],
        mac_applications: home.path().join("Applications"),
    };
    let provider = Provider::Codex;
    assert!(macos_package_candidates(provider, &env, &host).is_empty());
    std::fs::create_dir(&bin).unwrap();
    std::fs::create_dir_all(cask.parent().unwrap()).unwrap();
    std::fs::write(&cask, b"cask").unwrap();
    std::fs::set_permissions(&cask, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&cask, bin.join("codex")).unwrap();
    assert!(macos_package_candidates(provider, &env, &host).contains(&cask));
    std::fs::remove_file(bin.join("codex")).unwrap();
    std::fs::create_dir_all(npm.parent().unwrap()).unwrap();
    std::fs::write(&npm, b"npm").unwrap();
    std::fs::set_permissions(&npm, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(macos_package_candidates(provider, &env, &host).contains(&npm));
}

/// Host discovery split by the [`hooks::CONFINE`] guard into the candidates
/// kept and those dropped for lying outside the confinement root.
#[cfg(debug_assertions)]
fn confined(found: Launchers) -> (Launchers, Launchers) {
    match hooks::get(hooks::CONFINE) {
        Some(root) => {
            let root = PathBuf::from(root);
            found
                .into_iter()
                .partition(|(_, binary)| binary.starts_with(&root))
        }
        None => (found, Vec::new()),
    }
}

/// The debug-only discovery probe (`--test-discover <provider>`): host
/// discovery and its confinement guard as JSON, without launching anything.
///
/// The SDK conformance runners call it before any case that leaves a
/// provider to discovery, to prove the hooks confine this core.
#[cfg(debug_assertions)]
pub fn probe(provider: Provider, platform: Platform) -> String {
    let (kept, dropped) = confined(find_on_host(provider, platform));
    let names = |paths: Launchers| -> Vec<String> {
        paths
            .iter()
            .map(|(_, path)| path.to_string_lossy().into_owned())
            .collect()
    };
    serde_json::json!({
        "provider": provider.name(),
        "kept": names(kept),
        "dropped": names(dropped),
    })
    .to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn path_entries_that_are_not_utf8_are_searched() {
        use std::os::unix::ffi::OsStrExt;
        let odd = OsStr::from_bytes(b"/opt/caf\xe9/bin");
        let mut path = odd.to_os_string();
        path.push(":/usr/bin");
        let env: Environment = [("PATH".into(), path)].into();
        let host = Host {
            platform: Platform::Linux,
            machine: "x64".to_owned(),
            system_bin_dirs: Vec::new(),
            mac_applications: PathBuf::from("/Applications"),
        };
        let found = candidate_paths(Provider::Claude, &env, &host);
        let expected = [Path::new(odd).join("claude"), "/usr/bin/claude".into()];
        assert_eq!(found[..2], expected);
    }
}
