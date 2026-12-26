use super::{Access, Kind, Location, Namespace, Node, refused};
use crate::system::claims::{Container, drive_letter, verified_drive};
use std::ffi::{OsStr, OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    ERROR_NO_MORE_FILES, GENERIC_WRITE, HANDLE, NTSTATUS, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Security::{GetSecurityDescriptorControl, SE_DACL_PROTECTED};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_EXTD_DIR_INFO, FILE_ID_INFO,
    FILE_INFO_BY_HANDLE_CLASS, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FILE_TRAVERSE,
    FileDispositionInfo, FileDispositionInfoEx, FileIdExtdDirectoryRestartInfo, FileIdInfo,
    FileStandardInfo, GetDriveTypeW, GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
    GetVolumeNameForVolumeMountPointW, READ_CONTROL, SYNCHRONIZE, SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;
use windows_sys::Win32::UI::Shell::FOLDERID_Windows;

pub(super) type Id = (u64, [u8; 16]);

// The locked windows-sys build exposes NtCreateFile only behind unused WDK features.
#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root: HANDLE,
    name: *const UNICODE_STRING,
    flags: u32,
    descriptor: *const c_void,
    qos: *const c_void,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        handle: *mut HANDLE,
        access: u32,
        object: *const ObjectAttributes,
        status: *mut IO_STATUS_BLOCK,
        allocation: *const i64,
        attributes: u32,
        share: u32,
        disposition: u32,
        options: u32,
        ea: *const c_void,
        ea_len: u32,
    ) -> NTSTATUS;
}

const OPEN: u32 = 1;
const CREATE: u32 = 2;
const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

pub(super) fn location(path: &Path) -> io::Result<Location> {
    location_with(path, |drive| {
        // SAFETY: drive points to the terminated root for this call.
        unsafe { GetDriveTypeW(drive.as_ptr()) }
    })
}

