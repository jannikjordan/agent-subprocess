//! A started provider process with its pipes and its contained tree.

use crate::base::failure::Error;
use tokio::io::AsyncRead;
#[cfg(unix)]
use tokio::io::AsyncWrite;
use tokio::task::JoinHandle;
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

impl From<StartFailure> for Error {
    fn from(failure: StartFailure) -> Self {
        failure.error
    }
}

/// The pipes a started child lends to an exchange. The tree stays with the
/// function that started the child, which settles it.
pub(super) struct Pipes {
    pub(super) input: ChildInput,
    pub(super) output: ChildOutput,
    pub(super) stderr: Option<ChildOutput>,
}

impl Pipes {
    pub(super) fn take(child: &mut Child) -> Self {
        Self {
            input: child.stdin.take().expect("the spawner supplies stdin"),
            output: child.stdout.take().expect("the spawner supplies stdout"),
            stderr: child.stderr.take(),
        }
    }
}

/// Reads a stream away until it is dropped.
pub(super) struct Discard(Option<JoinHandle<()>>);

/// Keep a child from blocking on stderr that nobody looks at.
pub(super) fn discard(stderr: Option<ChildOutput>) -> Discard {
    Discard(stderr.map(|mut stderr| {
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        })
    }))
}

impl Drop for Discard {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}
