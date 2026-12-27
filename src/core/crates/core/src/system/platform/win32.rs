//! Win32 calls the platform helpers and their callers share.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_INFO_BY_HANDLE_CLASS, GetFileInformationByHandle,
    GetFileInformationByHandleEx,
};
use windows_sys::Win32::UI::Shell::{KF_FLAG_DEFAULT, KF_FLAG_DONT_VERIFY, KNOWN_FOLDER_FLAG};

/// Read a folder from the current Windows user profile.
pub(crate) fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    known_folder_for_token(id, std::ptr::null_mut(), KF_FLAG_DONT_VERIFY)
}

/// Read a known folder as Windows does by default: only one that exists.
pub(crate) fn existing_known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    known_folder_for_token(id, std::ptr::null_mut(), KF_FLAG_DEFAULT)
}

/// Read the known folder registered to the process account.
pub(crate) fn account_known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY};

    // The null-token lookup can expand profile settings using the process environment.
    // https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shgetknownfolderpath
    let token = process_token(TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_DUPLICATE).ok()?;
    known_folder_for_token(id, token.as_raw_handle(), KF_FLAG_DONT_VERIFY)
}

fn known_folder_for_token(
    id: &windows_sys::core::GUID,
    token: windows_sys::Win32::Foundation::HANDLE,
    flags: KNOWN_FOLDER_FLAG,
) -> Option<PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;

    let mut path = std::ptr::null_mut();
    // SAFETY: callers supply either a live token or null. The out pointer is valid.
    let status = unsafe { SHGetKnownFolderPath(id, flags as u32, token, &mut path) };
    let directory = if status >= 0 && !path.is_null() {
        // SAFETY: success returned a NUL-terminated UTF-16 allocation.
        Some(PathBuf::from(unsafe { wide_string(path) }))
    } else {
        None
    };
    // SAFETY: the API requires freeing the returned allocation even on failure.
    unsafe { CoTaskMemFree(path.cast()) };
    directory
}

/// The drive Windows is installed on, such as `C:`, asked of the system itself:
/// no environment variable changes the answer.
pub(crate) fn system_drive() -> Option<OsString> {
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

    let mut buffer = [0; 260];
    // SAFETY: the buffer holds the stated number of code units.
    let length = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if length == 0 || length as usize >= buffer.len() {
        return None;
    }
    // SAFETY: success wrote a NUL-terminated path into the buffer.
    let directory = PathBuf::from(unsafe { wide_string(buffer.as_ptr()) });
    match directory.components().next() {
        Some(Component::Prefix(prefix)) => Some(prefix.as_os_str().to_owned()),
        _ => None,
    }
}

/// Open the process account's token with the requested access.
pub(crate) fn process_token(
    access: windows_sys::Win32::Security::TOKEN_ACCESS_MASK,
) -> io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    // SAFETY: the out pointer is valid and success returns an owned token.
    if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

/// Copy a live NUL-terminated Windows string.
pub(crate) unsafe fn wide_string(path: *const u16) -> OsString {
    use std::os::windows::ffi::OsStringExt;
    // SAFETY: the caller guarantees the allocation extends through the NUL.
    unsafe {
        let mut end = path;
        while *end != 0 {
            end = end.add(1);
        }
        OsString::from_wide(std::slice::from_raw_parts(
            path,
            end.offset_from(path) as usize,
        ))
    }
}

pub(crate) fn wide_path(path: &Path) -> Vec<u16> {
    extended_length(path).into_iter().chain([0]).collect()
}

/// An absolute path in the extended-length form, so a direct Win32 call
/// accepts it beyond 260 units, as the standard library's own calls do.
fn extended_length(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let wide = path.as_os_str().encode_wide();
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) => r"\\?\".encode_utf16().chain(wide).collect(),
            // `\\server\share` becomes `\\?\UNC\server\share`.
            Prefix::UNC(..) => r"\\?\UNC".encode_utf16().chain(wide.skip(1)).collect(),
            _ => wide.collect(),
        },
        _ => wide.collect(),
    }
}

pub(crate) struct SecurityDescriptor(windows_sys::Win32::Security::PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    pub(crate) fn new(sddl: &str) -> io::Result<Self> {
        use windows_sys::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: the string is NUL-terminated and the out pointer is valid.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }

    pub(crate) fn attributes(&self) -> windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from the conversion above.
        unsafe { windows_sys::Win32::Foundation::LocalFree(self.0) };
    }
}

/// The attributes, link count and 64 bit identity of an open handle.
pub(crate) fn handle_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file handle and output buffer are live for the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// One information class of an open handle.
///
/// # Safety
/// `T` must be the output type of `class`.
pub(crate) unsafe fn handle_class<T: Default>(
    file: &File,
    class: FILE_INFO_BY_HANDLE_CLASS,
) -> io::Result<T> {
    let mut info = T::default();
    // SAFETY: the caller pairs the class with its output type and the handle is live.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            (&mut info as *mut T).cast(),
            size_of::<T>() as u32,
        )
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(info)
    }
}
