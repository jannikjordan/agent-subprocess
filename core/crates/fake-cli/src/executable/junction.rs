//! Directory junctions for Windows test fixtures.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, Prefix};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT;

pub(super) fn create(link: &Path, target: &Path) -> io::Result<()> {
    let target = target.canonicalize()?;
    if !matches!(
        target.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimDisk(_))
    ) || !target.metadata()?.is_dir()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a local directory target",
        ));
    }

    // The canonical Win32 path has a four-unit verbatim prefix. The reparse
    // buffer uses the DOS path for display and the NT path for resolution.
    let path: Vec<u16> = target.as_os_str().encode_wide().skip(4).collect();
    let data = mount_point_data(&path)?;
    fs::create_dir(link)?;
    let result = set_mount_point(link, &data);
    if result.is_err() {
        let _ = fs::remove_dir(link);
    }
    result
}

fn mount_point_data(path: &[u16]) -> io::Result<Vec<u8>> {
    let nt_prefix = b"\\??\\".map(u16::from);
    let print_bytes = size_of_val(path);
    let substitute_bytes = size_of_val(&nt_prefix) + print_bytes;
    let print_offset = substitute_bytes + size_of::<u16>();
    let path_bytes = print_offset + print_bytes + size_of::<u16>();
    // MountPointReparseBuffer starts with four byte offsets and lengths.
    let data_bytes = size_of::<[u16; 4]>() + path_bytes;
    let total_bytes = size_of::<[u16; 4]>() + data_bytes;
    if total_bytes > MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "junction target is too long",
        ));
    }
    let mut buffer = Vec::with_capacity(total_bytes);
    buffer.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    for word in [
        data_bytes as u16,
        0,
        0,
        substitute_bytes as u16,
        print_offset as u16,
        print_bytes as u16,
    ] {
        buffer.extend_from_slice(&word.to_le_bytes());
    }
    for word in nt_prefix
        .into_iter()
        .chain(path.iter().copied())
        .chain([0])
        .chain(path.iter().copied())
        .chain([0])
    {
        buffer.extend_from_slice(&word.to_le_bytes());
    }
    Ok(buffer)
}

fn set_mount_point(link: &Path, data: &[u8]) -> io::Result<()> {
    let directory = OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)?;
    let mut written = 0;
    // SAFETY: the directory handle and input buffer stay live through this synchronous call.
    // A mount-point tag only requires write access to the owned directory.
    if unsafe {
        DeviceIoControl(
            directory.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            data.as_ptr().cast(),
            data.len() as u32,
            std::ptr::null_mut(),
            0,
            &mut written,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
