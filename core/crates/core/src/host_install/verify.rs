//! The contained probes and destination checks that install and update share.

use super::transport;
use crate::failure::{Error, Failure};
use crate::platform;
use crate::process::{self, Invocation, RecordMode, Reply, Spec, Stop};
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
    // Windows names ignore case, so each proxy is passed once.
    env.extend(proxies(PROXY_NAMES.iter().step_by(2)));
    env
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

pub(super) fn destination_failure() -> Failure {
    failure("installer_verification_failed")
}

pub(super) fn safe_error(error: Error, fallback: Failure) -> Failure {
    match error.code() {
        Some("cancelled" | "timeout") => error.into_failure(),
        _ => fallback,
    }
}

/// Run a vendor installer or updater with null stdio in the contained tree.
/// Only an unsafe cleanup, a cancel or a timeout keep their own code.
pub(super) async fn vendor_command(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
) -> Result<(), Failure> {
    #[cfg(target_os = "macos")]
    let progress = process::AuthProgress::QuietObserved;
    #[cfg(not(target_os = "macos"))]
    let progress = process::AuthProgress::Quiet;
    process::run_auth_command(spec, stop, deadline, progress)
        .await
        .map_err(|error| {
            if error.code() == Some("auth_cleanup_unsafe") {
                error.into_failure()
            } else {
                safe_error(error, failure("installer_execution_failed"))
            }
        })
}

// Debug fixtures use an isolated account and the real downloader, with every
// host routed to loopback. Shipped cores have no fixture transport.
pub(super) fn fixture() -> Option<(PathBuf, u16)> {
    #[cfg(debug_assertions)]
    {
        let root = crate::hooks::get(crate::hooks::CONFINE)
            .and_then(|path| platform::resolve(Path::new(&path)).ok())?;
        let port = crate::hooks::get("AGENT_SUBPROCESS_CORE_TEST_INSTALL_PORT")?
            .to_str()?
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)?;
        Some((root, port))
    }
    #[cfg(not(debug_assertions))]
    None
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
}

impl Context<'_> {
    pub(super) async fn capture(
        &self,
        argv: &[OsString],
        fallback: Failure,
    ) -> Result<String, Failure> {
        self.capture_line(argv, fallback, |_| true).await
    }

    /// Run a probe and return the one line `keep` accepts from its output.
    async fn capture_line(
        &self,
        argv: &[OsString],
        fallback: Failure,
        keep: fn(&[u8]) -> bool,
    ) -> Result<String, Failure> {
        let mut line = None;
        let output = process::run_child_in(
            Invocation {
                argv,
                cwd: self.cwd,
                input: vec![],
                interactive: false,
                records: RecordMode::Text,
                label: hook_label!("installer-probe"),
            },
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
            .map_err(|_| fallback.clone())?;
        let exit = output
            .and_then(|exit| exit.complete())
            .map_err(|error| safe_error(error, fallback.clone()))?;
        line.filter(|_| exit.code == 0).ok_or(fallback)
    }

    /// Request `url` into `output` without following redirects, and return
    /// curl's status record. The caller checks the bytes it wrote.
    pub(super) async fn request(&self, url: &str, output: &Path) -> Result<String, Failure> {
        let limit = transport::MAX_BYTES.to_string();
        let argv = process::command(
            &[
                curl(),
                "-q".into(),
                "--silent".into(),
                "--fail".into(),
                "--globoff".into(),
                "--proto".into(),
                "=https".into(),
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

    async fn digest(&self, binary: &Path) -> Result<String, Failure> {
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
        let line = self.capture_line(&argv, destination_failure(), keep).await?;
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

/// Where the official installer of `provider` keeps its binaries.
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
            launcher: home.join(".local/bin").join(provider.name()),
            root: official_root(provider, home, &home.join(".codex")),
        }
    }

    pub(super) async fn fingerprint(
        &self,
        ctx: &Context<'_>,
    ) -> Result<Option<Artifact>, Failure> {
        match fs::symlink_metadata(&self.launcher) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(destination_failure()),
            _ => {}
        }
        let binary = platform::resolve(&self.launcher).map_err(|_| destination_failure())?;
        if !binary.starts_with(&self.root) || binary.to_str().is_none() {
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
        let digest = ctx.digest(&binary).await?;
        Ok(Some(Artifact { binary, digest }))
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
        let root = platform::resolve(&root).unwrap();
        let resolved = |name: &str| platform::resolve(&bin.join(name)).unwrap();
        assert!(resolved("claude.exe").starts_with(&root));
        assert!(!resolved("other.exe").starts_with(&root));
    }
}
