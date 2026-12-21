//! A terminal success crosses the same generation fence as broker commits.

use super::{Policy, revoked, unsupported};
use crate::failure::Failure;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::time::Duration;

struct AtomicPipe<'a> {
    fd: BorrowedFd<'a>,
    flags: libc::c_int,
    capacity: usize,
}

impl<'a> AtomicPipe<'a> {
    fn new(fd: BorrowedFd<'a>) -> io::Result<Self> {
        let raw = fd.as_raw_fd();
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fd is borrowed and stat has space for the result.
        if unsafe { libc::fstat(raw, stat.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fstat initialized stat on success.
        if unsafe { stat.assume_init() }.st_mode & libc::S_IFMT != libc::S_IFIFO {
            return Err(io::Error::other("app tools output requires a pipe"));
        }
        // SAFETY: raw remains open for all descriptor operations.
        let (flags, capacity) = unsafe {
            (
                libc::fcntl(raw, libc::F_GETFL),
                libc::fpathconf(raw, libc::_PC_PIPE_BUF),
            )
        };
        if flags < 0 || capacity <= 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the core writer exclusively owns writes to this pipe endpoint.
        if unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd,
            flags,
            capacity: capacity as usize,
        })
    }

    fn write(&self, frame: &[u8]) -> io::Result<()> {
        debug_assert!(frame.len() <= self.capacity);
        // SAFETY: frame is live and fd is open. A nonblocking pipe write up to
        // PIPE_BUF publishes the entire record or leaves the pipe untouched.
        let written =
            unsafe { libc::write(self.fd.as_raw_fd(), frame.as_ptr().cast(), frame.len()) };
        if written == frame.len() as isize {
            Ok(())
        } else if written == -1 {
            Err(io::Error::last_os_error())
        } else {
            Err(io::Error::other(
                "app tools frame was not written atomically",
            ))
        }
    }
}

impl Drop for AtomicPipe<'_> {
    fn drop(&mut self) {
        // SAFETY: fd still names the writer's open descriptor.
        unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_SETFL, self.flags) };
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn stdout(policy: &Policy, frame: &[u8]) -> Result<(), Failure> {
    // SAFETY: the core owns stdout until its sole writer thread exits.
    let fd = unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };
    let result = publish(fd, policy, frame);
    if result.is_err()
        && policy.while_live(|| ()).is_none()
        && let Some(delivery) = policy.fence_delivery()
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while delivery.borrow().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform;
    use crate::process;
    use crate::providers::claude_session::app_tools::policy;
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};
    use std::sync::Arc;
    use tokio::time::Instant;

    fn pipe() -> (File, OwnedFd) {
        let mut fds = [-1; 2];
        // SAFETY: pipe initializes exactly two descriptor slots.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: pipe succeeded and each live end is owned separately.
        unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    #[tokio::test]
    async fn revoked_success_waiting_on_a_full_pipe_publishes_no_bytes() {
        verify_backpressure(false).await;
    }

    #[tokio::test]
    async fn renewed_generation_invalidates_blocked_publication_and_commit() {
        verify_backpressure(true).await;
    }

    async fn verify_backpressure(change_generation: bool) {
        let dir = platform::TemporaryDirectory::for_test();
        let executable = platform::resolve(&std::env::current_exe().unwrap()).unwrap();
        let source = policy::fixture(dir.path(), &executable, "fixture".into());
        let argv = [executable.to_str().unwrap().to_owned(), "fixture".into()];
        let (_handle, stop) = process::stop_channel();
        let deadline = Instant::now() + Duration::from_secs(10);
        let policy = policy::TEST_SOURCES
            .scope(
                source.clone(),
                Policy::acquire(
                    platform::current().unwrap(),
                    Some(&argv),
                    None,
                    &stop,
                    deadline,
                ),
            )
            .await
            .unwrap();
        let (mut reader, writer) = pipe();
        let (fill, chunks) = {
            let pipe = AtomicPipe::new(writer.as_fd()).unwrap();
            let fill = vec![b'x'; pipe.capacity];
            let mut chunks = 0;
            while pipe.write(&fill).is_ok() {
                chunks += 1;
            }
            assert!(chunks > 0);
            (fill, chunks)
        };
        let worker_policy = Arc::clone(&policy);
        let (finished, result) = std::sync::mpsc::channel();
        let publishing = std::thread::spawn(move || {
            finished
                .send(publish(
                    writer.as_fd(),
                    &worker_policy,
                    b"{\"status\":\"succeeded\"}\n",
                ))
                .unwrap();
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        if change_generation {
            source.modify("policy_generation", serde_json::json!("next"));
        } else {
            policy.fence();
        }
        assert!(
            policy
                .under_generation(|| panic!("revoked commit entered the fence"))
                .is_err()
        );
        let mut released = vec![0; fill.len()];
        reader.read_exact(&mut released).unwrap();
        assert_eq!(released, fill);
        assert_eq!(
            result
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap_err()
                .reason(),
            Some("app_tools_revoked")
        );
        publishing.join().unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, fill.repeat(chunks - 1));
    }
}

fn publish(fd: BorrowedFd<'_>, policy: &Policy, frame: &[u8]) -> Result<(), Failure> {
    let pipe = AtomicPipe::new(fd)
        .map_err(|_| unsupported("App tools success requires an atomic output pipe."))?;
    if frame.len() > pipe.capacity {
        return Err(unsupported(
            "The app tools success frame exceeds the atomic output pipe limit.",
        ));
    }
    loop {
        match policy.under_generation(|| pipe.write(frame))? {
            Ok(()) => return Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                // Recheck the supervisor generation before retrying. Neither
                // the flock nor the local revoke fence is held during the wait.
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return Err(revoked()),
        }
    }
}
