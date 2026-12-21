//! The app-selected executable has a different admission boundary from Claude.

use super::bad_config;
use crate::failure::Failure;
use crate::process::Spec;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

tokio::task_local! {
    pub(crate) static ACTIVE: Arc<LaunchAdmission>;
}

pub(super) fn validate_selection(command: &str, args: &[String]) -> Result<(), Failure> {
    if !Path::new(command).is_absolute()
        || args.len() > 64
        || std::iter::once(command)
            .chain(args.iter().map(String::as_str))
            .any(|value| value.contains('\0') || value.contains("${"))
    {
        return Err(bad_config());
    }
    Ok(())
}

/// Exact upstream launch with an empty environment allowlist. Upstream
/// never uses the provider executable, argv prefix or credential directory.
pub(crate) struct LaunchAdmission {
    argv: Vec<OsString>,
    cwd: PathBuf,
    #[cfg(target_os = "linux")]
    executable: std::fs::File,
    #[cfg(target_os = "linux")]
    source_identity: (u64, u64),
}

impl LaunchAdmission {
    #[cfg(any(test, target_os = "linux"))]
    pub(super) fn prepare(
        config: &super::Config,
        cwd: &Path,
    ) -> Result<(Arc<Self>, Spec), Failure> {
        validate_selection(&config.command, &config.args)?;
        #[cfg(target_os = "linux")]
        let (command, executable, source_identity) = {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
            let command =
                std::fs::canonicalize(&config.command).map_err(|_| invalid_executable())?;
            let executable = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(&command)
                .map_err(|_| invalid_executable())?;
            let meta = executable.metadata().map_err(|_| invalid_executable())?;
            if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
                return Err(invalid_executable());
            }
            (command.into_os_string(), sealed_copy(&executable)?, (meta.dev(), meta.ino()))
        };
        #[cfg(not(target_os = "linux"))]
        let command = OsString::from(&config.command);
        let admission = Arc::new(Self {
            argv: std::iter::once(command)
                .chain(config.args.iter().map(OsString::from))
                .collect(),
            cwd: cwd.to_owned(),
            #[cfg(target_os = "linux")]
            executable,
            #[cfg(target_os = "linux")]
            source_identity,
        });
        admission.check_executable()?;
        let spec = Spec {
            argv: admission.argv.clone(),
            cwd: admission.cwd.clone(),
            env: Vec::new(),
            label: "app-mcp-upstream",
        };
        Ok((admission, spec))
    }

    pub(crate) fn check(&self, spec: &Spec) -> Result<(), Failure> {
        if self.argv != spec.argv || self.cwd != spec.cwd || !spec.env.is_empty() {
            return Err(Failure::new(
                "permission_denied",
                "The upstream MCP launch differs from its admission.",
            ));
        }
        self.check_executable()
    }

    pub(crate) fn check_executable(&self) -> Result<(), Failure> {
        let executable = Path::new(&self.argv[0]);
        if !executable.is_absolute() {
            return Err(invalid_executable());
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let identity = |metadata: std::fs::Metadata| (metadata.dev(), metadata.ino());
            let pinned = self.source_identity;
            let current =
                std::fs::symlink_metadata(executable).map_err(|_| invalid_executable())?;
            if !current.is_file() || pinned != identity(current) {
                return Err(invalid_executable());
            }
        }
        #[cfg(not(target_os = "linux"))]
        if !executable.is_file() {
            return Err(invalid_executable());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn executable(&self) -> &std::fs::File {
        &self.executable
    }
}

#[cfg(target_os = "linux")]
fn sealed_copy(mut source: &std::fs::File) -> Result<std::fs::File, Failure> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    const LIMIT: u64 = 256 * 1024 * 1024;
    // SAFETY: the name is NUL terminated and the returned fd is owned here.
    let fd = unsafe { libc::memfd_create(c"agent-upstream".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(invalid_executable());
    }
    let mut snapshot = unsafe { std::fs::File::from_raw_fd(fd) };
    let bytes = std::io::copy(&mut source.by_ref().take(LIMIT + 1), &mut snapshot)
        .map_err(|_| invalid_executable())?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    // SAFETY: both calls operate on the open snapshot descriptor only.
    if bytes == 0 || bytes > LIMIT || unsafe {
        libc::fchmod(snapshot.as_raw_fd(), 0o500) != 0
            || libc::fcntl(snapshot.as_raw_fd(), libc::F_ADD_SEALS, seals) != 0
    } {
        return Err(invalid_executable());
    }
    Ok(snapshot)
}

fn invalid_executable() -> Failure {
    Failure::new(
        "permission_denied",
        "The admitted upstream MCP executable is unavailable or changed.",
    )
}
