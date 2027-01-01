//! The contained probes and destination checks that install and update share.

use crate::system::policy::LocalOnly;
use crate::system::process::StartGate;
use super::transport;
use crate::base::failure::{Error, Failure};
use crate::system::platform;
use crate::system::process::{self, Invocation, RecordMode, Reply, Spec, Stop};
use crate::providers::Provider;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use tokio::time::Instant;

#[cfg(unix)]
pub(super) const CURL: &str = "/usr/bin/curl";
#[cfg(target_os = "linux")]
pub(super) const SHA256SUM: &str = "/usr/bin/sha256sum";
#[cfg(target_os = "macos")]
pub(super) const SHA256SUM: &str = "/usr/bin/shasum";
#[cfg(unix)]
pub(super) const SYSTEM_PATH: &str = "/usr/bin:/bin";
const PROXY_NAMES: &[&str] = &[
    "http_proxy",
    "HTTP_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
];

/// A tool in the Windows system directory, never one found through PATH.
#[cfg(windows)]
pub(super) fn system_tool(name: &str) -> PathBuf {
    use windows_sys::Win32::UI::Shell::FOLDERID_System;
    platform::known_folder(&FOLDERID_System)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32"))
        .join(name)
}

pub(super) fn curl() -> OsString {
    #[cfg(unix)]
    return CURL.into();
    #[cfg(windows)]
    system_tool("curl.exe").into_os_string()
}

#[cfg(unix)]
pub(super) fn environment(home: &Path) -> Vec<(OsString, OsString)> {
    let mut env = vec![
        ("HOME".into(), home.as_os_str().into()),
        ("PATH".into(), SYSTEM_PATH.into()),
        ("LC_ALL".into(), "C".into()),
        ("DO_NOT_TRACK".into(), "1".into()),
    ];
    env.extend(proxies(PROXY_NAMES.iter()));
    env
}

#[cfg(windows)]
pub(super) fn environment(home: &Path) -> Vec<(OsString, OsString)> {
    use windows_sys::Win32::UI::Shell::FOLDERID_Windows;
    let mut env: Vec<(OsString, OsString)> = vec![
        ("USERPROFILE".into(), home.as_os_str().into()),
        ("PATH".into(), system_tool("").into_os_string()),
        ("NoDefaultCurrentDirectoryInExePath".into(), "1".into()),
        ("DO_NOT_TRACK".into(), "1".into()),
    ];
    if let Some(root) = platform::known_folder(&FOLDERID_Windows) {
        env.push(("SystemRoot".into(), root.into_os_string()));
    }
    platform::set_system_drive(&mut env);
    // Windows names ignore case, so each proxy is passed once.
    env.extend(proxies(PROXY_NAMES.iter().step_by(2)));
    env
}

/// The proxies of the host, for a process that gets a closed environment.
pub(super) fn host_proxies() -> impl Iterator<Item = (OsString, OsString)> {
    proxies(PROXY_NAMES.iter().step_by(if cfg!(windows) { 2 } else { 1 }))
}

fn proxies<'a>(
    names: impl Iterator<Item = &'a &'a str>,
) -> impl Iterator<Item = (OsString, OsString)> {
    names.filter_map(|name| std::env::var_os(name).map(|value| (OsString::from(name), value)))
}

pub(super) fn failure(code: &'static str) -> Failure {
    Failure::new(
        code,
        match code {
            "installer_busy" => "An installer already holds the account's installation claim.",
            "installer_no_change" => "The installer left the qualified destination unchanged.",
            "installer_execution_failed" => "The official installer did not complete successfully.",
            "installer_selection_mismatch" => {
                "Use the verified destination as an explicit executable."
            }
            _ => "The official install destination could not be verified.",
        },
    )
}

/// A refusal of the host, with the reason the inventory reports.
pub(super) fn prerequisite(reason: &'static str, message: &'static str) -> Failure {
    Failure::new("installer_unavailable", message).with_reason(reason)
}