pub(super) fn location_with(
    path: &Path,
    drive_type: impl FnOnce(&[u16]) -> u32,
) -> io::Result<Location> {
    let drive = verified_drive(path).ok_or_else(refused)?;
    let root = format!("{}:\\", char::from(drive));
    let wide: Vec<_> = root.encode_utf16().chain([0]).collect();
    if drive_type(&wide) != DRIVE_FIXED {
        return Err(refused());
    }
    // A volume GUID gives the verified volume one stable spelling through
    // validation, creation and CLI handoff, including for verbatim inputs.
    let mut buffer = [0u16; 64];
    // SAFETY: both buffers are live and wide is terminated.
    if unsafe {
        GetVolumeNameForVolumeMountPointW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: success supplies a terminated volume GUID path.
    let root = PathBuf::from(unsafe { super::super::wide_string(buffer.as_ptr()) });
    let relative = path
        .components()
        .skip(2)
        .try_fold(PathBuf::new(), |mut relative, part| {
            let Component::Normal(name) = part else {
                return Err(refused());
            };
            let bytes = name.as_encoded_bytes();
            if bytes.contains(&b':') || bytes.ends_with(b".") || bytes.ends_with(b" ") {
                return Err(refused());
            }
            relative.push(name);
            Ok(relative)
        })?;
    let profile_drive = super::super::known_folder(&FOLDERID_Windows)
        .as_deref()
        .and_then(drive_letter)
        == Some(drive);
    Ok(Location {
        root,
        relative,
        profile_drive,
    })
}

pub(super) fn open_root(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
        .share_mode(SHARE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Open a base or ancestor for the walk and hold it. Without `FILE_SHARE_DELETE`
/// nobody can rename or delete the directory while the handle lives, so a
/// verified shared base cannot be swapped before the profile is created. A
/// process that already holds DELETE access makes this fail, and the caller
/// falls back to the next base.
pub(super) fn open_pinned_root(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Child counterpart of `open_pinned_root`.
pub(super) fn open_pinned_child(parent: &File, name: &OsStr) -> io::Result<File> {
    open_at_with_options(
        parent,
        name,
        Kind::Directory,
        OPEN,
        0,
        null(),
        0,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    )
}

pub(super) fn open_workspace(path: &Path) -> io::Result<File> {
    open_root(&std::fs::canonicalize(path)?)
}

pub(super) fn verify_mount(file: &File, _access: Access) -> io::Result<()> {
    let mut name = [0u16; 16];
    // SAFETY: the live file handle and filesystem-name output buffer are valid.
    let status = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    const NTFS: [u16; 5] = [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0];
    if status != 0 && name.starts_with(&NTFS) {
        Ok(())
    } else {
        Err(refused())
    }
}

unsafe fn file_info<T: Default>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut info = T::default();
    // SAFETY: callers pair the class with its output type and the handle is live.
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

pub(super) fn identity(file: &File, kind: Kind) -> io::Result<Id> {
    let meta = file.metadata()?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || match kind {
            Kind::Directory => !meta.is_dir(),
            Kind::File => !meta.is_file(),
        }
    {
        return Err(refused());
    }
    if kind == Kind::File {
        // SAFETY: FileStandardInfo fills a FILE_STANDARD_INFO.
        let standard: FILE_STANDARD_INFO = unsafe { file_info(file, FileStandardInfo)? };
        if standard.NumberOfLinks != 1 || standard.DeletePending != 0 {
            return Err(refused());
        }
    }
    // SAFETY: FileIdInfo fills a FILE_ID_INFO.
    let id: FILE_ID_INFO = unsafe { file_info(file, FileIdInfo)? };
    Ok((id.VolumeSerialNumber, id.FileId.Identifier))
}

pub(super) fn verify(
    namespace: &Namespace,
    file: &File,
    _kind: Kind,
    access: Access,
    profile_container: bool,
) -> io::Result<()> {
    let private = access == Access::Private;
    let container = if profile_container {
        Container::DefaultProfile
    } else if !private {
        // Like a sticky directory on Unix: others may create entries here but
        // cannot replace ours.
        Container::SharedBase
    } else {
        Container::Regular
    };
    namespace.verify_acl(file, private, container, |descriptor| {
        let (mut control, mut revision) = (0, 0);
        // SAFETY: the descriptor provided by verify_acl and the out pointers are live.
        let read = unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) };
        !private || read != 0 && control & SE_DACL_PROTECTED != 0
    })
}

pub(super) fn open_child(parent: &File, name: &OsStr, kind: Kind) -> io::Result<File> {
    // Schema file pins outlive the writer. Data access on a retained handle
    // would require the CLI's read-only opener to share that access.
    open_at(parent, name, kind, OPEN, 0, null())
}

pub(super) fn open_read_file(parent: &File, name: &OsStr) -> io::Result<File> {
    open_at(parent, name, Kind::File, OPEN, FILE_READ_DATA, null())
}

pub(super) fn create(
    namespace: &Namespace,
    parent: &File,
    name: &OsStr,
    kind: Kind,
) -> io::Result<File> {
    let (inherit, access) = match kind {
        Kind::Directory => ("OICI", 0),
        Kind::File => ("", GENERIC_WRITE),
    };
    let descriptor = namespace.descriptor(inherit)?;
    open_at(
        parent,
        name,
        kind,
        CREATE,
        access,
        descriptor.attributes().lpSecurityDescriptor,
    )
}

fn open_at(
    parent: &File,
    name: &OsStr,
    kind: Kind,
    disposition: u32,
    access: u32,
    descriptor: *const c_void,
) -> io::Result<File> {
    open_at_with_options(
        parent,
        name,
        kind,
        disposition,
        access,
        descriptor,
        0,
        SHARE,
    )
}

fn open_at_with_options(
    parent: &File,
    name: &OsStr,
    kind: Kind,
    disposition: u32,
    access: u32,
    descriptor: *const c_void,
    options: u32,
    share: u32,
) -> io::Result<File> {
    const OBJ_CASE_INSENSITIVE: u32 = 0x40;
    const FILE_DIRECTORY_FILE: u32 = 1;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
    const FILE_OPEN_REPARSE_POINT: u32 = 0x20_0000;

    let wide: Vec<_> = name.encode_wide().collect();
    if wide.iter().any(|unit| matches!(*unit, 0 | 47 | 58 | 92)) {
        return Err(refused());
    }
    let bytes = u16::try_from(wide.len() * 2).map_err(|_| refused())?;
    let native = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: wide.as_ptr().cast_mut(),
    };
    let object = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root: parent.as_raw_handle(),
        name: &native,
        flags: OBJ_CASE_INSENSITIVE,
        descriptor,
        qos: null(),
    };
    let (kind, traverse) = match kind {
        Kind::Directory => (FILE_DIRECTORY_FILE, FILE_TRAVERSE),
        Kind::File => (FILE_NON_DIRECTORY_FILE, 0),
    };
    let mut handle = null_mut();
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: object, its component, descriptor and all out pointers are live.
    let code = unsafe {
        NtCreateFile(
            &mut handle,
            access | traverse | READ_CONTROL | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &object,
            &mut status,
            null(),
            0,
            share,
            disposition,
            kind | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT | options,
            null(),
            0,
        )
    };
    if code < 0 {
        // SAFETY: translates the NTSTATUS returned above.
        Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(code) } as i32,
        ))
    } else {
        // SAFETY: synchronous success transfers a file handle to this caller.
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}

