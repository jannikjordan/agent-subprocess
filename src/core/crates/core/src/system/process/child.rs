//! A started provider process with its pipes and its contained tree.

use crate::base::failure::Error;
use tokio::io::AsyncRead;
#[cfg(unix)]
use tokio::io::AsyncWrite;
use super::sys;

#[cfg(unix)]
pub(crate) type ChildInput = Box<dyn AsyncWrite + Send + Unpin>;

#[cfg(windows)]
pub(crate) type ChildInput = tokio::net::windows::named_pipe::NamedPipeServer;

pub(crate) type ChildOutput = Box<dyn AsyncRead + Send + Unpin>;

/// A started provider process with its pipes and its contained tree.
pub struct Child {
    pub(super) stdin: Option<ChildInput>,
    pub(super) stdout: Option<ChildOutput>,
    pub(super) stderr: Option<ChildOutput>,
    pub(super) tree: sys::Tree,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StdioMode {
    Pipes,
    #[cfg(target_os = "macos")]
    ObservedPipes,
    #[cfg(target_os = "macos")]
    ObservedNull,
    Null,
    GuiAuth,
    Terminal,
}

pub(super) struct StartFailure {
    pub(super) error: Error,
    pub(super) child_may_have_started: bool,
}

impl StartFailure {
    pub(super) fn before_spawn(error: impl Into<Error>) -> Self {
        Self {
            error: error.into(),
            child_may_have_started: false,
        }
    }

    pub(super) fn after_spawn(error: impl Into<Error>) -> Self {
        Self {
            error: error.into(),
            child_may_have_started: true,
        }
    }
}
