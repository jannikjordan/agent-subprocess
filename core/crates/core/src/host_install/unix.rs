use super::{Recipe, transport};
use crate::claims::LockedFile;
use crate::failure::{Error, Failure};
use crate::platform::{self, TemporaryDirectory};
use crate::process::{self, Invocation, RecordMode, Reply, Spec, Stop};
use crate::providers::Provider;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use tokio::time::{Duration, Instant};

const CURL: &str = "/usr/bin/curl";
#[cfg(target_os = "linux")]
const SHA256SUM: &str = "/usr/bin/sha256sum";
#[cfg(target_os = "macos")]
const SHA256SUM: &str = "/usr/bin/shasum";
const SYSTEM_PATH: &str = "/usr/bin:/bin";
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

pub(super) fn unavailable(recipe: &Recipe) -> Option<&'static str> {
    // SAFETY: these getters take no arguments and have no side effects.
    let elevated = unsafe {
        libc::getuid() == 0
            || libc::geteuid() != libc::getuid()
            || libc::getegid() != libc::getgid()
    };
    #[cfg(target_os = "linux")]
    let elevated = elevated
        || !fs::read_to_string("/proc/self/status").is_ok_and(|status| {
            ["CapPrm:", "CapEff:", "CapAmb:"].iter().all(|field| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix(field))
                    .is_some_and(|value| u64::from_str_radix(value.trim(), 16) == Ok(0))
            })
        });
    if elevated {
        return Some("elevated_context");
    }
    let tools = [interpreter(recipe.shell), CURL.into(), SHA256SUM.into()];
    #[cfg(target_os = "macos")]
    let tools = tools.into_iter().chain([interpreter("bash")]);
    if tools.into_iter().any(|path| {
        !fs::metadata(path).is_ok_and(|meta| {
            meta.is_file()
                && meta.uid() == 0
                && meta.mode() & 0o022 == 0
                && meta.mode() & 0o111 != 0
        })
    }) {
        return Some("missing_prerequisite");
    }
    None
}

fn interpreter(shell: &str) -> PathBuf {
    #[cfg(target_os = "linux")]
    let directory = "/usr/bin";
    #[cfg(target_os = "macos")]
    let directory = "/bin";
    Path::new(directory).join(shell)
}

fn environment(home: &Path) -> Vec<(OsString, OsString)> {
    let mut env = vec![
        ("HOME".into(), home.as_os_str().into()),
        ("PATH".into(), SYSTEM_PATH.into()),
        ("LC_ALL".into(), "C".into()),
        ("DO_NOT_TRACK".into(), "1".into()),
    ];
    env.extend(
        PROXY_NAMES
            .iter()
            .filter_map(|name| std::env::var_os(name).map(|value| (OsString::from(name), value))),
    );
    env
}

fn failure(code: &'static str) -> Failure {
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

fn destination_failure() -> Failure {
    failure("installer_verification_failed")
}

#[cfg(target_os = "macos")]
fn unwritable_destination() -> Failure {
    Failure::new(
        "installer_verification_failed",
        "The official install destination is not writable.",
    )
}

fn safe_error(error: Error, fallback: Failure) -> Failure {
    match error.code() {
        Some("cancelled" | "timeout") => error.into_failure(),
        _ => fallback,
    }
}

struct Context<'a> {
    cwd: &'a Path,
    env: Vec<(OsString, OsString)>,
    stop: &'a Stop,
    deadline: Instant,
}

