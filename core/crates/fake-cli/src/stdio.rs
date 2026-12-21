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

/// Stdout without the standard library's automatic flush at a newline.
pub fn unbuffered_stdout() -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(File::from(io::stdout().as_fd().try_clone_to_owned()?))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(File::from(io::stdout().as_handle().try_clone_to_owned()?))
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
    /// Stdin is a Windows handle the fake cannot wait on: a console (a read
    /// waits for Enter), a socket, a serial port or another device. Nothing
    /// tells in advance whether a read there would block, so none may start.
    /// POSIX polls every kind of descriptor and never gives this.
    Unsupported,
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

/// What a read of a handle would meet now.
#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
enum Peek {
    /// A pipe holding this many unread bytes.
    Pending(u64),
    /// A pipe whose writer closed it (`ERROR_BROKEN_PIPE`).
    Ended,
    /// A disk file, the null device or a handle that is not usable: a read
    /// returns at once, with data, end of file or an error.
    Immediate,
    /// A handle no read may start on; see [`Readiness::Unsupported`].
    Unsupported,
}

/// Classify a handle by its file type before peeking. `GetFileType` calls a
/// socket a pipe too, and every character device but the null device can
/// block a read, so each kind gets its own outcome; only a real pipe that
/// fails to peek for another reason than a closed writer is an error.
#[cfg(windows)]
fn peek(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<Peek> {
    use windows_sys::Win32::Foundation::{GetLastError, NO_ERROR};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE, FILE_TYPE_UNKNOWN, GetFileType,
    };
    // SAFETY: GetFileType and GetLastError only query; a bad handle fails.
    match unsafe { GetFileType(handle) } {
        FILE_TYPE_PIPE => peek_pipe(handle),
        FILE_TYPE_DISK => Ok(Peek::Immediate),
        FILE_TYPE_CHAR if is_null_device(handle) => Ok(Peek::Immediate),
        FILE_TYPE_CHAR => Ok(Peek::Unsupported),
        // A valid handle of a type Windows does not know.
        FILE_TYPE_UNKNOWN if unsafe { GetLastError() } == NO_ERROR => Ok(Peek::Unsupported),
        _ => Ok(Peek::Immediate),
    }
}

