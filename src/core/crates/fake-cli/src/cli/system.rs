//! What a step does to the fake's own process, its terminal and its locks.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::thread;
#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(unix)]
pub(crate) fn change_terminal_mode() -> Result<(), String> {
    // SAFETY: tcgetattr initializes the settings on success.
    unsafe {
        let mut settings = std::mem::MaybeUninit::uninit();
        if libc::tcgetattr(0, settings.as_mut_ptr()) == 0 {
            let mut settings = settings.assume_init();
            settings.c_lflag ^= libc::ECHO;
            if libc::tcsetattr(0, libc::TCSANOW, &settings) == 0 {
                return Ok(());
            }
        }
    }
    Err(io::Error::last_os_error().to_string())
}

#[cfg(windows)]
pub(crate) fn change_terminal_mode() -> Result<(), String> {
    use windows_sys::Win32::System::Console::{
        ENABLE_WINDOW_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };
    let mut mode = 0;
    // SAFETY: GetConsoleMode writes to a valid mode slot.
    unsafe {
        let input = GetStdHandle(STD_INPUT_HANDLE);
        if GetConsoleMode(input, &mut mode) != 0
            && SetConsoleMode(input, mode ^ ENABLE_WINDOW_INPUT) != 0
        {
            return Ok(());
        }
    }
    Err(io::Error::last_os_error().to_string())
}

/// True when this process has file descriptor `descriptor` open. POSIX only;
/// Windows reports false.
pub(crate) fn descriptor_open(descriptor: u64) -> bool {
    // Linux links /dev/fd to /proc/self/fd; macOS serves it from fdesc.
    cfg!(unix) && fs::symlink_metadata(format!("/dev/fd/{descriptor}")).is_ok()
}

pub(crate) fn hold_lock(path: &Path) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| format!("open lock {}: {error}", path.display()))?;
    file.lock()
        .map_err(|error| format!("lock {}: {error}", path.display()))?;
    // The lock must last as long as this process, so its handle is never closed.
    std::mem::forget(file);
    Ok(())
}

#[cfg(unix)]
pub(crate) fn ignore_sigterm() {
    // Declared here to avoid a libc dependency. SIGTERM is 15 on Linux and macOS.
    unsafe extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIGTERM: i32 = 15;
    const SIG_IGN: usize = 1;
    // SAFETY: installs the predefined ignore disposition; no Rust handler runs.
    unsafe {
        signal(SIGTERM, SIG_IGN);
    }
}

/// Start a new session, which also leaves the provider's process group.
#[cfg(unix)]
pub(crate) fn start_session() -> Result<(), String> {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    // SAFETY: setsid only changes this process's session and group.
    if unsafe { setsid() } < 0 {
        return Err(format!("setsid: {}", io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn start_session() -> Result<(), String> {
    Err("setsid is POSIX only".to_owned())
}

/// End only the main thread while another thread keeps the process alive,
/// so the process shows as a zombie leader with a live thread. Linux only.
///
/// The raw `exit` system call ends the calling thread without unwinding,
/// so no Rust frame is skipped; the process's descriptors and locks stay.
#[cfg(target_os = "linux")]
pub(crate) fn exit_main_thread() -> Result<(), String> {
    unsafe extern "C" {
        fn syscall(number: i64, ...) -> i64;
    }
    #[cfg(target_arch = "x86_64")]
    const SYS_EXIT: i64 = 60;
    #[cfg(target_arch = "aarch64")]
    const SYS_EXIT: i64 = 93;
    thread::spawn(|| {
        loop {
            thread::sleep(Duration::from_secs(3600));
        }
    });
    // SAFETY: ends this thread only; nothing on its stack is used again.
    unsafe {
        syscall(SYS_EXIT, 0i64);
    }
    Err("the main thread did not exit".to_owned())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn exit_main_thread() -> Result<(), String> {
    Err("exit_main_thread is Linux only".to_owned())
}

/// Make this process non-dumpable, which hides it under `hidepid` and
/// denies its `/proc` files to its own user.
#[cfg(target_os = "linux")]
pub(crate) fn non_dumpable() -> Result<(), String> {
    unsafe extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }
    const PR_SET_DUMPABLE: i32 = 4;
    // SAFETY: prctl with an integer flag changes only this process.
    if unsafe { prctl(PR_SET_DUMPABLE, 0u64, 0u64, 0u64, 0u64) } == 0 {
        Ok(())
    } else {
        Err(format!("prctl failed: {}", io::Error::last_os_error()))
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn non_dumpable() -> Result<(), String> {
    Err("non_dumpable is Linux only".to_owned())
}

#[cfg(not(unix))]
pub(crate) fn ignore_sigterm() {
    // Windows ends job members without a signal, so there is nothing to ignore.
}
