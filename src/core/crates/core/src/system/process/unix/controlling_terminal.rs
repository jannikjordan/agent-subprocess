//! Attach to the caller's controlling terminal independently of the SDK pipes.

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

pub(super) struct Console {
    file: File,
    foreground: libc::pid_t,
    settings: libc::termios,
    child: Option<libc::pid_t>,
}

impl Console {
    pub(super) fn open(foreground: libc::pid_t) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
            .open("/dev/tty")?;
        let fd = file.as_raw_fd();
        // SAFETY: this reads the foreground group without changing the terminal.
        if foreground <= 0 || unsafe { libc::tcgetpgrp(fd) } != foreground {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let mut settings = std::mem::MaybeUninit::uninit();
        // SAFETY: tcgetattr initializes the output on success.
        let settings = unsafe {
            if libc::tcgetattr(fd, settings.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            settings.assume_init()
        };
        Ok(Self {
            file,
            foreground,
            settings,
            child: None,
        })
    }

    pub(super) fn fd(&self) -> libc::c_int {
        self.file.as_raw_fd()
    }

    pub(super) fn foreground(&mut self, child: libc::pid_t) -> io::Result<()> {
        let fd = self.fd();
        if with_sigttou_blocked(|| {
            // SAFETY: the owner keeps the terminal open for both syscalls.
            unsafe { libc::tcgetpgrp(fd) == self.foreground && libc::tcsetpgrp(fd, child) == 0 }
        }) {
            self.child = Some(child);
            Ok(())
        } else {
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

impl Console {
    pub(super) fn restore(&mut self) -> io::Result<()> {
        let Some(child) = self.child.take() else {
            return Ok(());
        };
        let fd = self.fd();
        let mut outcome = Err(io::ErrorKind::Unsupported.into());
        with_sigttou_blocked(|| {
            // SAFETY: the owned descriptor refers to the original terminal.
            let current = unsafe { libc::tcgetpgrp(fd) };
            if current != child && current != self.foreground {
                return false;
            }
            // Restore both parts even when one fails.
            let modes = retry(|| unsafe { libc::tcsetattr(fd, libc::TCSANOW, &self.settings) });
            let group = retry(|| unsafe { libc::tcsetpgrp(fd, self.foreground) });
            outcome = modes.and(group);
            true
        });
        outcome
    }
}

fn retry(mut call: impl FnMut() -> libc::c_int) -> io::Result<()> {
    loop {
        if call() == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn with_sigttou_blocked(operation: impl FnOnce() -> bool) -> bool {
    // SAFETY: sigemptyset and pthread_sigmask initialize their outputs.
    unsafe {
        let mut mask = std::mem::zeroed();
        let mut old = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGTTOU);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut old) != 0 {
            return false;
        }
        let result = operation();
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        result
    }
}
