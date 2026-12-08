//! The parent of this process, so a test can prove which process started a fake.

use std::path::PathBuf;

/// The parent process: its PID and, when readable, its executable. The PID
/// is looked up once and the executable is read for that same PID, so the
/// two fields cannot describe different parents.
pub struct Parent {
    pub pid: u32,
    pub executable: Option<PathBuf>,
}

/// The parent of this process, `None` when the platform cannot say.
pub fn parent() -> Option<Parent> {
    let pid = parent_pid()?;
    Some(Parent {
        pid,
        executable: executable_of(pid),
    })
}

#[cfg(unix)]
fn parent_pid() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

/// The parent's PID from a ToolHelp process snapshot (Windows has no direct call).
#[cfg(windows)]
fn parent_pid() -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    let own = std::process::id();
    // SAFETY: a process snapshot takes no process ID.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: an all-zero entry is valid once its size is set.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut parent = None;
    // SAFETY: the snapshot is open and the entry's size is set.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32ProcessID == own {
            parent = Some(entry.th32ParentProcessID);
            break;
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: the snapshot handle is open and not used again.
    unsafe { CloseHandle(snapshot) };
    parent
}

/// The executable image of the process `pid`, `None` when it cannot be read.
#[cfg(target_os = "linux")]
fn executable_of(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(target_os = "macos")]
fn executable_of(pid: u32) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    // PROC_PIDPATHINFO_MAXSIZE in libproc.h is 4 * MAXPATHLEN.
    let mut buffer = vec![0u8; 4096];
    // SAFETY: the buffer is writable for the length given.
    let length = unsafe {
        libc::proc_pidpath(
            i32::try_from(pid).ok()?,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    let length = usize::try_from(length).ok().filter(|&length| length > 0)?;
    buffer.truncate(length);
    Some(PathBuf::from(OsString::from_vec(buffer)))
}

#[cfg(windows)]
fn executable_of(pid: u32) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    // SAFETY: opening a process by ID has no memory preconditions.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    // 32,767 UTF-16 units is the longest path Windows supports.
    let mut buffer = vec![0u16; 32_768];
    let mut length = buffer.len() as u32;
    // SAFETY: the buffer is writable for `length` units and the handle is open.
    let read = unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut length) };
    // SAFETY: the process handle is open and not used again.
    unsafe { CloseHandle(process) };
    (read != 0).then(|| PathBuf::from(OsString::from_wide(&buffer[..length as usize])))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn executable_of(_pid: u32) -> Option<PathBuf> {
    None
}
