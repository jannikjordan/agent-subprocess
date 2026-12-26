//! Fixture allocation must not depend on creating or moving a source directory.

use super::{TempDir, common, fs};

#[test]
fn a_clean_private_fixture_needs_no_rename_source() {
    const CHILD: &str = "AGENT_SUBPROCESS_FIXTURE_ALLOCATION_CHILD";
    if let Some(source) = std::env::var_os(CHILD) {
        let source = std::path::PathBuf::from(source);
        assert!(
            source.is_file(),
            "the configured source cannot hold a directory to rename"
        );
        assert!(std::env::temp_dir().starts_with(&source));
        let directory = TempDir::new("no-rename-source");
        assert!(common::workspace::config_free(&directory.path));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&directory.path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        #[cfg(windows)]
        assert_private_acl(&directory.path);
        return;
    }

    let parent = TempDir::new("unavailable-source");
    fs::create_dir(parent.path.join(".codex")).unwrap();
    let source = parent.path.join("temp-is-a-file");
    fs::write(&source, "no directory can be allocated or renamed here").unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child.args([
        "--exact",
        "fixture_allocation::a_clean_private_fixture_needs_no_rename_source",
        "--nocapture",
    ]);
    child.env(CHILD, &source);
    for key in ["TMPDIR", "TEMP", "TMP"] {
        child.env(key, &source);
    }
    let output = child.output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(windows)]
fn assert_private_acl(path: &std::path::Path) {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut descriptor = null_mut();
    // SAFETY: the name is terminated, the output is valid, and unused outputs are null.
    let status = unsafe {
        GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    assert_eq!(status, 0, "read fixture ACL: {status}");
    let mut text = null_mut();
    // SAFETY: GetNamedSecurityInfoW returned a live descriptor; the output is valid.
    let converted = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            null_mut(),
        )
    };
    // SAFETY: this allocation came from GetNamedSecurityInfoW and is no longer needed.
    unsafe { LocalFree(descriptor) };
    assert_ne!(converted, 0, "convert fixture ACL");
    let mut length = 0;
    // SAFETY: conversion returned a terminated UTF-16 allocation.
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: the length was bounded by the allocation's terminator above.
    let acl = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) });
    // SAFETY: this allocation came from the conversion and has been copied.
    unsafe { LocalFree(text.cast()) };
    let (control, entries) = acl.split_once('(').expect("a nonempty DACL");
    assert!(control.starts_with("D:") && control.contains('P'), "{acl}");
    let mut entries: Vec<_> = entries.trim_end_matches(')').split(")(").collect();
    entries.sort_unstable();
    assert_eq!(
        entries,
        ["A;OICI;FA;;;BA", "A;OICI;FA;;;OW", "A;OICI;FA;;;SY"]
    );
}
