use super::{Spec, Stat, argument_limit};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

#[cfg(all(target_os = "linux", debug_assertions))]
#[test]
fn denied_pidfd_calls_still_reap_adopted_children_and_release_the_lock() {
    use crate::system::claims::{Store, auth_mutation};
    use crate::providers::Provider;
    use std::process::Command;
    use std::time::{Duration, Instant};

    const WORKER: &str = "AGENT_SUBPROCESS_TEST_PIDFD_DENIAL_WORKER";
    let marker = std::env::var_os(WORKER);
    if marker.is_none() {
        // The orphan drain is process-wide. Isolate it from other tests.
        let directory = crate::system::platform::TemporaryDirectory::new().unwrap();
        let done = directory.path().join("pidfd-denial-verified");
        let mut worker = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "system::process::unix::tests::denied_pidfd_calls_still_reap_adopted_children_and_release_the_lock"])
            .env(WORKER, &done)
            .env(crate::base::hooks::CONFINE, directory.path())
            .env_remove(crate::base::hooks::CLAIM_ACCOUNT_HOME)
            .spawn().unwrap();
        let cutoff = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(status) = worker.try_wait().unwrap() {
                assert!(status.success());
                assert!(done.is_file(), "the isolated test did not execute");
                return;
            }
            if Instant::now() >= cutoff {
                let _ = worker.kill();
                panic!("pidfd denial worker exceeded its deadline");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    super::lead_own_group().unwrap();
    assert!(super::ADOPTS_ORPHANS.load(std::sync::atomic::Ordering::SeqCst));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let directory = crate::system::platform::TemporaryDirectory::new().unwrap();
        let store = Store::new(Provider::Claude, Some(directory.path().to_owned()));
        store.bind(false, false).unwrap();
        let (_handle, stop) = crate::system::process::stop_channel();
        let lock = || {
            auth_mutation(
                &store,
                &stop,
                tokio::time::Instant::now() + Duration::from_secs(1),
            )
        };
        for stage in [1, 2] {
            let locks = lock().await.unwrap();
            let shell = Command::new("/bin/sh")
                .args(["-c", "/bin/sleep 5 </dev/null >/dev/null 2>&1 & echo $!"])
                .output()
                .unwrap();
            assert!(shell.status.success());
            let pid: i32 = std::str::from_utf8(&shell.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(super::own_children().unwrap().contains(&pid));
            // No group signal can make the individual fallback test pass.
            assert_ne!(unsafe { libc::getpgid(pid) }, pid);
            assert_eq!(lock().await.unwrap_err().into_failure().code, "auth_busy");
            super::PIDFD_DENIAL.with(|denial| denial.set(stage));
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            crate::system::process::settle_orphans(deadline).await.unwrap();
            assert!(tokio::time::Instant::now() < deadline);
            assert_eq!(super::PIDFD_DENIAL.with(|denial| denial.get()), 0);
            assert!(!super::own_children().unwrap().contains(&pid));
            drop(locks);
            assert!(lock().await.is_ok());
        }
    });
    std::fs::write(marker.unwrap(), b"").unwrap();
}

#[test]
fn posix_guard_counts_native_argv_environment_and_pointers_at_arg_max() {
    let mut spec = Spec {
        argv: [
            b"/provider/fake cli".as_slice(),
            b"fixed\xff",
            b"--json-schema",
            br#"{"type":"object"}"#,
            b"--",
        ]
        .map(|arg| OsString::from_vec(arg.to_vec()))
        .into(),
        cwd: ".".into(),
        env: vec![("PROBE".into(), OsString::from_vec(b"caf\xe9".to_vec()))],
        label: "run",
    };
    let pointer = size_of::<usize>();
    let used = 4096
        + (spec.argv.len() + spec.env.len() + 2) * pointer
        + spec
            .argv
            .iter()
            .map(|arg| arg.as_bytes().len() + 1)
            .sum::<usize>()
        + b"PROBE=caf\xe9\0".len();
    let mut padding = argument_limit().unwrap() - used;
    // Leave room to vary the final environment entry without any one
    // string approaching Linux's per-string cap.
    while padding > 8192 {
        spec.argv.push("x".repeat(8192 - pointer - 1).into());
        padding -= 8192;
    }
    for (total, fits) in [(padding - 1, true), (padding, true), (padding + 1, false)] {
        let mut value = b"caf\xe9".to_vec();
        value.resize(value.len() + total, b'x');
        spec.env[0].1 = OsString::from_vec(value);
        if fits {
            spec.check_argument_size().unwrap();
        } else {
            assert_eq!(
                spec.check_argument_size().unwrap_err().into_failure(),
                super::super::argument_size_failure(),
            );
        }
    }
}

