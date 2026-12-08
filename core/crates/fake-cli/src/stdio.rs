//! Standard streams: closing them and reading stdin without a buffer.

use std::fs::File;
use std::io;

#[derive(Clone, Copy)]
pub enum Stream {
    Stdin,
    Stdout,
    Stderr,
}

/// Close the given standard streams while the process keeps running.
#[cfg(unix)]
pub fn close(streams: &[Stream]) {
    use std::os::fd::{FromRawFd, OwnedFd};
    for stream in streams {
        let descriptor = match stream {
            Stream::Stdin => 0,
            Stream::Stdout => 1,
            Stream::Stderr => 2,
        };
        // SAFETY: the standard descriptors are open and nothing else owns them.
        drop(unsafe { OwnedFd::from_raw_fd(descriptor) });
    }
}

#[cfg(windows)]
pub fn close(streams: &[Stream]) {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    for stream in streams {
        let handle = match stream {
            Stream::Stdin => io::stdin().as_raw_handle(),
            Stream::Stdout => io::stdout().as_raw_handle(),
            Stream::Stderr => io::stderr().as_raw_handle(),
        };
        if !handle.is_null() {
            // SAFETY: the standard handles are open and nothing else closes them.
            drop(unsafe { OwnedHandle::from_raw_handle(handle) });
        }
    }
}

/// Stdin as an unbuffered file. `io::stdin` reads ahead into a buffer, which
/// would take bytes from the pipe that the caller meant to leave unread.
pub fn unbuffered_stdin() -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(File::from(io::stdin().as_fd().try_clone_to_owned()?))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(File::from(io::stdin().as_handle().try_clone_to_owned()?))
    }
}