pub(super) fn remove(parent: &File, name: &OsStr, expected: &Node, kind: Kind) -> io::Result<()> {
    let opened = Node::bind(open_at(parent, name, kind, OPEN, DELETE, null())?, kind)?;
    expected.require(&opened, kind)?;
    let unlink = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: the checked handle and disposition buffer remain live through the call.
    if unsafe {
        SetFileInformationByHandle(
            opened.handle.as_raw_handle(),
            FileDispositionInfo,
            (&unlink as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } != 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn open_cleanup_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    open_for_cleanup(parent, name, Kind::Directory, FILE_LIST_DIRECTORY)
}

fn open_for_cleanup(parent: &File, name: &OsStr, kind: Kind, access: u32) -> io::Result<File> {
    // Relative NtCreateFile uses the native equivalents of BACKUP_SEMANTICS
    // and OPEN_REPARSE_POINT, without interpreting a potentially replaced path.
    const FILE_OPEN_FOR_BACKUP_INTENT: u32 = 0x4000;
    open_at_with_options(
        parent,
        name,
        kind,
        OPEN,
        DELETE | access,
        null(),
        FILE_OPEN_FOR_BACKUP_INTENT,
        SHARE,
    )
}

pub(super) fn remove_tree(_parent: &File, _name: &OsStr, root: &Node) -> io::Result<()> {
    remove_contents(&root.handle, root.id.0, 0)?;
    unlink_handle(&root.handle)
}

fn unlink_handle(file: &File) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    // SAFETY: the live handle was opened with DELETE and the buffer matches the class.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&disposition as *const FILE_DISPOSITION_INFO_EX).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    } != 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

struct DirectoryEntry {
    name: OsString,
    attributes: u32,
    id: [u8; 16],
}

// Restart after each deletion so a mutation never advances past a child.
fn first_child(directory: &File) -> io::Result<Option<DirectoryEntry>> {
    let mut buffer = [0u64; 1024];
    // SAFETY: the directory handle and aligned output buffer are valid.
    if unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            FileIdExtdDirectoryRestartInfo,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
            Ok(None)
        } else {
            Err(error)
        };
    }

    // SAFETY: all bytes of the initialized array are readable for its lifetime.
    let bytes =
        unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), size_of_val(&buffer)) };
    let mut records = bytes;
    loop {
        if records.len() < size_of::<FILE_ID_EXTD_DIR_INFO>() {
            return Err(refused());
        }
        // SAFETY: the record header fits, and all its fields allow any bit pattern.
        let record = unsafe {
            records
                .as_ptr()
                .cast::<FILE_ID_EXTD_DIR_INFO>()
                .read_unaligned()
        };
        let next = record.NextEntryOffset as usize;
        let name_start = offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
        let name_length = record.FileNameLength as usize;
        let name_end = name_start.checked_add(name_length).ok_or_else(refused)?;
        if name_length == 0 || !name_length.is_multiple_of(2) || next != 0 && next < name_end {
            return Err(refused());
        }
        let name: Vec<_> = records
            .get(name_start..name_end)
            .ok_or_else(refused)?
            .chunks_exact(2)
            .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
            .collect();
        if !matches!(name.as_slice(), [46] | [46, 46]) {
            return Ok(Some(DirectoryEntry {
                name: OsString::from_wide(&name),
                attributes: record.FileAttributes,
                id: record.FileId.Identifier,
            }));
        }
        if next == 0 {
            return Ok(None);
        }
        records = records.get(next..).ok_or_else(refused)?;
    }
}

fn remove_contents(directory: &File, volume: u64, depth: usize) -> io::Result<()> {
    if depth >= 128 {
        return Err(refused());
    }
    const TYPE_BITS: u32 = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
    while let Some(entry) = first_child(directory)? {
        let attributes = entry.attributes & TYPE_BITS;
        let kind = if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            Kind::Directory
        } else {
            Kind::File
        };
        let child = open_for_cleanup(
            directory,
            &entry.name,
            kind,
            if attributes == FILE_ATTRIBUTE_DIRECTORY {
                FILE_LIST_DIRECTORY
            } else {
                0
            },
        )?;
        // SAFETY: FileIdInfo initializes a FILE_ID_INFO for this open handle.
        let id = unsafe { file_info::<FILE_ID_INFO>(&child, FileIdInfo)? };
        if (id.VolumeSerialNumber, id.FileId.Identifier) != (volume, entry.id)
            || child.metadata()?.file_attributes() & TYPE_BITS != attributes
        {
            return Err(refused());
        }
        if attributes == FILE_ATTRIBUTE_DIRECTORY {
            remove_contents(&child, volume, depth + 1)?;
        }
        unlink_handle(&child)?;
    }
    Ok(())
}
