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
}

impl LaunchAdmission {
    #[cfg(any(test, target_os = "linux"))]
    pub(super) fn prepare(
        config: &super::Config,
        cwd: &Path,
    ) -> Result<(Arc<Self>, Spec), Failure> {
        validate_selection(&config.command, &config.args)?;
        let admission = Arc::new(Self {
            argv: std::iter::once(config.command.as_str())
                .chain(config.args.iter().map(String::as_str))
                .map(OsString::from)
                .collect(),
            cwd: cwd.to_owned(),
        });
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
        if !executable.is_absolute() || !executable.is_file() {
            return Err(Failure::new(
                "permission_denied",
                "The admitted upstream MCP executable is unavailable.",
            ));
        }
        Ok(())
    }
}