#[test]
fn linux_argument_limit_uses_kernel_floor_quarter_stack_and_cap() {
    for (stack, expected) in [
        (16 * 1024, 128 * 1024),
        (8 * 1024 * 1024, 2 * 1024 * 1024),
        (u128::MAX, 6 * 1024 * 1024),
    ] {
        assert_eq!(super::linux_argument_limit(stack), expected);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_guard_checks_each_native_string_including_its_nul() {
    let string_max = 32 * super::launch_limit(libc::_SC_PAGESIZE).unwrap();
    let mut spec = Spec {
        argv: ["/provider/fake-cli", "fixed", "--json-schema", "{}", "--"]
            .map(OsString::from)
            .into(),
        cwd: ".".into(),
        env: vec![("PROBE".into(), "value".into())],
        label: "run",
    };
    let original = spec.argv[1].clone();
    // Ample aggregate space isolates each individual string limit.
    let check = |spec: &Spec| {
        super::ExecArguments::encode(spec)
            .unwrap()
            .check_size(2 * string_max)
    };
    for bytes in [string_max - 1, string_max, string_max + 1] {
        spec.argv[1] = "x".repeat(bytes - 1).into();
        assert_eq!(check(&spec).is_ok(), bytes <= string_max);
        spec.argv[1] = original.clone();
        spec.env[0].1 = "x".repeat(bytes - b"PROBE=\0".len()).into();
        assert_eq!(check(&spec).is_ok(), bytes <= string_max);
        spec.env[0].1 = "value".into();
    }
}

fn stat(state: u8, group: i32, threads: u32) -> Option<Stat> {
    Some(Stat {
        state,
        group,
        threads,
    })
}

/// Fields 7 to 19: tty through nice.
const TAIL: &str = "0 0 0 0 0 0 0 0 0 0 0 20 0";

#[test]
fn stat_fields_follow_the_last_parenthesis_of_any_name() {
    let line = |name: &[u8], state: &str| {
        [
            b"42 (".as_slice(),
            name,
            format!(") {state} 1 7 7 {TAIL} 3 0").as_bytes(),
        ]
        .concat()
    };
    assert_eq!(Stat::parse(&line(b"cli", "S")), stat(b'S', 7, 3));
    assert_eq!(Stat::parse(&line(b"a) Z 1 9", "R")), stat(b'R', 7, 3));
    assert_eq!(Stat::parse(&line(b"\xff\xfe bad", "Z")), stat(b'Z', 7, 3));
    assert_eq!(Stat::parse(b"42 (cli"), None);
    assert_eq!(Stat::parse(b"42 (cli) S 1 x 0"), None);
    assert_eq!(Stat::parse(b"42 (cli) S 1 7 7"), None);
}

/// The core can list the members of its own group, so it may start provider processes.
#[test]
fn this_host_can_see_its_own_group() {
    assert!(super::processes_visible());
}

/// Run `spawn` with an empty argv after `scan` replaced the group scan.
/// The empty argv fails as invalid input only once the guard let it
/// through, so the error tells which side of the guard spawn ended on.
fn spawn_after(
    scan: impl FnOnce(i32) -> std::io::Result<Vec<(i32, bool)>> + 'static,
) -> crate::base::failure::Error {
    super::SCAN_OVERRIDE.set(Some(Box::new(scan)));
    let spec = super::Spec {
        argv: Vec::new(),
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        label: "run",
    };
    let Err(error) = super::spawn(&spec, super::StdioMode::Pipes) else {
        panic!("spawn started a process from an empty argv");
    };
    error
}

fn assert_refused(scan: impl FnOnce(i32) -> std::io::Result<Vec<(i32, bool)>> + 'static) {
    assert_eq!(
        spawn_after(scan).into_failure(),
        super::Failure::new(
            "provider_error",
            "The core cannot observe provider processes on this host."
        )
    );
}

/// Only a scan that succeeds and lists the core lets spawn start.
#[test]
fn spawn_starts_only_after_a_scan_that_lists_the_core() {
    fn listed(group: i32) -> std::io::Result<Vec<(i32, bool)>> {
        // SAFETY: getpid has no preconditions.
        Ok(vec![(group, true), (unsafe { libc::getpid() }, true)])
    }
    assert_passed(spawn_after(listed));
    assert_refused(|_| Ok(Vec::new()));
    assert_refused(|_| {
        Err(std::io::Error::other(
            "the process group could not be listed",
        ))
    });
}

fn assert_passed(error: crate::base::failure::Error) {
    assert!(
        matches!(&error, crate::base::failure::Error::Os(error) if error.kind() == std::io::ErrorKind::InvalidInput),
        "{error:?}"
    );
}

/// A process table that lists the core in its own group, as a good scan
/// sees it, plus entry 100 with the stat line `bad`. Only entry 100 can
/// make spawn refuse, so a scan that swallowed its failure would pass.
#[cfg(target_os = "linux")]
/// Returns the table and the bad entry's directory, whose PID is never
/// the core's own.
fn table_with_bad_entry(name: &str, bad: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("core-spawn-{name}-{}", std::process::id()));
    let entry = |pid: &str, line: &str| {
        std::fs::create_dir_all(root.join(pid)).unwrap();
        std::fs::write(root.join(pid).join("stat"), line).unwrap();
    };
    // SAFETY: getpgrp and getpid have no preconditions.
    let (group, own) = unsafe { (libc::getpgrp(), libc::getpid()) };
    entry(
        &own.to_string(),
        &format!("{own} (core) S 1 {group} {group} {TAIL} 1 0"),
    );
    let other = if own == 100 { 101 } else { 100 };
    entry(&other.to_string(), bad);
    let bad_entry = root.join(other.to_string());
    (root, bad_entry)
}

/// Scan `root` as `members` scans `/proc`, with a refused group lookup.
#[cfg(target_os = "linux")]
fn scan_of(root: &std::path::Path) -> impl FnOnce(i32) -> super::Members + 'static {
    let root = root.to_path_buf();
    move |group| {
        super::members_in(
            &root,
            group,
            |_| Err(std::io::Error::from_raw_os_error(libc::EPERM)),
            |_| false,
        )
    }
}