impl Context<'_> {
    async fn capture(&self, argv: &[OsString], fallback: Failure) -> Result<String, Failure> {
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
                if line.is_some() && argv.get(2).is_some_and(|arg| arg == "--version") {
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

    async fn fetch(&self, script: &Script, url: &str) -> Result<(String, u64), Failure> {
        script.check()?;
        script.file.set_len(0).map_err(|_| transport::failed())?;
        let limit = transport::MAX_BYTES.to_string();
        let argv = process::command(
            &[
                CURL,
                "-q",
                "--silent",
                "--fail",
                "--globoff",
                "--proto",
                "=https",
                "--max-redirs",
                "0",
                "--connect-timeout",
                "10",
                "--max-time",
                "30",
                "--max-filesize",
                &limit,
                "--write-out",
                concat!(
                    "%{http_version}|%header{content-length}|%header{transfer-encoding}|",
                    "%{response_code} %{redirect_url} END\n"
                ),
            ]
            .map(OsString::from),
            fixture_curl_args().into_iter().chain([
                "--output".into(),
                script.path.as_os_str().into(),
                "--".into(),
                url.into(),
            ]),
        );
        #[cfg(target_os = "macos")]
        let argv = macos_file_limit(argv);
        let line = self.capture(&argv, transport::failed()).await?;
        let length = script.check()?;
        Ok((transport::response(&line)?.to_owned(), length))
    }

    async fn execute(&self, recipe: &Recipe, script: &Path) -> Result<(), Failure> {
        #[cfg(target_os = "macos")]
        let progress = process::AuthProgress::QuietObserved;
        #[cfg(target_os = "linux")]
        let progress = process::AuthProgress::Quiet;
        process::run_auth_command(
            Spec {
                argv: vec![
                    interpreter(recipe.shell).into_os_string(),
                    script.as_os_str().into(),
                ],
                cwd: self.cwd.into(),
                env: self.env.clone(),
                label: hook_label!("installer-script"),
            },
            self.stop,
            self.deadline,
            progress,
        )
        .await
        .map_err(|error| {
            if error.code() == Some("auth_cleanup_unsafe") {
                error.into_failure()
            } else {
                safe_error(error, failure("installer_execution_failed"))
            }
        })
    }
}

#[cfg(target_os = "macos")]
fn macos_file_limit(argv: Vec<OsString>) -> Vec<OsString> {
    // macOS Bash counts KiB. Older curl checks --max-filesize only when
    // it knows the length up front.
    process::command(
        &[
            interpreter("bash").into_os_string(),
            "-c".into(),
            "ulimit -f \"$1\" && shift && exec \"$@\"".into(),
            "installer-download".into(),
            (transport::MAX_BYTES / 1024).to_string().into(),
        ],
        argv,
    )
}

#[derive(Debug, PartialEq, Eq)]
struct Artifact {
    binary: PathBuf,
    digest: String,
}

#[derive(Clone)]
struct Destination {
    launcher: PathBuf,
    root: PathBuf,
}

impl Destination {
    fn new(home: &Path, provider: Provider) -> Self {
        let (launcher, root) = match provider {
            Provider::Claude => (".local/bin/claude", ".local/share/claude/versions"),
            Provider::Codex => (".local/bin/codex", ".codex/packages/standalone/releases"),
        };
        Self {
            launcher: home.join(launcher),
            root: home.join(root),
        }
    }

    fn check_roots(&self, home: &Path) -> Result<(), Failure> {
        for root in [
            &self.root,
            self.launcher.parent().ok_or_else(destination_failure)?,
        ] {
            let relative = root.strip_prefix(home).map_err(|_| destination_failure())?;
            let mut path = home.to_path_buf();
            for component in relative.components() {
                path.push(component);
                match fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.is_dir() => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                    _ => return Err(destination_failure()),
                }
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    async fn check_macos_preflight(
        &self,
        provider: Provider,
        home: &Path,
        stop: &Stop,
        deadline: Instant,
    ) -> Result<(), Failure> {
        let packages = macos_packages(provider, home, stop, deadline).await?;
        if !packages.is_empty() {
            let info = crate::operation::provider_info_for(
                provider,
                None,
                false,
                Some("auth"),
                stop,
                deadline,
            )
            .await;
            process::settle_orphans(deadline).await?;
            process::check_deadline(deadline)?;
            if stop.is_set() {
                return Err(crate::host_auth::interruption(stop));
            }
            if let Some(selected) = info.executable {
                refuse_selected_package(&packages, &selected)?;
            }
        }
        let destination = self.clone();
        let home = home.to_path_buf();
        process::before_stop(
            process::bounded_fs(
                "installer-destination",
                deadline,
                "The installer destination check did not finish.",
                move || {
                    destination.check_roots(&home)?;
                    destination.check_writable()
                },
            ),
            stop,
            deadline,
        )
        .await?
        .map_err(|error| error.into_failure())
    }

    #[cfg(target_os = "macos")]
    fn check_writable(&self) -> Result<(), Failure> {
        use std::os::unix::ffi::OsStrExt;

        for directory in [self.root.as_path(), self.launcher.parent().unwrap()] {
            let nearest = directory
                .ancestors()
                .find(|path| path.is_dir())
                .ok_or_else(destination_failure)?;
            let name = std::ffi::CString::new(nearest.as_os_str().as_bytes())
                .map_err(|_| destination_failure())?;
            // SAFETY: name points to a NUL-terminated path.
            if unsafe { libc::access(name.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
                return Err(unwritable_destination());
            }
        }
        Ok(())
    }

    async fn fingerprint(&self, ctx: &Context<'_>) -> Result<Option<Artifact>, Failure> {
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
        if !metadata.is_file() || metadata.mode() & 0o111 == 0 {
            return Err(destination_failure());
        }
        let mut magic = [0; 4];
        File::open(&binary)
            .and_then(|mut file| file.read_exact(&mut magic))
            .map_err(|_| destination_failure())?;
        if !native_magic(magic) {
            return Err(destination_failure());
        }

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
        let line = ctx.capture(&argv, destination_failure()).await?;
        let digest = line
            .get(..64)
            .filter(|value| {
                value.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && line.as_bytes()[64..].starts_with(b"  ")
            })
            .ok_or_else(destination_failure)?;
        Ok(Some(Artifact {
            binary,
            digest: digest.into(),
        }))
    }
}

#[cfg(target_os = "linux")]
fn native_magic(magic: [u8; 4]) -> bool {
    &magic == b"\x7fELF"
}

#[cfg(target_os = "macos")]
fn native_magic(magic: [u8; 4]) -> bool {
    // A 64-bit Mach-O or universal container must still pass the provider probe.
    matches!(
        u32::from_be_bytes(magic),
        0xcffa_edfe | 0xcafe_babe | 0xcafe_babf
    )
}

#[cfg(any(target_os = "linux", test))]
fn curl_can_bound_streams(version: &str) -> bool {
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

struct Script {
    path: PathBuf,
    file: File,
}

impl Script {
    fn new(path: PathBuf) -> Result<Self, Failure> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| transport::failed())?;
        Ok(Self { path, file })
    }

    fn check(&self) -> Result<u64, Failure> {
        let open = self.file.metadata().map_err(|_| transport::failed())?;
        let entry = fs::symlink_metadata(&self.path).map_err(|_| transport::failed())?;
        if !entry.is_file()
            || entry.nlink() != 1
            || (entry.dev(), entry.ino()) != (open.dev(), open.ino())
        {
            return Err(transport::failed());
        }
        Ok(open.len())
    }
}

fn prerequisite(reason: &'static str, message: &'static str) -> Failure {
    Failure::new("installer_unavailable", message).with_reason(reason)
}

// Debug fixtures use an isolated account and the real downloader, with every
// host routed to loopback. Shipped cores have no fixture transport.
fn fixture() -> Option<(PathBuf, u16)> {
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

#[cfg(target_os = "macos")]
pub(super) fn macos_test_route() -> bool {
    #[cfg(debug_assertions)]
    {
        // Only a dedicated debug build may exercise the real route for qualification.
        fixture().is_some()
            || (option_env!("AGENT_SUBPROCESS_BUILD_TEST_MACOS_INSTALL") == Some("1")
                && crate::hooks::enabled("AGENT_SUBPROCESS_CORE_TEST_INSTALL_MACOS_LIVE"))
    }
    #[cfg(not(debug_assertions))]
    false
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

fn home() -> Result<PathBuf, Failure> {
    let refusal = || {
        prerequisite(
            "unsafe_home",
            "The installer needs a trusted current account home.",
        )
    };
    let fixture = fixture();
    let account = if let Some((root, _)) = &fixture {
        root.join("home")
    } else {
        platform::account_home()
            .map(PathBuf::from)
            .ok_or_else(refusal)?
    };
    let resolved = platform::resolve(&account).map_err(|_| refusal())?;
    if platform::home_directory()
        .and_then(|path| platform::resolve(&path).ok())
        .as_ref()
        != Some(&resolved)
        || fixture.as_ref().is_some_and(|_| account != resolved)
    {
        return Err(refusal());
    }
    // SAFETY: getuid takes no arguments and has no side effects.
    let uid = unsafe { libc::getuid() };
    for (index, path) in resolved.ancestors().enumerate() {
        let metadata = fs::symlink_metadata(path).map_err(|_| refusal())?;
        if !metadata.is_dir()
            || metadata.mode() & 0o022 != 0
            || !(metadata.uid() == uid || (index != 0 && metadata.uid() == 0))
        {
            return Err(refusal());
        }
        if fixture.as_ref().is_some_and(|(root, _)| root == path) {
            break;
        }
    }
    Ok(resolved)
}

pub(super) struct Account {
    pub(super) home: PathBuf,
    #[cfg(target_os = "macos")]
    shell: OsString,
}

fn account() -> Result<Account, Failure> {
    Ok(Account {
        home: home()?,
        #[cfg(target_os = "macos")]
        shell: platform::account_shell()
            .filter(|shell| Path::new(shell).is_absolute())
            .ok_or_else(|| {
                prerequisite(
                    "missing_prerequisite",
                    "The account needs an absolute login shell.",
                )
            })?,
    })
}

#[cfg(target_os = "macos")]
async fn macos_packages(
    provider: Provider,
    home: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<std::collections::HashSet<PathBuf>, Failure> {
    use crate::discovery::{Host, macos_package_candidates};
    use platform::Platform;

    let mut env = platform::environment();
    env.insert("HOME".into(), home.as_os_str().into());
    process::before_stop(
        process::bounded_fs(
            "installer-packages",
            deadline,
            "The installer package discovery did not finish.",
            move || {
                Ok(macos_package_candidates(
                    provider,
                    &env,
                    &Host::current(Platform::Darwin),
                ))
            },
        ),
        stop,
        deadline,
    )
    .await?
    .map_err(|error| error.into_failure())
}

#[cfg(target_os = "macos")]
fn refuse_selected_package(
    packages: &std::collections::HashSet<PathBuf>,
    selected: &str,
) -> Result<(), Failure> {
    if packages.contains(Path::new(selected)) {
        return Err(prerequisite(
            "package_managed_installation",
            "The selected CLI is managed by a package manager. Update it with that package manager.",
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) async fn check_selected_package(
    provider: Provider,
    home: &Path,
    selected: &str,
    stop: &Stop,
    deadline: Instant,
) -> Result<(), Failure> {
    refuse_selected_package(
        &macos_packages(provider, home, stop, deadline).await?,
        selected,
    )
}

pub(super) async fn prerequisites(stop: &Stop, deadline: Instant) -> Result<Account, Failure> {
    let deadline = deadline.min(Instant::now() + Duration::from_secs(3));
    let account = process::before_stop(
        process::bounded_fs(
            "installer-home",
            deadline,
            "The account home lookup did not finish.",
            account,
        ),
        stop,
        deadline,
    )
    .await?
    .map_err(|error| error.into_failure())?;
    #[cfg(target_os = "linux")]
    {
        let ctx = Context {
            cwd: Path::new("/"),
            env: environment(&account.home),
            stop,
            deadline,
        };
        let refusal = || prerequisite("missing_prerequisite", "The host needs curl 8.4 or newer.");
        let version = ctx
            .capture(&[CURL.into(), "-q".into(), "--version".into()], refusal())
            .await?;
        if !curl_can_bound_streams(&version) {
            return Err(refusal());
        }
    }
    Ok(account)
}

pub(super) async fn install(
    provider: Provider,
    account: &Account,
    result: &mut Value,
    stop: &Stop,
    deadline: Instant,
) -> Result<(), Failure> {
    let recipe = super::recipe(provider);
    let home = &account.home;
    // Lock the account directory itself so aliases and separate core processes
    // share one claim, without creating a mutable lock file.
    let file = File::open(home).map_err(|_| destination_failure())?;
    let _claim = LockedFile::try_lock(file).map_err(|error| match error {
        TryLockError::WouldBlock => failure("installer_busy"),
        TryLockError::Error(_) => destination_failure(),
    })?;
    let destination = Destination::new(home, provider);
    #[cfg(target_os = "macos")]
    destination
        .check_macos_preflight(provider, home, stop, deadline)
        .await?;
    let scratch = TemporaryDirectory::under_trusted_parent(home).map_err(|_error| {
        #[cfg(target_os = "macos")]
        return match _error.kind() {
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                unwritable_destination()
            }
            _ => destination_failure(),
        };
        #[cfg(target_os = "linux")]
        transport::failed()
    })?;
    let script = Script::new(scratch.path().join("install.sh"))?;
    let ctx = Context {
        cwd: scratch.path(),
        env: {
            let env = environment(home);
            #[cfg(target_os = "macos")]
            let env = env
                .into_iter()
                .chain([("SHELL".into(), account.shell.clone())])
                .collect();
            env
        },
        stop,
        deadline,
    };
    #[cfg(target_os = "linux")]
    destination.check_roots(home)?;
    let before = destination.fingerprint(&ctx).await?;

    transport::download(&recipe, async |url| ctx.fetch(&script, url).await).await?;
    #[cfg(debug_assertions)]
    process::before_stop(
        crate::hooks::pause_at("installer-downloaded"),
        stop,
        deadline,
    )
    .await?;
    #[cfg(target_os = "macos")]
    destination
        .check_macos_preflight(provider, home, stop, deadline)
        .await?;
    script.check()?;
    ctx.execute(&recipe, &script.path).await?;
    destination.check_roots(home)?;

    let after = changed(before.as_ref(), destination.fingerprint(&ctx).await?)?;
    let argv = [after
        .binary
        .to_str()
        .ok_or_else(destination_failure)?
        .to_owned()];
    let exact = operation_probe(provider, Some(&argv), stop, deadline).await?;
    let selected = operation_probe(provider, None, stop, deadline).await;
    if destination.fingerprint(&ctx).await?.as_ref() != Some(&after) {
        return Err(destination_failure());
    }
    let mismatch = selected.as_ref().ok() != Some(&exact);
    result["destination"] = json!({"executable": exact.0, "version": exact.1});
    if let Ok((path, version)) = selected {
        result["selected"] = json!({"executable": path, "version": version});
    }
    if mismatch {
        result["remedy"] = json!("use_verified_executable");
        return Err(failure("installer_selection_mismatch"));
    }
    Ok(())
}

fn changed(before: Option<&Artifact>, after: Option<Artifact>) -> Result<Artifact, Failure> {
    if before.is_some() && after.is_none() {
        return Err(destination_failure());
    }
    after
        .filter(|after| before.is_none_or(|before| before.digest != after.digest))
        .ok_or_else(|| failure("installer_no_change"))
}

async fn operation_probe(
    provider: Provider,
    executable: Option<&[String]>,
    stop: &Stop,
    deadline: Instant,
) -> Result<(String, String), Failure> {
    let info = crate::operation::provider_info_for(
        provider,
        executable,
        false,
        Some("auth_sign_in_probe"),
        stop,
        deadline,
    )
    .await;
    process::settle_orphans(deadline).await?;
    if !info.compatible {
        return Err(destination_failure());
    }
    info.executable
        .zip(info.version)
        .ok_or_else(destination_failure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn bounded_curl_support_includes_newer_versions() {
        for version in ["curl 8.4.0", "curl 8.20.1-dev", "curl 9.0.0"] {
            assert!(curl_can_bound_streams(version));
        }
        for version in ["curl 7.88.1", "curl 8.3.2", "curl unknown"] {
            assert!(!curl_can_bound_streams(version));
        }
    }

    #[tokio::test]
    async fn destination_requires_changed_native_content_inside_recipe_root() {
        process::start_test_spawner();
        let home = TemporaryDirectory::new().unwrap();
        let scratch = TemporaryDirectory::new().unwrap();
        let (handle, stop) = process::stop_channel();
        let ctx = Context {
            cwd: scratch.path(),
            env: environment(home.path()),
            stop: &stop,
            deadline: Instant::now() + Duration::from_secs(8),
        };
        let destination = Destination::new(home.path(), Provider::Claude);
        let empty = destination.fingerprint(&ctx).await.unwrap();
        assert_eq!(
            changed(None, empty).unwrap_err().code,
            "installer_no_change"
        );

        fs::create_dir_all(&destination.root).unwrap();
        fs::create_dir_all(destination.launcher.parent().unwrap()).unwrap();
        let binary = destination.root.join("native");
        #[cfg(target_os = "linux")]
        let magic = b"\x7fELF";
        #[cfg(target_os = "macos")]
        let magic = b"\xcf\xfa\xed\xfe";
        fs::write(&binary, [magic.as_slice(), b"before"].concat()).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&binary, &destination.launcher).unwrap();
        let before = changed(None, destination.fingerprint(&ctx).await.unwrap()).unwrap();
        assert_eq!(before.binary, binary);
        assert_eq!(
            changed(Some(&before), destination.fingerprint(&ctx).await.unwrap())
                .unwrap_err()
                .code,
            "installer_no_change"
        );

        fs::write(&binary, [magic.as_slice(), b"after"].concat()).unwrap();
        assert!(changed(Some(&before), destination.fingerprint(&ctx).await.unwrap()).is_ok());
        fs::remove_file(&destination.launcher).unwrap();
        symlink("/usr/bin/sh", &destination.launcher).unwrap();
        assert!(destination.fingerprint(&ctx).await.is_err());
        drop(handle);
    }

    #[test]
    fn downloaded_file_replacement_invalidates_the_open_identity() {
        let home = TemporaryDirectory::new().unwrap();
        let path = home.path().join("bootstrap");
        let script = Script::new(path.clone()).unwrap();
        assert_eq!(script.check().unwrap(), 0);
        fs::rename(&path, home.path().join("old")).unwrap();
        fs::write(&path, b"replacement").unwrap();
        assert!(script.check().is_err());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_download_limit_applies_to_unknown_length_output() {
        process::start_test_spawner();
        let scratch = TemporaryDirectory::new().unwrap();
        let (_handle, stop) = process::stop_channel();
        let ctx = Context {
            cwd: scratch.path(),
            env: environment(scratch.path()),
            stop: &stop,
            deadline: Instant::now() + Duration::from_secs(8),
        };
        let argv = macos_file_limit(
            [
                "/bin/dd",
                "if=/dev/zero",
                "of=payload",
                "bs=65536",
                "count=5",
            ]
            .map(OsString::from)
            .into(),
        );
        assert_eq!(
            ctx.capture(&argv, transport::failed())
                .await
                .unwrap_err()
                .code,
            "installer_download_failed"
        );
        assert_eq!(
            fs::metadata(scratch.path().join("payload")).unwrap().len(),
            transport::MAX_BYTES
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_destination_requires_write_access() {
        let home = TemporaryDirectory::new().unwrap();
        let destination = Destination::new(home.path(), Provider::Codex);
        let bin = destination.launcher.parent().unwrap();
        fs::create_dir_all(bin).unwrap();
        assert!(destination.check_writable().is_ok());
        fs::set_permissions(bin, fs::Permissions::from_mode(0o500)).unwrap();
        let refusal = destination.check_writable();
        fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(refusal.unwrap_err().code, "installer_verification_failed");
    }

    #[tokio::test]
    async fn cancelled_or_timed_out_script_settles_children_before_cleanup() {
        process::start_test_spawner();
        let home = TemporaryDirectory::new().unwrap();
        let recipe = super::super::recipe(Provider::Codex);
        let scripts = [b"sleep 30 &\nprintf '%s\\n' \"$!\" > child\nwait\n".as_slice()];
        #[cfg(target_os = "macos")]
        let scripts = scripts.into_iter().chain([br#"
/usr/bin/perl -MPOSIX -e '
    my $parent = getppid();
    POSIX::setsid() >= 0 or die $!;
    open my $pid, ">", "child" or die $!;
    print {$pid} "$$\n";
    close $pid;
    for (1..5000) {
        last if getppid() != $parent;
        select undef, undef, undef, 0.001;
    }
    select undef, undef, undef, (-e "cancel-case" ? 0.01 : 0.10);
    open my $settled, ">", "escaped-finished" or die $!;
' &
wait
"#
        .as_slice()]);
        for (contents, cancel) in scripts
            .into_iter()
            .flat_map(|script| [(script, true), (script, false)])
        {
            let scratch = TemporaryDirectory::under_trusted_parent(home.path()).unwrap();
            let script = scratch.path().join("install.sh");
            let marker = scratch.path().join("child");
            fs::write(&script, contents).unwrap();
            let escaped = contents.starts_with(b"\n/usr/bin/perl");
            if cancel && escaped {
                // Leave most of the cancel grace for scheduling after the leader exits.
                fs::write(scratch.path().join("cancel-case"), []).unwrap();
            }
            let (handle, stop) = process::stop_channel();
            let ctx = Context {
                cwd: scratch.path(),
                env: environment(home.path()),
                stop: &stop,
                deadline: Instant::now() + Duration::from_secs(2),
            };
            let (outcome, ()) = tokio::join!(ctx.execute(&recipe, &script), async {
                if cancel {
                    while Instant::now() < ctx.deadline {
                        if fs::read_to_string(&marker).is_ok_and(|pid| !pid.is_empty()) {
                            handle.request(process::StopReason::Cancel);
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            });
            let child: libc::pid_t = fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            assert_eq!(
                outcome.unwrap_err().code,
                if cancel { "cancelled" } else { "timeout" }
            );
            if escaped {
                assert!(scratch.path().join("escaped-finished").exists());
                // Darwin can report a settled process before launchd reaps its zombie.
                let reap = Instant::now() + Duration::from_secs(2);
                while Instant::now() < reap && unsafe { libc::kill(child, 0) } == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            // SAFETY: Signal zero checks whether the recorded child still exists.
            assert_eq!(unsafe { libc::kill(child, 0) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
            let path = scratch.path().to_path_buf();
            drop(scratch);
            assert!(!path.exists());
        }
    }

    #[tokio::test]
    async fn installer_claim_and_null_stdin_fail_closed() {
        process::start_test_spawner();
        let scratch = TemporaryDirectory::new().unwrap();
        let path = scratch.path();
        let _claim = LockedFile::try_lock(File::open(path).unwrap()).unwrap();
        assert!(matches!(
            LockedFile::try_lock(File::open(path).unwrap()),
            Err(TryLockError::WouldBlock)
        ));
        let script = path.join("install.sh");
        let (handle, stop) = process::stop_channel();
        let ctx = Context {
            cwd: path,
            env: environment(path),
            stop: &stop,
            deadline: Instant::now() + Duration::from_secs(8),
        };
        let recipe = super::super::recipe(Provider::Codex);
        fs::write(
            &script,
            b"read input && exit 20
printf 'discard this output' >&2
exit 0
",
        )
        .unwrap();
        ctx.execute(&recipe, &script).await.unwrap();
        fs::write(
            &script,
            b"echo 'discard this output'
exit 1
",
        )
        .unwrap();
        assert_eq!(
            ctx.execute(&recipe, &script).await.unwrap_err().code,
            "installer_execution_failed"
        );
        fs::write(
            &script,
            b"touch started
",
        )
        .unwrap();
        handle.request(process::StopReason::Cancel);
        assert_eq!(
            ctx.execute(&recipe, &script).await.unwrap_err().code,
            "cancelled"
        );
        assert!(!path.join("started").exists());
    }
}