/// Peek a handle that `GetFileType` calls a pipe. A socket fails the peek,
/// but so does a real pipe without read access; only a handle that Winsock
/// confirms as a socket is unsupported, and any other failure is an error.
#[cfg(windows)]
fn peek_pipe(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<Peek> {
    use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let null = std::ptr::null_mut();
    let mut pending = 0u32;
    // SAFETY: the one out pointer is valid; the others are null, as allowed.
    if unsafe { PeekNamedPipe(handle, null, 0, null.cast(), &mut pending, null.cast()) } != 0 {
        return Ok(Peek::Pending(u64::from(pending)));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
        return Ok(Peek::Ended);
    }
    if is_socket(handle) {
        Ok(Peek::Unsupported)
    } else {
        Err(error)
    }
}

/// True when Winsock knows the handle as a socket.
#[cfg(windows)]
fn is_socket(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
    use windows_sys::Win32::Networking::WinSock::{
        SO_TYPE, SOCKET, SOL_SOCKET, WSADATA, WSAStartup, getsockopt,
    };
    // Winsock answers only after a start. Starts are counted and the fake
    // never stops Winsock, so a repeated start is harmless.
    // SAFETY: WSADATA is plain data that the call fills.
    let mut data: WSADATA = unsafe { std::mem::zeroed() };
    // SAFETY: the out pointer is valid.
    if unsafe { WSAStartup(0x0202, &mut data) } != 0 {
        return false;
    }
    let mut kind = 0i32;
    let mut size = size_of::<i32>() as i32;
    // SAFETY: the option buffer holds `size` bytes; any handle may be asked.
    unsafe {
        getsockopt(
            handle as SOCKET,
            SOL_SOCKET,
            SO_TYPE,
            (&raw mut kind).cast(),
            &mut size,
        ) == 0
    }
}

/// True when the handle is the null device, the one character device whose
/// read returns at once.
#[cfg(windows)]
fn is_null_device(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
    use windows_sys::Wdk::Storage::FileSystem::{
        FileFsDeviceInformation, NtQueryVolumeInformationFile,
    };
    use windows_sys::Wdk::System::SystemServices::FILE_FS_DEVICE_INFORMATION;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    use windows_sys::Win32::System::Ioctl::FILE_DEVICE_NULL;
    let mut status = IO_STATUS_BLOCK::default();
    let mut device = FILE_FS_DEVICE_INFORMATION::default();
    // SAFETY: both out structures are valid for the length given.
    let queried = unsafe {
        NtQueryVolumeInformationFile(
            handle,
            &mut status,
            (&raw mut device).cast(),
            size_of::<FILE_FS_DEVICE_INFORMATION>() as u32,
            FileFsDeviceInformation,
        )
    };
    queried >= 0 && device.DeviceType == FILE_DEVICE_NULL
}

#[cfg(windows)]
fn peek_stdin() -> io::Result<Peek> {
    use std::os::windows::io::AsRawHandle;
    peek(io::stdin().as_raw_handle())
}

#[cfg(windows)]
pub fn stdin_pending() -> Option<u64> {
    match peek_stdin() {
        Ok(Peek::Pending(pending)) => Some(pending),
        Ok(Peek::Ended) => Some(0),
        Ok(Peek::Immediate | Peek::Unsupported) | Err(_) => None,
    }
}

/// Windows has no `poll` for pipes, so this checks every millisecond.
#[cfg(windows)]
pub fn wait_for_stdin(millis: u64) -> io::Result<Readiness> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_millis(millis);
    loop {
        match peek_stdin()? {
            Peek::Unsupported => return Ok(Readiness::Unsupported),
            Peek::Ended | Peek::Immediate | Peek::Pending(1..) => return Ok(Readiness::Ready),
            Peek::Pending(0) if Instant::now() >= deadline => return Ok(Readiness::Waiting),
            Peek::Pending(0) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

/// Each kind of handle stdin can be gets its outcome. A console needs a
/// console of its own; the fake core's tests cover it.
#[cfg(all(test, windows))]
mod peek_tests {
    use super::{Peek, peek};
    use std::io::Write;
    use std::os::windows::io::{AsRawHandle, AsRawSocket, FromRawHandle, OwnedHandle};

    #[test]
    fn pipes_report_pending_bytes_and_their_end() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        assert_eq!(peek(reader.as_raw_handle()).unwrap(), Peek::Pending(0));
        writer.write_all(b"abc").unwrap();
        assert_eq!(peek(reader.as_raw_handle()).unwrap(), Peek::Pending(3));
    }

    #[test]
    fn an_empty_pipe_without_a_writer_has_ended() {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(writer);
        assert_eq!(peek(reader.as_raw_handle()).unwrap(), Peek::Ended);
    }

    #[test]
    fn files_and_the_null_device_read_at_once() {
        let path = std::env::temp_dir().join(format!("peek-{}", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        assert_eq!(peek(file.as_raw_handle()).unwrap(), Peek::Immediate);
        drop(file);
        std::fs::remove_file(path).unwrap();
        let null = std::fs::File::open("NUL").unwrap();
        assert_eq!(peek(null.as_raw_handle()).unwrap(), Peek::Immediate);
    }

    #[test]
    fn a_socket_is_unsupported_although_windows_calls_it_a_pipe() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let handle = socket.as_raw_socket() as windows_sys::Win32::Foundation::HANDLE;
        assert_eq!(peek(handle).unwrap(), Peek::Unsupported);
    }

    /// A new inbound named pipe server and its NUL-terminated name.
    fn inbound_server() -> (OwnedHandle, Vec<u16>) {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_INBOUND;
        use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT};
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name: Vec<u16> = format!(r"\\.\pipe\fake-cli-peek-{}-{unique}", std::process::id())
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: the name is NUL-terminated and no security attributes are given.
        let server = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_INBOUND,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                0,
                0,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(server, INVALID_HANDLE_VALUE);
        // SAFETY: the handle is open and owned by nothing else.
        (unsafe { OwnedHandle::from_raw_handle(server) }, name)
    }

    /// A named pipe that waits for its client cannot be peeked, and that
    /// failure is an error, not a reason to read.
    #[test]
    fn a_listening_pipe_is_an_error() {
        let (server, _name) = inbound_server();
        assert!(peek(server.as_raw_handle()).is_err());
    }

    /// The client end of an inbound pipe is write-only, so it can be neither
    /// peeked nor read: an error, not an unsupported handle to skip.
    #[test]
    fn a_write_only_pipe_is_an_error() {
        let (_server, name) = inbound_server();
        let name = String::from_utf16(&name[..name.len() - 1]).unwrap();
        let client = std::fs::OpenOptions::new().write(true).open(name).unwrap();
        assert!(peek(client.as_raw_handle()).is_err());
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