/// A stat line that cannot be parsed fails the scan, so spawn refuses;
/// without it the same table lets spawn through.
#[cfg(target_os = "linux")]
#[test]
fn an_unparsable_stat_makes_spawn_refuse() {
    let (root, bad) = table_with_bad_entry("garbled", "100 (cli) S 1 x");
    assert_refused(scan_of(&root));
    std::fs::remove_dir_all(bad).unwrap();
    assert_passed(spawn_after(scan_of(&root)));
    std::fs::remove_dir_all(&root).unwrap();
}

/// An unreadable stat whose group lookup is refused fails the scan, so
/// spawn refuses; without it the same table lets spawn through.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_group_lookup_makes_spawn_refuse() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        // Root reads every file, so the denied entry cannot be faked.
        return;
    }
    let (root, bad) = table_with_bad_entry("denied", &format!("100 (cli) S 1 7 7 {TAIL} 1 0"));
    let stat = bad.join("stat");
    std::fs::set_permissions(&stat, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert_refused(scan_of(&root));
    std::fs::set_permissions(&stat, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::remove_dir_all(bad).unwrap();
    assert_passed(spawn_after(scan_of(&root)));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_zombie_with_a_live_thread_has_not_exited() {
    assert!(stat(b'Z', 7, 1).unwrap().exited());
    assert!(!stat(b'Z', 7, 2).unwrap().exited());
    assert!(!stat(b'S', 7, 1).unwrap().exited());
}

/// A fake process table: a member, a zombie member with a live thread,
/// and an entry whose status cannot be read. The unreadable entry
/// belongs to the test's own user, like a non-dumpable process of the
/// core's user under `hidepid`.
#[cfg(target_os = "linux")]
#[test]
fn a_scan_decides_unreadable_processes_by_their_group() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        // Root reads every file, so the denied entry cannot be faked.
        return;
    }
    let root = std::env::temp_dir().join(format!("core-proc-{}", std::process::id()));
    let entry = |pid: &str, line: &str| {
        std::fs::create_dir_all(root.join(pid)).unwrap();
        std::fs::write(root.join(pid).join("stat"), line).unwrap();
    };
    entry("100", &format!("100 (cli) S 1 7 7 {TAIL} 1 0"));
    entry("101", &format!("101 (helper) Z 100 7 7 {TAIL} 2 0"));
    entry("102", &format!("102 (other) S 1 9 9 {TAIL} 1 0"));
    std::fs::create_dir_all(root.join("self")).unwrap();
    let hidden = root.join("102").join("stat");
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
    let scan = |group: Option<i32>| {
        super::members_in(
            &root,
            7,
            |pid| {
                assert_eq!(pid, 102, "only the unreadable entry needs its group");
                Ok(group)
            },
            |_| false,
        )
        .map(|mut found| {
            found.sort_unstable();
            found
        })
    };

    // Outside the managed group: skipped although our own user owns it.
    assert_eq!(scan(Some(9)).unwrap(), [(100, true), (101, true)]);
    // Gone since the listing: skipped.
    assert_eq!(scan(None).unwrap(), [(100, true), (101, true)]);
    // In the managed group: counts as live, since its state is unknown.
    assert_eq!(
        scan(Some(7)).unwrap(),
        [(100, true), (101, true), (102, true)]
    );
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// A `stat` that cannot be parsed makes the whole scan fail, so cleanup
/// never confirms a group it could not read.
#[cfg(target_os = "linux")]
#[test]
fn an_unparsable_stat_makes_the_scan_fail() {
    let root = std::env::temp_dir().join(format!("core-proc-garbled-{}", std::process::id()));
    std::fs::create_dir_all(root.join("100")).unwrap();
    std::fs::write(root.join("100").join("stat"), "100 (cli) S 1 x").unwrap();
    let scan = super::members_in(&root, 7, |_| Ok(Some(7)), |_| false);
    std::fs::remove_dir_all(&root).unwrap();
    assert!(scan.is_err());
}

/// An unreadable `stat` whose group lookup is refused makes the scan fail
/// too: nothing says whether the entry is a member.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_group_lookup_makes_the_scan_fail() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        // Root reads every file, so the denied entry cannot be faked.
        return;
    }
    let root = std::env::temp_dir().join(format!("core-proc-denied-{}", std::process::id()));
    std::fs::create_dir_all(root.join("100")).unwrap();
    let stat = root.join("100").join("stat");
    std::fs::write(&stat, format!("100 (cli) S 1 7 7 {TAIL} 1 0")).unwrap();
    std::fs::set_permissions(&stat, std::fs::Permissions::from_mode(0o000)).unwrap();
    let scan = super::members_in(
        &root,
        7,
        |_| Err(std::io::Error::from_raw_os_error(libc::EPERM)),
        |_| false,
    );
    std::fs::set_permissions(&stat, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(scan.is_err());
}

