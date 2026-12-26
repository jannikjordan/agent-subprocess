//! The job object: create it, keep handles to its members and list processes.

use super::*;

pub(super) fn contain_error() -> Error {
    Failure::new(
        "provider_error",
        "Windows could not contain the provider process.",
    )
    .into()
}

pub(super) fn create_job() -> Result<Owned> {
    #[cfg(debug_assertions)]
    if hooks::enabled(hooks::FAIL_JOB) {
        return Err(contain_error());
    }
    // SAFETY: null attributes create an unnamed job whose handle is not inheritable.
    let job = Owned(unsafe { CreateJobObjectW(ptr::null(), ptr::null()) });
    if job.0.is_null() {
        return Err(contain_error());
    }
    // SAFETY: an all-zero limit structure is valid; only the flag is set.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the pointer and size describe `limits`.
    let set = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    check(set).map_err(|_| contain_error())?;
    Ok(job)
}

/// A handle to `job` without the right to assign processes, for the
/// [`hooks::FAIL_ASSIGN`] test hook.
#[cfg(debug_assertions)]
fn query_only(job: &Owned) -> Result<Owned> {
    // winnt.h; the only job right this handle keeps.
    const JOB_OBJECT_QUERY: u32 = 0x0004;
    let mut limited: HANDLE = ptr::null_mut();
    // SAFETY: duplicates our own open handle within this process.
    let duplicated = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            job.0,
            GetCurrentProcess(),
            &mut limited,
            JOB_OBJECT_QUERY,
            0,
            0,
        )
    };
    check(duplicated).map_err(|_| contain_error())?;
    Ok(Owned(limited))
}

/// Override the job handle when a debug test exercises assignment failure.
pub(super) fn assignment_override(
    #[cfg_attr(not(debug_assertions), allow(unused_variables))] job: &Owned,
) -> Result<Option<Owned>> {
    #[cfg(debug_assertions)]
    if hooks::enabled(hooks::FAIL_ASSIGN) {
        return query_only(job).map(Some);
    }
    Ok(None)
}

/// What an attempt to retain a process seen in a job found.
pub(super) enum Retained {
    /// A live member, with a handle that signals once it has terminated.
    Member(Owned),
    /// The process no longer exists: its ID is free, belongs to a process
    /// outside the job (so the original was deleted), or it terminated.
    Gone,
    /// It could not be opened for lack of access.
    Denied,
    /// It could not be opened or checked; try again later.
    Unknown,
}

/// Open the process `pid` and check that it is in `job`.
pub(super) fn retain(job: HANDLE, pid: u32, label: &str) -> Retained {
    if hooks::track_fault(label) {
        return Retained::Unknown;
    }
    // SAFETY: opens a new handle that `Owned` closes.
    let handle = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if handle.is_null() {
        // A process ID is freed only when the process object is deleted.
        return match io::Error::last_os_error().raw_os_error() {
            Some(code) if code == ERROR_INVALID_PARAMETER as i32 => Retained::Gone,
            Some(code) if code == ERROR_ACCESS_DENIED as i32 => Retained::Denied,
            _ => Retained::Unknown,
        };
    }
    let handle = Owned(handle);
    let mut inside = 0;
    // SAFETY: both handles are open.
    if unsafe { IsProcessInJob(handle.0, job, &mut inside) } == 0 {
        return Retained::Unknown;
    }
    if inside == 0 || handle.signaled() {
        Retained::Gone
    } else {
        Retained::Member(handle)
    }
}

/// Every process on the system with its parent's ID, from a ToolHelp
/// snapshot. `None` unless the whole snapshot was read.
///
/// `Process32NextW` reports the end of the list with `ERROR_NO_MORE_FILES`;
/// any other failure leaves the list partial
/// (<https://learn.microsoft.com/en-us/windows/win32/api/tlhelp32/nf-tlhelp32-process32nextw>).
/// A list without the core itself is not a complete snapshot either.
pub(super) fn system_processes() -> Option<Vec<(u32, u32)>> {
    snapshot_processes(|entry| Some((entry.th32ProcessID, entry.th32ParentProcessID)))
}

pub(in crate::system::process) fn provider_writer_detected(matches: impl Fn(&str) -> bool) -> bool {
    let own = std::process::id();
    snapshot_processes(|entry| {
        if entry.th32ParentProcessID == own {
            return None;
        }
        let end = entry
            .szExeFile
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(entry.szExeFile.len());
        matches(&String::from_utf16_lossy(&entry.szExeFile[..end])).then_some(())
    })
    .is_none_or(|found| !found.is_empty())
}

fn snapshot_processes<T>(select: impl Fn(&PROCESSENTRY32W) -> Option<T>) -> Option<Vec<T>> {
    // SAFETY: a process snapshot takes no process ID.
    let snapshot = Owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) });
    if snapshot.0 == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: an all-zero entry is valid once its size is set.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut processes = Vec::new();
    // SAFETY: the snapshot is open and the entry's size is set.
    if unsafe { Process32FirstW(snapshot.0, &mut entry) } == 0 {
        return None;
    }
    let mut own_seen = false;
    loop {
        own_seen |= entry.th32ProcessID == std::process::id();
        processes.extend(select(&entry));
        // SAFETY: as above.
        if unsafe { Process32NextW(snapshot.0, &mut entry) } == 0 {
            break;
        }
    }
    if io::Error::last_os_error().raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return None;
    }
    own_seen.then_some(processes)
}

/// True when any of the `denied` processes descends from one of `roots`.
pub(super) fn refuses_a_descendant(denied: &[u32], parents: &HashMap<u32, u32>, roots: &[u32]) -> bool {
    denied.iter().any(|&pid| descends_from(pid, parents, roots))
}

/// True when `pid`'s chain of parents reaches one of `roots`.
///
/// A snapshot entry records the ID of the process that created it
/// (<https://learn.microsoft.com/en-us/windows/win32/api/tlhelp32/ns-tlhelp32-processentry32w>).
/// The walk stops at a parent that is not in the snapshot, and at a cycle,
/// which a reused ID can form.
pub(super) fn descends_from(pid: u32, parents: &HashMap<u32, u32>, roots: &[u32]) -> bool {
    let mut seen = HashSet::new();
    let mut current = pid;
    loop {
        if roots.contains(&current) {
            return true;
        }
        if !seen.insert(current) {
            return false;
        }
        match parents.get(&current) {
            Some(&parent) => current = parent,
            None => return false,
        }
    }
}

/// The process IDs the job lists now.
pub(super) fn process_ids(job: HANDLE) -> Option<Vec<u32>> {
    let header =
        std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
    let mut capacity = 64;
    loop {
        let mut buffer = vec![0usize; header + capacity];
        // SAFETY: the buffer is aligned for the list and its size is passed.
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                buffer.as_mut_ptr().cast(),
                size_of_val(buffer.as_slice()) as u32,
                ptr::null_mut(),
            )
        };
        // SAFETY: the buffer starts with the list header.
        let list = unsafe { &*buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
        let assigned = list.NumberOfAssignedProcesses as usize;
        let listed = (list.NumberOfProcessIdsInList as usize).min(capacity);
        if ok == 0 {
            if io::Error::last_os_error().raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                return None;
            }
        } else if assigned <= listed {
            return Some(
                buffer[header..header + listed]
                    .iter()
                    .map(|&pid| pid as u32)
                    .collect(),
            );
        }
        // The list was cut short; ask again with more room.
        capacity = assigned.max(capacity * 2);
    }
}