/// The curl an install on this host needs, probed from `cwd`.
#[cfg(any(target_os = "linux", windows))]
pub(super) async fn require_host_curl(
    cwd: &Path,
    home: &Path,
    (stop, deadline, local_only): (&Stop, Instant, LocalOnly),
) -> Result<(), Failure> {
    let ctx = Context {
        cwd,
        env: environment(home),
        stop,
        deadline,
        local_only,
    };
    ctx.require_bounded_curl(prerequisite(
        "missing_prerequisite",
        "The host needs curl 8.4 or newer.",
    ))
    .await
}

pub(super) fn destination_failure() -> Failure {
    failure("installer_verification_failed")
}

pub(super) fn safe_error(error: Error, fallback: Failure) -> Failure {
    stage_failure(error.into_failure(), fallback)
}

/// The one precedence rule of a stage: a cancel, a timeout, an unsafe cleanup
/// and a refusal of "local calls only" keep their code, every other error
/// becomes `fallback`.
pub(super) fn stage_failure(error: Failure, fallback: Failure) -> Failure {
    match error.code {
        "cancelled" | "timeout" | "auth_cleanup_unsafe" | "local_only_refused" => error,
        _ => fallback,
    }
}

/// Filesystem work of one stage, off the runtime, that a cancel or the
/// deadline leaves behind.
pub(in crate::install) async fn bounded<T: Send + 'static>(
    stage: &'static str,
    stop: &Stop,
    deadline: Instant,
    work: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    let task = process::bounded_fs(
        stage,
        deadline,
        "The install destination lookup did not finish.",
        work,
    );
    process::before_stop(task, stop, deadline)
        .await?
        .map_err(Error::into_failure)
}

/// Run a vendor installer or updater with null stdio in the contained tree.
/// `gate` decides about the start.
pub(super) async fn vendor_command(
    spec: Spec,
    gate: StartGate,
    (stop, deadline): (&Stop, Instant),
) -> Result<(), Failure> {
    #[cfg(target_os = "macos")]
    let progress = process::AuthProgress::QuietObserved;
    #[cfg(not(target_os = "macos"))]
    let progress = process::AuthProgress::Quiet;
    process::run_auth_command((spec, gate), stop, deadline, progress)
        .await
        .map_err(|error| safe_error(error, failure("installer_execution_failed")))
}

// Debug fixtures use an isolated account and the real downloader, with every
// host routed to loopback. Shipped cores have no fixture transport.
pub(super) fn fixture() -> Option<(PathBuf, u16)> {
    #[cfg(debug_assertions)]
    {
        let root = crate::base::hooks::get(crate::base::hooks::CONFINE)
            .and_then(|path| platform::resolve(Path::new(&path)).ok())?;
        let port = crate::base::hooks::get("AGENT_SUBPROCESS_CORE_TEST_INSTALL_PORT")?
            .to_str()?
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)?;
        Some((root, port))
    }
    #[cfg(not(debug_assertions))]
    None
}

/// HTTPS only. A debug fixture can ask for plain HTTP, because the Windows
/// downloader does not trust a certificate made for one test.
fn transport_of(url: &str) -> (String, &'static str) {
    #[cfg(debug_assertions)]
    if fixture().is_some() && crate::base::hooks::enabled("AGENT_SUBPROCESS_CORE_TEST_INSTALL_PLAIN") {
        return (url.replacen("https://", "http://", 1), "=http");
    }
    (url.to_owned(), "=https")
}

fn fixture_curl_args() -> Vec<OsString> {
    let Some((root, port)) = fixture() else {
        return Vec::new();
    };
    let mut args = vec!["--connect-to".into(), format!("::127.0.0.1:{port}").into()];
    let ca = root.join("installer-ca.pem");
    if ca.is_file() {
        args.extend([OsString::from("--cacert"), ca.into_os_string()]);
    }
    args
}

/// macOS Bash counts KiB. Older curl checks --max-filesize only when it knows
/// the length up front.
#[cfg(target_os = "macos")]
pub(super) fn macos_file_limit(argv: Vec<OsString>) -> Vec<OsString> {
    process::command(
        &[
            "/bin/bash".into(),
            "-c".into(),
            "ulimit -f \"$1\" && shift && exec \"$@\"".into(),
            "installer-download".into(),
            (transport::MAX_BYTES / 1024).to_string().into(),
        ],
        argv,
    )
}

