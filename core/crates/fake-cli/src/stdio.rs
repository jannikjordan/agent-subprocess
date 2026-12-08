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

/// Windows clears the requested standard-handle slots first, then closes each
/// distinct handle only if no remaining slot still refers to it, so a handle
/// shared by two slots stays open for the other and no slot keeps a stale one.
#[cfg(windows)]
pub fn close(streams: &[Stream]) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    let slot = |stream: &Stream| match stream {
        Stream::Stdin => STD_INPUT_HANDLE,
        Stream::Stdout => STD_OUTPUT_HANDLE,
        Stream::Stderr => STD_ERROR_HANDLE,
    };
    let usable = |handle: HANDLE| !handle.is_null() && handle != INVALID_HANDLE_VALUE;
    let mut released: Vec<HANDLE> = Vec::new();
    for stream in streams {
        // SAFETY: reading and clearing a slot touch no memory of ours.
        let handle = unsafe { GetStdHandle(slot(stream)) };
        if !usable(handle) {
            continue;
        }
        // SAFETY: as above.
        if unsafe { SetStdHandle(slot(stream), std::ptr::null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if !released.contains(&handle) {
            released.push(handle);
        }
    }
    for handle in released {
        let shared = [Stream::Stdin, Stream::Stdout, Stream::Stderr]
            .iter()
            // SAFETY: as above.
            .any(|stream| unsafe { GetStdHandle(slot(stream)) } == handle);
        if !shared {
            // SAFETY: the handle was open and no slot refers to it any more.
            unsafe { CloseHandle(handle) };
        }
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

/// Whether a read of stdin can start without blocking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    /// Data is pending, the writer closed the pipe, or stdin is a file or the
    /// null device, where a read returns at once.
    Ready,
    /// Nothing arrived within the wait.
    Waiting,
    /// Stdin is a Windows console. A read there waits until someone presses
    /// Enter, and nothing tells in advance whether it would, so no read may
    /// start. A POSIX terminal is polled like a pipe and never gives this.
    Console,
}

/// Bytes sitting in the stdin pipe that nobody has read. `None` when stdin
/// is not a pipe (the null device, a file, a terminal) or cannot be peeked:
/// there is no pending count to report, and scenarios that only produce
/// output need none.
#[cfg(unix)]
pub fn stdin_pending() -> Option<u64> {
    let mut pending: libc::c_int = 0;
    // SAFETY: FIONREAD stores one int through the pointer.
    let failed = unsafe { libc::ioctl(0, libc::FIONREAD, &mut pending) } < 0;
    (!failed).then(|| u64::try_from(pending).unwrap_or(0))
}

/// Wait up to `millis` until a read of stdin cannot block: data is pending or
/// the writer closed the pipe.
#[cfg(unix)]
pub fn wait_for_stdin(millis: u64) -> io::Result<Readiness> {
    let mut poll = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = libc::c_int::try_from(millis).unwrap_or(libc::c_int::MAX);
    // SAFETY: one valid pollfd for the length given.
    match unsafe { libc::poll(&mut poll, 1, timeout) } {
        0 => Ok(Readiness::Waiting),
        count if count > 0 => Ok(Readiness::Ready),
        _ => {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                Ok(Readiness::Waiting)
            } else {
                Err(error)
            }
        }
    }
}

/// What a read of stdin would meet now.
#[cfg(windows)]
enum Peek {
    /// A pipe holding this many unread bytes.
    Pending(u64),
    /// A pipe whose writer closed it (`ERROR_BROKEN_PIPE`).
    Ended,
    /// A file, the null device or a handle that is not usable: a read
    /// returns at once, with data, end of file or an error.
    Immediate,
    /// A console, where a read waits for Enter.
    Console,
}

/// Classify stdin by its file type before peeking, so a console is never
/// mistaken for something a read cannot block on, and a pipe that fails to
/// peek for another reason than a closed writer is an error.
#[cfg(windows)]
fn peek_stdin() -> io::Result<Peek> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Console::GetConsoleMode;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let handle = io::stdin().as_raw_handle();
    let mut mode = 0;
    // SAFETY: both calls only query the handle; a handle of another kind or
    // a closed one makes them fail, and the out pointer is valid.
    match unsafe { GetFileType(handle) } {
        FILE_TYPE_PIPE => {}
        // The null device is a character device too, but has no console mode.
        FILE_TYPE_CHAR if unsafe { GetConsoleMode(handle, &mut mode) } != 0 => {
            return Ok(Peek::Console);
        }
        _ => return Ok(Peek::Immediate),
    }
    let mut pending = 0u32;
    // SAFETY: the handle is stdin's and the one out pointer is valid.
    let peeked = unsafe {
        PeekNamedPipe(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut pending,
            std::ptr::null_mut(),
        )
    };
    if peeked != 0 {
        return Ok(Peek::Pending(u64::from(pending)));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
        Ok(Peek::Ended)
    } else {
        Err(error)
    }
}

#[cfg(windows)]
pub fn stdin_pending() -> Option<u64> {
    match peek_stdin() {
        Ok(Peek::Pending(pending)) => Some(pending),
        Ok(Peek::Ended) => Some(0),
        Ok(Peek::Immediate | Peek::Console) | Err(_) => None,
    }
}

/// Windows has no `poll` for pipes, so this checks every millisecond.
#[cfg(windows)]
pub fn wait_for_stdin(millis: u64) -> io::Result<Readiness> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_millis(millis);
    loop {
        match peek_stdin()? {
            Peek::Console => return Ok(Readiness::Console),
            Peek::Ended | Peek::Immediate | Peek::Pending(1..) => return Ok(Readiness::Ready),
            Peek::Pending(0) if Instant::now() >= deadline => return Ok(Readiness::Waiting),
            Peek::Pending(0) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

/// Two standard slots that share one handle, as `2>&1` makes them. The check
/// rewrites the process's standard handles, so it runs in a child process of
/// its own and leaves the test harness's slots alone.
#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };

    const CHILD: &str = "FAKE_CLI_SHARED_HANDLE_CHILD";
    const NAME: &str = "stdio::tests::a_handle_shared_by_two_slots_closes_with_the_last_slot";

    fn open(handle: HANDLE) -> bool {
        let mut flags = 0u32;
        // SAFETY: the out pointer is valid; a closed handle just fails.
        unsafe { GetHandleInformation(handle, &mut flags) != 0 }
    }

    fn shared_handle_check() {
        let (_reader, writer) = std::io::pipe().unwrap();
        // The raw handle is ours to close now; the writer no longer owns it.
        let handle = writer.into_raw_handle();
        // SAFETY: both slots get one open handle that this process owns.
        unsafe {
            assert_ne!(SetStdHandle(STD_OUTPUT_HANDLE, handle), 0);
            assert_ne!(SetStdHandle(STD_ERROR_HANDLE, handle), 0);
        }
        close(&[Stream::Stdout]).unwrap();
        // SAFETY: reading a slot touches no memory of ours.
        assert!(unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }.is_null());
        assert_eq!(unsafe { GetStdHandle(STD_ERROR_HANDLE) }, handle);
        assert!(open(handle), "stderr's handle was closed under it");
        close(&[Stream::Stderr]).unwrap();
        assert!(unsafe { GetStdHandle(STD_ERROR_HANDLE) }.is_null());
        assert!(!open(handle), "the last slot should have closed the handle");
    }

    #[test]
    fn a_handle_shared_by_two_slots_closes_with_the_last_slot() {
        if std::env::var_os(CHILD).is_some() {
            return shared_handle_check();
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "the child check failed");
    }
}
