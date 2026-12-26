//! The named pipes that carry a child's streams.

use super::*;

static PIPE_SERIAL: AtomicU64 = AtomicU64::new(0);

const PIPE_OUTPUT_BUFFER_BYTES: u32 = 65_536;

/// A pipe whose parent end is an overlapped named pipe server and whose
/// child end is an inheritable synchronous handle.
pub(super) fn pipe(child_reads: bool) -> io::Result<(NamedPipeServer, Owned)> {
    let name = format!(
        r"\\.\pipe\agent-subprocess-core-{}-{}-{}",
        std::process::id(),
        PIPE_SERIAL.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    );
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .max_instances(1)
        .pipe_mode(PipeMode::Byte)
        .access_inbound(!child_reads)
        .access_outbound(child_reads)
        .out_buffer_size(PIPE_OUTPUT_BUFFER_BYTES)
        .create(&name)?;
    let access = if child_reads {
        GENERIC_READ | FILE_WRITE_ATTRIBUTES
    } else {
        GENERIC_WRITE | FILE_READ_ATTRIBUTES
    };
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };
    let path = wide(OsStr::new(&name));
    // SAFETY: the name is NUL terminated and the attributes outlive the call.
    let client = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            0,
            &attributes,
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if client == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let client = Owned(client);
    // The server registered while it was still listening, so no read is in
    // flight yet. Connecting with the client present finishes at once and
    // starts the first read; without it the pipe never reports data or EOF.
    let connected = {
        let mut connect = std::pin::pin!(server.connect());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match connect.as_mut().poll(&mut context) {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => Err(io::Error::other("the pipe did not connect")),
        }
    };
    connected?;
    Ok((server, client))
}

#[cfg(test)]
pub(crate) fn stdin_pipe_for_test() -> io::Result<(NamedPipeServer, std::fs::File, usize)> {
    pipe_for_test(true)
}

#[cfg(test)]
pub(super) fn pipe_for_test(child_reads: bool) -> io::Result<(NamedPipeServer, std::fs::File, usize)> {
    use std::os::windows::io::FromRawHandle;
    let (server, mut client) = pipe(child_reads)?;
    let handle = std::mem::replace(&mut client.0, ptr::null_mut());
    // SAFETY: the live client handle is now owned exclusively by the file.
    let client = unsafe { std::fs::File::from_raw_handle(handle) };
    // The write-only server handle cannot query pipe information.
    Ok((server, client, PIPE_OUTPUT_BUFFER_BYTES as usize))
}