#[cfg(any(target_os = "linux", windows, test))]
pub(super) fn curl_can_bound_streams(version: &str) -> bool {
    // Older curl only enforces --max-filesize when the size is known up front.
    let Some(token) = version
        .strip_prefix("curl ")
        .and_then(|rest| rest.split_whitespace().next())
    else {
        return false;
    };
    let mut numbers = token.split('.').map(str::parse::<u32>);
    matches!((numbers.next(), numbers.next()), (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= (8, 4))
}

pub(super) struct Context<'a> {
    pub(super) cwd: &'a Path,
    pub(super) env: Vec<(OsString, OsString)>,
    pub(super) stop: &'a Stop,
    pub(super) deadline: Instant,
    pub(super) local_only: LocalOnly,
}

impl Context<'_> {
    pub(super) async fn capture(
        &self,
        argv: &[OsString],
        fallback: Failure,
    ) -> Result<String, Failure> {
        self.capture_line(argv, fallback, |_| true, hook_label!("installer-probe"))
            .await
    }

    /// Run a probe and return the one line `keep` accepts from its output.
    async fn capture_line(
        &self,
        argv: &[OsString],
        fallback: Failure,
        keep: fn(&[u8]) -> bool,
        label: &'static str,
    ) -> Result<String, Failure> {
        let mut line = None;
        let output = process::run_child_in(
            (Invocation {
                argv,
                cwd: self.cwd,
                input: vec![],
                interactive: false,
                records: RecordMode::Text,
                label,
            // curl and the hash tool are fixed system tools.
            }, StartGate::not_a_provider()),
            &mut |record: &[u8]| {
                if !keep(record)
                    || line.is_some() && argv.get(2).is_some_and(|arg| arg == "--version")
                {
                    return Ok(Reply::Nothing);
                }
                if line.is_some() || record.len() > 4096 {
                    return Err(fallback.clone());
                }
                line = Some(
                    std::str::from_utf8(record)
                        .map_err(|_| fallback.clone())?
                        .to_owned(),
                );
                Ok(Reply::Nothing)
            },
            self.stop,
            self.deadline,
            None::<&mut fn()>,
            self.env.clone(),
            std::convert::identity,
        )
        .await;
        process::settle_orphans(self.deadline)
            .await
            .map_err(|error| stage_failure(error, fallback.clone()))?;
        let exit = output
            .and_then(|exit| exit.complete())
            .map_err(|error| safe_error(error, fallback.clone()))?;
        line.filter(|_| exit.code == 0).ok_or(fallback)
    }

    /// Request `url` into `output` without following redirects, and return
    /// curl's status record. The caller checks the bytes it wrote.
    pub(super) async fn request(&self, url: &str, output: &Path) -> Result<String, Failure> {
        let limit = transport::MAX_BYTES.to_string();
        let (url, protocol) = transport_of(url);
        let argv = process::command(
            &[
                curl(),
                "-q".into(),
                "--silent".into(),
                "--fail".into(),
                "--globoff".into(),
                "--proto".into(),
                protocol.into(),
                "--max-redirs".into(),
                "0".into(),
                "--connect-timeout".into(),
                "10".into(),
                "--max-time".into(),
                "30".into(),
                "--max-filesize".into(),
                limit.into(),
                "--write-out".into(),
                concat!(
                    "%{http_version}|%header{content-length}|%header{transfer-encoding}|",
                    "%{response_code} %{redirect_url} END\n"
                )
                .into(),
            ],
            fixture_curl_args().into_iter().chain([
                "--output".into(),
                output.as_os_str().into(),
                "--".into(),
                url.into(),
            ]),
        );
        #[cfg(target_os = "macos")]
        let argv = macos_file_limit(argv);
        let line = self.capture(&argv, transport::failed()).await?;
        Ok(transport::response(&line)?.to_owned())
    }

    /// Run the recipe's vendor command in this context.
    pub(super) async fn run_installer(&self, argv: Vec<OsString>) -> Result<(), Failure> {
        vendor_command(
            Spec {
                argv,
                cwd: self.cwd.into(),
                env: self.env.clone(),
                label: hook_label!("installer-script"),
            },
            StartGate::never_in_local_only(self.local_only, "Installation"),
            (self.stop, self.deadline),
        )
        .await
    }

    /// Refuse a curl that cannot hold the download limit on an unknown length.
    #[cfg(any(target_os = "linux", windows))]
    pub(super) async fn require_bounded_curl(&self, refusal: Failure) -> Result<(), Failure> {
        let version = self
            .capture(&[curl(), "-q".into(), "--version".into()], refusal.clone())
            .await?;
        curl_can_bound_streams(&version)
            .then_some(())
            .ok_or(refusal)
    }

    /// `label` names the hashing process in the debug harness.
    async fn digest(&self, binary: &Path, label: &'static str) -> Result<String, Failure> {
        #[cfg(target_os = "linux")]
        let argv = [SHA256SUM.into(), "--".into(), binary.as_os_str().into()];
        #[cfg(target_os = "macos")]
        let argv = [
            SHA256SUM.into(),
            "-a".into(),
            "256".into(),
            "--".into(),
            binary.as_os_str().into(),
        ];
        #[cfg(windows)]
        let argv = [
            system_tool("certutil.exe").into_os_string(),
            "-hashfile".into(),
            binary.as_os_str().into(),
            "SHA256".into(),
        ];
        #[cfg(unix)]
        let keep: fn(&[u8]) -> bool = |_| true;
        #[cfg(windows)]
        let keep: fn(&[u8]) -> bool = |line| certutil_digest(line).is_some();
        let line = self
            .capture_line(&argv, destination_failure(), keep, label)
            .await?;
        #[cfg(windows)]
        return certutil_digest(line.as_bytes()).ok_or_else(destination_failure);
        #[cfg(unix)]
        line.get(..64)
            .filter(|value| {
                value.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && line.as_bytes()[64..].starts_with(b"  ")
            })
            .map(str::to_owned)
            .ok_or_else(destination_failure)
    }
}