/// An unreadable member, like a non-dumpable helper under `hidepid=1`,
/// counts as exited only when `waitid` shows it is the core's exited
/// child; otherwise it keeps cleanup retrying.
#[cfg(target_os = "linux")]
#[test]
fn an_unreadable_member_counts_as_exited_only_by_waitid() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        // Root reads every file, so the denied entry cannot be faked.
        return;
    }
    let root = std::env::temp_dir().join(format!("core-adopted-{}", std::process::id()));
    std::fs::create_dir_all(root.join("101")).unwrap();
    let hidden = root.join("101").join("stat");
    std::fs::write(&hidden, format!("101 (helper) Z 1 100 100 {TAIL} 1 0")).unwrap();
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
    let scan = |exited: bool| {
        super::members_in(
            &root,
            100,
            |_| Ok(Some(100)),
            |pid| {
                assert_eq!(pid, 101);
                exited
            },
        )
        .unwrap()
    };
    assert_eq!(scan(true), [(101, false)]);
    assert!(super::only_leader_left(&scan(true), 100));
    assert_eq!(scan(false), [(101, true)]);
    assert!(!super::only_leader_left(&scan(false), 100));
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_status_from_another_pid_namespace_is_rejected() {
    let status = |ids: &str| format!("Name:\tcore\nTgid:\t7\nNStgid:\t{ids}\nPid:\t7\n");
    assert!(super::status_in_own_namespace(&status("7"), 7));
    // Mounted by an ancestor namespace: the leftmost entry is its view.
    assert!(!super::status_in_own_namespace(&status("4021\t7"), 7));
    assert!(!super::status_in_own_namespace(&status("7\t7"), 7));
    assert!(!super::status_in_own_namespace(&status("8"), 7));
    // Before Linux 4.1 there is no line to check.
    assert!(super::status_in_own_namespace("Name:\tcore\nPid:\t7\n", 7));
}

/// A leader that `waitid` reported as exited but that the scan cannot
/// see, like a non-dumpable zombie under `hidepid=2`, still confirms an
/// empty group; a live member does not.
#[cfg(target_os = "linux")]
#[test]
fn an_exited_leader_hidden_from_the_scan_confirms_an_empty_group() {
    let root = std::env::temp_dir().join(format!("core-hidden-{}", std::process::id()));
    let entry = |pid: &str, line: &str| {
        std::fs::create_dir_all(root.join(pid)).unwrap();
        std::fs::write(root.join(pid).join("stat"), line).unwrap();
    };
    // No entry for the leader 100; an exited member and another group.
    entry("101", &format!("101 (helper) Z 1 100 100 {TAIL} 1 0"));
    entry("102", &format!("102 (other) S 1 9 9 {TAIL} 1 0"));
    let scan = || super::members_in(&root, 100, |_| Ok(None), |_| false).unwrap();
    assert!(super::only_leader_left(&scan(), 100));
    entry("103", &format!("103 (worker) S 1 100 100 {TAIL} 1 0"));
    assert!(!super::only_leader_left(&scan(), 100));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_slot_the_panic_hook_claimed_is_neither_reserved_nor_freed() {
    use std::sync::atomic::{AtomicI32, Ordering};

    let slot = AtomicI32::new(42);
    assert_eq!(super::claim(&slot), Some(42));
    assert!(!super::vacate(&slot, 42), "the leader must stay unreaped");
    let reserved = slot.compare_exchange(0, super::RESERVED, Ordering::SeqCst, Ordering::SeqCst);
    assert_eq!(reserved, Err(super::CLAIMED));
}
