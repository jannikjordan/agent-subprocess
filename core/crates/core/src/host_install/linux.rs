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
const SHA256SUM: &str = "/usr/bin/sha256sum";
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
    if elevated
        || !fs::read_to_string("/proc/self/status").is_ok_and(|status| {
            ["CapPrm:", "CapEff:", "CapAmb:"].iter().all(|field| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix(field))
                    .is_some_and(|value| u64::from_str_radix(value.trim(), 16) == Ok(0))
            })
        })
    {
        return Some("elevated_context");
    }
    if [recipe.interpreter, CURL, SHA256SUM].iter().any(|path| {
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
        let line = self.capture(&argv, transport::failed()).await?;
        let length = script.check()?;
        Ok((transport::response(&line)?.to_owned(), length))
    }

    async fn execute(&self, recipe: &Recipe, script: &Path) -> Result<(), Failure> {
        process::run_auth_command(
            Spec {
                argv: vec![recipe.interpreter.into(), script.as_os_str().into()],
                cwd: self.cwd.into(),
                env: self.env.clone(),
                label: hook_label!("installer-script"),
            },
            self.stop,
            self.deadline,
            process::StdioMode::Null,
            None,
        )
        .await
        .map_err(|error| safe_error(error, failure("installer_execution_failed")))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Artifact {
    binary: PathBuf,
    digest: String,
}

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
        if &magic != b"\x7fELF" {
            return Err(destination_failure());
        }

        let argv = [SHA256SUM.into(), "--".into(), binary.as_os_str().into()];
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

pub(super) async fn prerequisites(stop: &Stop, deadline: Instant) -> Result<PathBuf, Failure> {
    let deadline = deadline.min(Instant::now() + Duration::from_secs(3));
    let home = process::before_stop(
        process::bounded_fs(
            "installer-home",
            deadline,
            "The account home lookup did not finish.",
            home,
        ),
        stop,
        deadline,
    )
    .await?
    .map_err(|error| error.into_failure())?;
    let ctx = Context {
        cwd: Path::new("/"),
        env: environment(&home),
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
    Ok(home)
}

pub(super) async fn install(
    provider: Provider,
    home: &Path,
    result: &mut Value,
    stop: &Stop,
    deadline: Instant,
) -> Result<(), Failure> {
    let recipe = super::recipe(provider);
    // Lock the account directory itself so aliases and separate core processes
    // share one claim, without creating a mutable lock file.
    let file = File::open(home).map_err(|_| destination_failure())?;
    let _claim = LockedFile::try_lock(file).map_err(|error| match error {
        TryLockError::WouldBlock => failure("installer_busy"),
        TryLockError::Error(_) => destination_failure(),
    })?;
    let scratch =
        TemporaryDirectory::under_trusted_parent(home).map_err(|_| transport::failed())?;
    let script = Script::new(scratch.path().join("install.sh"))?;
    let ctx = Context {
        cwd: scratch.path(),
        env: environment(home),
        stop,
        deadline,
    };
    let destination = Destination::new(home, provider);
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
        fs::write(&binary, b"\x7fELF-content-before").unwrap();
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

        fs::write(&binary, b"\x7fELF-content-after").unwrap();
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