/// The digest line of `certutil -hashfile`. Older releases space the bytes.
#[cfg(any(windows, test))]
fn certutil_digest(line: &[u8]) -> Option<String> {
    let digits: Vec<u8> = line
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    (digits.len() == 64 && digits.iter().all(u8::is_ascii_hexdigit))
        .then(|| String::from_utf8_lossy(&digits).into_owned())
}

/// Every folder from `base` down to `target` is a real folder or missing, so
/// no link leads the installer elsewhere.
pub(super) fn plain_folders(base: &Path, target: &Path) -> Result<(), Failure> {
    let relative = target.strip_prefix(base).map_err(|_| destination_failure())?;
    let mut path = base.to_path_buf();
    for component in relative.components() {
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            _ => return Err(destination_failure()),
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Artifact {
    pub(super) binary: PathBuf,
    pub(super) digest: String,
}

#[derive(Clone)]
pub(super) struct Destination {
    pub(super) launcher: PathBuf,
    pub(super) root: PathBuf,
}

/// The form a root is bound in for one operation. It is resolved once, so a
/// link put in its place later cannot move what counts as inside. A single-file
/// root keeps its own name while a link stands in its place.
pub(super) fn bound_root(root: &Path, single_file: bool) -> PathBuf {
    let link = single_file
        && fs::symlink_metadata(root).is_ok_and(|metadata| metadata.file_type().is_symlink());
    match (root.parent(), root.file_name()) {
        (Some(parent), Some(name)) if link => platform::canonical_lenient(parent).join(name),
        _ => platform::canonical_lenient(root),
    }
}

/// Whether `binary` lies inside a bound root. Both are in the form the system
/// writes, so casing and the `\\?\` form agree.
pub(super) fn holds(root: &Path, binary: &Path) -> bool {
    platform::canonical_lenient(binary).starts_with(root)
}

/// Where the official installer of `provider` keeps its binaries.
/// Where the official Unix installers put their launcher, below the home.
pub(super) const LAUNCHERS: &str = ".local/bin";

pub(super) fn official_root(provider: Provider, home: &Path, codex_home: &Path) -> PathBuf {
    match provider {
        // The native Windows launcher is the binary itself.
        Provider::Claude if cfg!(windows) => home.join(".local/bin/claude.exe"),
        Provider::Claude => home.join(".local/share/claude/versions"),
        Provider::Codex => codex_home.join("packages/standalone/releases"),
    }
}

impl Destination {
    #[cfg(unix)]
    pub(super) fn new(home: &Path, provider: Provider) -> Self {
        Self {
            launcher: home.join(LAUNCHERS).join(provider.name()),
            root: official_root(provider, home, &home.join(".codex")),
        }
    }

    /// `stage` names the lookup in the debug harness.
    pub(super) async fn fingerprint(
        &self,
        stage: &'static str,
        ctx: &Context<'_>,
    ) -> Result<Option<Artifact>, Failure> {
        let destination = self.clone();
        let found = bounded(stage, ctx.stop, ctx.deadline, move || destination.binary()).await?;
        let Some(binary) = found else {
            return Ok(None);
        };
        let digest = ctx.digest(&binary, hook_label!(stage)).await?;
        Ok(Some(Artifact { binary, digest }))
    }

    /// Whether the launcher reaches `binary` right now, without hashing it.
    pub(super) fn reaches(&self, binary: &Path) -> bool {
        self.binary().ok().flatten().as_deref() == Some(binary)
    }

    /// Whether the launcher is missing or reaches no file.
    pub(super) fn is_gone(&self) -> bool {
        fs::metadata(&self.launcher).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    }

    /// The native binary the launcher reaches inside the root.
    fn binary(&self) -> Result<Option<PathBuf>, Failure> {
        match fs::symlink_metadata(&self.launcher) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(destination_failure()),
            _ => {}
        }
        let binary = platform::resolve(&self.launcher).map_err(|_| destination_failure())?;
        // A Unix install leaves its root as written, which refuses a linked one.
        if !holds(&self.root, &binary) || binary.to_str().is_none() {
            return Err(destination_failure());
        }
        let metadata = fs::symlink_metadata(&binary).map_err(|_| destination_failure())?;
        if !metadata.is_file() || !executable(&metadata) {
            return Err(destination_failure());
        }
        let mut magic = [0; 4];
        File::open(&binary)
            .and_then(|mut file| file.read_exact(&mut magic))
            .map_err(|_| destination_failure())?;
        if !native_magic(magic) {
            return Err(destination_failure());
        }
        Ok(Some(binary))
    }
}

#[cfg(unix)]
fn executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.mode() & 0o111 != 0
}

