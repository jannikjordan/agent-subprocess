//! The one case in which a group may write a Codex chat folder or file: the
//! owner's private group on Linux, which a umask of 002 leaves write access.
//! The local user and group files have to say all of it.

use std::ffi::CStr;
use std::fs::File;
use std::os::fd::AsRawFd;

/// Whether only the account of this process can write `file` through group `gid`.
pub(super) fn tolerates(file: &File, gid: u32) -> bool {
    // SAFETY: getuid takes no arguments.
    let user = unsafe { libc::getuid() };
    let read = |path| std::fs::read_to_string(path);
    let (Ok(users), Ok(groups)) = (read("/etc/passwd"), read("/etc/group")) else {
        return false;
    };
    private(user, gid, &users, &groups) && !extended_acl(file)
}

/// Both files name the account and the group, whose name is the account's, with
/// no member listed and no other account that has it as primary group.
fn private(user: u32, gid: u32, users: &str, groups: &str) -> bool {
    let number = |field: &str| field.parse::<u32>().ok();
    let users: Vec<Vec<&str>> = users.lines().map(|line| line.split(':').collect()).collect();
    let account = |fields: &&Vec<&str>| fields.get(2).and_then(|field| number(field)) == Some(user);
    let Some(own) = users.iter().find(account) else {
        return false;
    };
    // Two lines for one number or one name leave open who is meant.
    let same = |fields: &&Vec<&str>| account(fields) || fields.first() == own.first();
    if users.iter().filter(same).count() != 1 {
        return false;
    }
    let primary = |fields: &Vec<&str>| fields.get(3).and_then(|field| number(field)) == Some(gid);
    let others = users.iter().any(|fields| fields.first() != own.first() && primary(fields));
    let mut named = groups.lines().filter_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.get(2).and_then(|field| number(field)) == Some(gid)).then_some(fields)
    });
    let alone = |group: Vec<&str>| group.first() == own.first() && group.get(3) == Some(&"");
    primary(own) && !others && named.next().is_some_and(alone) && named.all(alone)
}

/// Whether the entry has an access list beyond its mode, or may have one: the
/// group bits are then its mask and say nothing about who can write.
fn extended_acl(file: &File) -> bool {
    // A folder is held without read access, so it is asked through its link.
    let Ok(link) = std::ffi::CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())) else {
        return true;
    };
    let name: &CStr = c"system.posix_acl_access";
    // SAFETY: both strings are live; without a buffer only the size is asked.
    let found = unsafe { libc::getxattr(link.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
    let none = [Some(libc::ENODATA), Some(libc::ENOTSUP)];
    found >= 0 || !none.contains(&std::io::Error::last_os_error().raw_os_error())
}

#[cfg(test)]
mod tests {
    use super::private;

    #[test]
    fn only_the_private_group_of_the_owner_may_write() {
        let users = "root:x:0:0::/root:/bin/sh\nann:x:1000:1000::/home/ann:/bin/sh\n";
        let groups = "root:x:0:\nann:x:1000:\n";
        assert!(private(1000, 1000, users, groups));
        assert!(!private(1000, 1000, users, "ann:x:1000:bob\n"), "a listed member");
        assert!(!private(1000, 50, users, "ann:x:50:\n"), "not the primary group");
        assert!(!private(1000, 1000, users, "staff:x:1000:\n"), "another name");
        assert!(!private(1000, 1000, users, "ann:x:1000:\nbob:x:1000:bob\n"), "a second name for the group");
        assert!(!private(1000, 1000, users, "root:x:0:\n"), "a group the file does not name");
        assert!(!private(1001, 1000, users, groups), "an account the file does not name");
        let shared = format!("{users}bob:x:1001:1000::/home/bob:/bin/sh\n");
        assert!(!private(1000, 1000, &shared, groups), "another account's primary group");
        let number = format!("{users}bob:x:1000:1000::/home/bob:/bin/sh\n");
        assert!(!private(1000, 1000, &number, groups), "a second account with the number");
        let name = format!("{users}ann:x:1002:1002::/home/ann:/bin/sh\n");
        assert!(!private(1000, 1000, &name, groups), "a second account with the name");
        assert!(!private(1000, 1000, users, "ann:x:1000\n"), "a group line without its members");
    }
}
