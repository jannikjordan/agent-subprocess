//! Standard streams: closing them, and looking at and reading stdin without
//! a buffer.

use std::fs::File;
use std::io;

#[derive(Clone, Copy)]
pub enum Stream {
    Stdin,
    Stdout,
    Stderr,
}

/// Close the given standard streams while the process keeps running. Closing
/// a stream twice is harmless, and no later `open` can take over its slot and
/// receive output meant for the closed stream.
///
/// POSIX replaces the descriptor with `/dev/null` in one `dup2`, which closes
/// the pipe end without ever freeing the number.
#[cfg(unix)]
pub fn close(streams: &[Stream]) -> io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    let null = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    for stream in streams {
        let descriptor = match stream {
            Stream::Stdin => 0,
            Stream::Stdout => 1,
            Stream::Stderr => 2,
        };
        // SAFETY: both descriptors are open; dup2 replaces the target atomically.
        if unsafe { libc::dup2(null.as_raw_fd(), descriptor) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Windows clears the process's standard-handle slot before it closes the
/// handle, so the stale value is never closed again or written to.
#[cfg(windows)]
pub fn close(streams: &[Stream]) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    for stream in streams {
        let slot = match stream {
            Stream::Stdin => STD_INPUT_HANDLE,
            Stream::Stdout => STD_OUTPUT_HANDLE,
            Stream::Stderr => STD_ERROR_HANDLE,
        };
        // SAFETY: reading and clearing the slot touch no memory of ours.
        let handle = unsafe { GetStdHandle(slot) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: as above.
        if unsafe { SetStdHandle(slot, std::ptr::null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle was open and no slot refers to it any more.
        unsafe { CloseHandle(handle) };
    }
    Ok(())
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

/// Bytes sitting in the stdin pipe that nobody has read. A pipe whose writer
/// has gone and that holds nothing reports 0, the same as an empty open one.
#[cfg(unix)]
pub fn stdin_pending() -> io::Result<u64> {
    let mut pending: libc::c_int = 0;
    // SAFETY: FIONREAD stores one int through the pointer.
    if unsafe { libc::ioctl(0, libc::FIONREAD, &mut pending) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::try_from(pending).unwrap_or(0))
}

/// Wait up to `millis` until a read of stdin cannot block: data is pending or
/// the writer closed the pipe.
#[cfg(unix)]
pub fn stdin_readable(millis: u64) -> io::Result<bool> {
    let mut poll = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = libc::c_int::try_from(millis).unwrap_or(libc::c_int::MAX);
    // SAFETY: one valid pollfd for the length given.
    match unsafe { libc::poll(&mut poll, 1, timeout) } {
        0 => Ok(false),
        count if count > 0 => Ok(true),
        _ => {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

/// `PeekNamedPipe` on stdin: the pending byte count, or `None` once the
/// writer has closed the pipe (the call then fails with `ERROR_BROKEN_PIPE`).
#[cfg(windows)]
fn peek_stdin() -> io::Result<Option<u64>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let mut pending = 0u32;
    // SAFETY: the handle is stdin's and the one out pointer is valid.
    let peeked = unsafe {
        PeekNamedPipe(
            io::stdin().as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut pending,
            std::ptr::null_mut(),
        )
    };
    if peeked != 0 {
        return Ok(Some(u64::from(pending)));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
        Ok(None)
    } else {
        Err(error)
    }
}

#[cfg(windows)]
pub fn stdin_pending() -> io::Result<u64> {
    Ok(peek_stdin()?.unwrap_or(0))
}

/// Windows has no `poll` for pipes, so this checks every millisecond.
#[cfg(windows)]
pub fn stdin_readable(millis: u64) -> io::Result<bool> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_millis(millis);
    loop {
        match peek_stdin()? {
            None | Some(1..) => return Ok(true),
            Some(0) if Instant::now() >= deadline => return Ok(false),
            Some(0) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}