#[cfg(windows)]
fn executable(_: &fs::Metadata) -> bool {
    true
}

fn native_magic(magic: [u8; 4]) -> bool {
    if cfg!(windows) {
        magic.starts_with(b"MZ")
    } else if cfg!(target_os = "macos") {
        // A 64-bit Mach-O or universal container must still pass the provider probe.
        matches!(
            u32::from_be_bytes(magic),
            0xcffa_edfe | 0xcafe_babe | 0xcafe_babf
        )
    } else {
        &magic == b"\x7fELF"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certutil_digests_are_read_with_and_without_spaces() {
        let digest = "0123456789abcdef".repeat(4);
        let spaced: Vec<String> = digest
            .as_bytes()
            .chunks(2)
            .map(|pair| String::from_utf8_lossy(pair).into_owned())
            .collect();
        for line in [format!("{digest}\r"), spaced.join(" ")] {
            assert_eq!(certutil_digest(line.as_bytes()), Some(digest.clone()));
        }
        for line in ["SHA256 hash of C:\\tool.exe:", "CertUtil: -hashfile command completed."] {
            assert_eq!(certutil_digest(line.as_bytes()), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_a_single_file_root_does_not_qualify_its_target() {
        let home = platform::TemporaryDirectory::new().unwrap();
        let home = platform::resolve(home.path()).unwrap();
        let (package, launcher) = (home.join("package"), home.join("claude.exe"));
        fs::write(&package, b"MZ").unwrap();
        std::os::unix::fs::symlink(&package, &launcher).unwrap();
        let root = bound_root(&launcher, true);
        let resolved = || platform::resolve(&launcher).unwrap();
        assert!(!holds(&root, &resolved()));
        fs::remove_file(&launcher).unwrap();
        fs::write(&launcher, b"MZ").unwrap();
        assert!(holds(&root, &resolved()));
    }

    #[test]
    fn a_releases_folder_replaced_by_a_link_is_refused() {
        let home = platform::TemporaryDirectory::new().unwrap();
        let home = platform::resolve(home.path()).unwrap();
        let (releases, elsewhere) = (home.join("releases"), home.join("elsewhere"));
        for folder in [&releases, &elsewhere] {
            fs::create_dir(folder).unwrap();
            write_native(&folder.join("codex.exe"));
        }
        let destination = Destination {
            launcher: releases.join("codex.exe"),
            root: bound_root(&releases, false),
        };
        assert!(destination.binary().unwrap().is_some());
        fs::rename(&releases, home.join("aside")).unwrap();
        fake_cli::executable::link_directory(&releases, &elsewhere);
        assert!(destination.binary().is_err());
    }

    /// A file that passes as a native binary of this system.
    fn write_native(path: &Path) {
        let magic: &[u8] = if cfg!(windows) {
            b"MZ\0\0"
        } else if cfg!(target_os = "macos") {
            &[0xcf, 0xfa, 0xed, 0xfe]
        } else {
            b"\x7fELF"
        };
        fs::write(path, magic).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn casing_and_long_paths_do_not_hide_an_official_binary() {
        let home = platform::TemporaryDirectory::new().unwrap();
        let home = platform::resolve(home.path()).unwrap();
        // Another casing on disk than the recipe writes, and a release folder
        // that pushes the resolved path past the plain Windows limit.
        let release = format!(r".Codex\Packages\Standalone\Releases\{}", "x".repeat(220));
        for (binary, launcher, root) in [
            (
                format!(r"{release}\bin\codex.exe"),
                format!(r"{release}\bin\codex.exe"),
                r".codex\packages\standalone\releases",
            ),
            (
                r".local\bin\Claude.exe".to_owned(),
                r".local\bin\claude.exe".to_owned(),
                r".local\bin\claude.exe",
            ),
        ] {
            let binary = home.join(binary);
            fs::create_dir_all(binary.parent().unwrap()).unwrap();
            write_native(&binary);
            let launcher = home.join(launcher);
            let root = home.join(root);
            let destination = Destination {
                root: bound_root(&root, root == launcher),
                launcher,
            };
            assert!(destination.binary().unwrap().is_some(), "{binary:?}");
        }
    }

    #[test]
    fn only_interruption_and_unsafe_cleanup_outrank_a_stage_error() {
        for code in ["cancelled", "timeout", "auth_cleanup_unsafe", "core_error"] {
            let kept = stage_failure(Failure::new(code, "stage"), destination_failure()).code;
            let expected = match code {
                "core_error" => "installer_verification_failed",
                code => code,
            };
            assert_eq!(kept, expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_windows_claude_launcher_is_its_own_official_root() {
        let home = platform::TemporaryDirectory::new().unwrap();
        let bin = home.path().join(".local").join("bin");
        fs::create_dir_all(&bin).unwrap();
        for name in ["claude.exe", "other.exe"] {
            fs::write(bin.join(name), b"MZ").unwrap();
        }
        let root = official_root(Provider::Claude, home.path(), &home.path().join(".codex"));
        let root = bound_root(&root, true);
        assert!(holds(&root, &bin.join("claude.exe")));
        assert!(!holds(&root, &bin.join("other.exe")));
    }
}
