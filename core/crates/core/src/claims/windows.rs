use crate::platform;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{addr_of, null_mut};
use windows_sys::Win32::Foundation::{
    GENERIC_EXECUTE, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetTokenInformation, INHERIT_ONLY_ACE, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSID,
    TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinCreatorOwnerRightsSid,
    WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_ALWAYS, READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, FOLDERID_Profile};

pub(super) struct Namespace(Vec<usize>);

impl Namespace {
    pub(super) fn account_paths() -> Option<(PathBuf, PathBuf)> {
        Some((
            platform::known_folder(&FOLDERID_Profile)?,
            platform::known_folder(&FOLDERID_LocalAppData)?,
        ))
    }

    pub(super) fn new() -> io::Result<Self> {
        let mut token = null_mut();
        // SAFETY: the out pointer is valid and success returns an owned token.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        // Aligned storage for TOKEN_USER and the SID it points into.
        let mut data = vec![0usize; 32];
        let mut needed = 0;
        // SAFETY: the token and buffer remain valid throughout the call.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                data.as_mut_ptr().cast(),
                size_of_val(data.as_slice()) as u32,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(data))
    }

    fn user(&self) -> PSID {
        // SAFETY: TokenUser initialized the structure and the SID in this allocation.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn descriptor(&self, flags: &str) -> io::Result<platform::SecurityDescriptor> {
        let mut sid = null_mut();
        // SAFETY: the token SID and out pointer are valid.
        if unsafe { ConvertSidToStringSidW(self.user(), &mut sid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: success returned a NUL-terminated string owned by LocalFree.
        let name = unsafe { platform::wide_string(sid) }
            .to_string_lossy()
            .into_owned();
        unsafe { LocalFree(sid.cast()) };
        platform::SecurityDescriptor::new(&format!("O:{name}D:P(A;{flags};FA;;;{name})"))
    }

    pub(super) fn create_directory(&self, path: &Path) -> io::Result<()> {
        let descriptor = self.descriptor("OICI")?;
        let path = platform::wide_path(path);
        // SAFETY: the path and security attributes remain alive through this call.
        if unsafe { CreateDirectoryW(path.as_ptr(), &descriptor.attributes()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn verify_directory(&self, path: &Path, private: bool) -> io::Result<()> {
        let file = OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        self.verify(&file, true, private)
    }

    pub(super) fn open_file(&self, path: &Path) -> io::Result<File> {
        let descriptor = self.descriptor("")?;
        let path = platform::wide_path(path);
        // SAFETY: the path and descriptor stay alive and a successful handle is ours.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &descriptor.attributes(),
                OPEN_ALWAYS,
                FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_handle(handle) };
        self.verify(&file, false, true)?;
        Ok(file)
    }

    fn verify(&self, file: &File, directory: bool, private: bool) -> io::Result<()> {
        let info = file.metadata()?;
        if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || if directory {
                !info.is_dir()
            } else {
                !info.is_file() || info.len() != 0
            }
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (mut owner, mut acl, mut descriptor) = (null_mut(), null_mut(), null_mut());
        // SAFETY: the handle and out pointers are valid. Both outputs point into descriptor.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // SAFETY: the returned owner and ACL are valid until descriptor is freed.
        let allowed = unsafe { self.trusted(owner, private) && self.safe_acl(acl, private) };
        unsafe { LocalFree(descriptor) };
        if !allowed {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    unsafe fn trusted(&self, sid: PSID, private: bool) -> bool {
        !sid.is_null()
            && unsafe {
                EqualSid(sid, self.user()) != 0
                    || !private
                        && (IsWellKnownSid(sid, WinLocalSystemSid) != 0
                            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0)
            }
    }

    unsafe fn safe_acl(&self, acl: *const ACL, private: bool) -> bool {
        if acl.is_null() {
            return false;
        }
        const READ_ONLY: u32 =
            GENERIC_READ | GENERIC_EXECUTE | FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
        // SAFETY: GetSecurityInfo returned a valid ACL. GetAce locates each record in it.
        unsafe {
            (0..u32::from((*acl).AceCount)).all(|index| {
                let mut raw = null_mut::<c_void>();
                if GetAce(acl, index, &mut raw) == 0 {
                    return false;
                }
                let header = &*raw.cast::<ACE_HEADER>();
                if header.AceFlags & INHERIT_ONLY_ACE as u8 != 0 {
                    return true;
                }
                match u32::from(header.AceType) {
                    ACCESS_DENIED_ACE_TYPE => true,
                    ACCESS_ALLOWED_ACE_TYPE
                        if usize::from(header.AceSize) >= size_of::<ACCESS_ALLOWED_ACE>() =>
                    {
                        let ace = raw.cast::<ACCESS_ALLOWED_ACE>();
                        let sid = addr_of!((*ace).SidStart).cast_mut().cast();
                        (*ace).Mask & !READ_ONLY == 0
                            || self.trusted(sid, private)
                            || IsWellKnownSid(sid, WinCreatorOwnerRightsSid) != 0
                    }
                    _ => false,
                }
            })
        }
    }
}
