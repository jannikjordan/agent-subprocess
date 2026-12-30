#[tokio::test]
async fn duplicated_external_writer_waits_for_eof_or_deadline() {
    use crate::system::process::{
        GRACE, ObservedRead, Output, ReadProgress, Reply, drain_until_idle, read_records,
        stop_channel,
    };
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    use tokio::time::Instant;

    for release in [false, true] {
        let (reader, writer, _) = super::pipe_for_test(false).unwrap();
        // File::try_clone duplicates the native handle in this unrelated process.
        let mut external_writer = Some(writer.try_clone().unwrap());
        drop(writer);
        let progress = ReadProgress::new();
        progress
            .draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        progress.observed(1, false, true);
        let (_handle, stop) = stop_channel();
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        let mut records = |_: &[u8]| Ok(Reply::Nothing);
        let read = read_records(
            Some(ObservedRead {
                inner: reader,
                progress: &progress,
                index: 0,
            }),
            &mut records,
            None,
            crate::system::process::RecordMode::Text,
            deadline,
            Some(&progress),
        );
        tokio::pin!(read);
        // Establish a pending native read while the duplicate is still held.
        poll_fn(|cx| match read.as_mut().poll(cx) {
            Poll::Pending => Poll::Ready(()),
            Poll::Ready(result) => panic!("held writer unexpectedly completed: {result:?}"),
        })
        .await;
        if release {
            drop(external_writer.take());
            assert!(Instant::now() < deadline);
        }
        let output = drain_until_idle(read, &progress, GRACE, &stop, deadline)
            .await
            .unwrap();
        if release {
            assert_eq!(output, Some(Output::Complete));
            assert!(Instant::now() < deadline);
        } else {
            assert_eq!(output, Some(Output::CutOff));
            assert!(Instant::now() >= deadline);
        }
        drop(external_writer);
    }
}

use super::{Spec, command_line, descends_from, environment_block, refuses_a_descendant};
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use std::collections::HashMap;

#[test]
fn windows_guard_counts_the_quoted_command_line_in_utf16_including_its_nul() {
    let mut spec = Spec {
        argv: [
            r"C:\Program Files\provider.exe",
            r"C:\fixed launcher\",
            "--json-schema",
            "",
            "--",
        ]
        .map(std::ffi::OsString::from)
        .into(),
        cwd: ".".into(),
        env: vec![("PROBE".into(), "字".repeat(40_000).into())],
        label: "run",
    };
    assert!(environment_block(&spec.env).len() > 32_767);

    let json_prefix = r#"{"type":"object","description":"🧪"#;
    let json_quotes = r#"\""#.repeat(1000);
    let prefix = r#""C:\Program Files\provider.exe" "C:\fixed launcher\\" --json-schema "{\"type\":\"object\",\"description\":\"🧪"#;
    let quotes = r#"\\\""#.repeat(1000);
    let suffix = r#"\"}" --"#;
    let fixed = prefix.encode_utf16().count() + quotes.len() + suffix.len() + 1;
    for (size, fits) in [(32_766, true), (32_767, true), (32_768, false)] {
        let padding = "x".repeat(size - fixed);
        spec.argv[3] = format!(r#"{json_prefix}{json_quotes}{padding}"}}"#).into();
        let expected: Vec<u16> = format!("{prefix}{quotes}{padding}{suffix}\0")
            .encode_utf16()
            .collect();
        assert_eq!(expected.len(), size);
        assert_eq!(command_line(&spec.argv), expected);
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

/// Values keep every UTF-16 unit, names sort without case, and the
/// block ends with two NULs.
#[test]
fn the_environment_block_keeps_native_values() {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    let odd = OsString::from_wide(&[0x61, 0xD800, 0x62]);
    let block = environment_block(&[("b".into(), odd), ("A".into(), "1".into())]);
    let expected: Vec<u16> = "A=1\0b="
        .encode_utf16()
        .chain([0x61, 0xD800, 0x62, 0, 0])
        .collect();
    assert_eq!(block, expected);
    assert_eq!(environment_block(&[]), [0, 0]);
    // Case folds per unit, beyond ASCII too, and a lone surrogate sorts
    // by its own unit, not as the U+FFFD a lossy conversion makes of it.
    let order = |keys: [OsString; 2]| {
        let env = keys.map(|key| (key, OsString::new()));
        let block = environment_block(&env);
        let first = block.split(|&unit| unit == u16::from(b'=')).next().unwrap();
        OsString::from_wide(first)
    };
    assert_eq!(order(["B".into(), "a".into()]), "a");
    assert_eq!(order(["\u{d0}".into(), "\u{e9}".into()]), "\u{e9}");
    let surrogate = OsString::from_wide(&[0xD800]);
    assert_eq!(order(["\u{fffd}".into(), surrogate.clone()]), surrogate);
}

#[test]
fn a_descendant_is_found_through_live_parents_only() {
    // 10 is the leader; 11 its child, 12 a grandchild; 20 is unrelated;
    // 31's parent 30 is not in the snapshot; 40 and 41 form a cycle.
    let parents: HashMap<u32, u32> = [
        (10, 4),
        (11, 10),
        (12, 11),
        (20, 4),
        (31, 30),
        (40, 41),
        (41, 40),
    ]
    .into_iter()
    .collect();
    let roots = [10];
    assert!(descends_from(12, &parents, &roots));
    assert!(descends_from(10, &parents, &roots));
    assert!(!descends_from(20, &parents, &roots));
    assert!(!descends_from(31, &parents, &roots));
    assert!(!descends_from(40, &parents, &roots));
    assert!(descends_from(31, &parents, &[30]));
}

#[test]
fn a_member_found_in_the_same_sweep_roots_a_refused_child() {
    // The leader 10 has ended. Its child 11 was created by a process
    // that is gone from the snapshot, and is retained only by this
    // sweep; 11's child 12 refuses to be opened.
    let parents: HashMap<u32, u32> = [(11, 5), (12, 11), (20, 4)].into_iter().collect();
    assert!(!refuses_a_descendant(&[12], &parents, &[10]));
    assert!(refuses_a_descendant(&[12], &parents, &[10, 11]));
    assert!(!refuses_a_descendant(&[20], &parents, &[10, 11]));
}

#[test]
fn a_dropped_terminal_run_restores_the_console_modes() {
    use super::{Child, Spec, StdioMode};
    use crate::system::process::{
        AuthProgress, StopReason, TEST_SPAWN_REPLY_DELAY, run_auth_command, start_test_spawner,
        stop_channel,
    };
    use std::sync::Arc;
    use tokio::sync::Notify;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Console::{ENABLE_ECHO_INPUT, ENABLE_MOUSE_INPUT, GetConsoleMode, SetConsoleMode};
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    // The role of this process: unset for the test, then the core, then the provider.
    const ROLE: &str = "AGENT_SUBPROCESS_TEST_CONSOLE_ROLE";
    const NAME: &str = "system::process::windows::tests::a_dropped_terminal_run_restores_the_console_modes";
    let input = || super::spawn::standard_device("CONIN$", GENERIC_READ | GENERIC_WRITE, false).unwrap();
    let mode = |console: &super::Owned| {
        let mut mode = 0;
        // SAFETY: the handle is open and `mode` is a live output slot.
        assert_ne!(unsafe { GetConsoleMode(console.0, &mut mode) }, 0);
        mode
    };
    match std::env::var(ROLE).ok().as_deref() {
        Some("provider") => {
            let console = input();
            // SAFETY: the handle is open.
            assert_ne!(unsafe { SetConsoleMode(console.0, mode(&console) ^ ENABLE_ECHO_INPUT) }, 0);
            std::fs::write("changed", b"").unwrap();
            // The job ends this process; the limit covers a failed test.
            std::thread::sleep(Duration::from_secs(60));
        }
        Some("core") => {
            let console = input();
            let set = |wanted| {
                // SAFETY: the handle is open.
                assert_ne!(unsafe { SetConsoleMode(console.0, wanted) }, 0);
            };
            let mut env: Vec<_> = std::env::vars_os().filter(|(key, _)| key != ROLE).collect();
            env.push((ROLE.into(), "provider".into()));
            let spec = Spec {
                argv: vec![std::env::current_exe().unwrap().into(), "--exact".into(), NAME.into()],
                cwd: std::env::current_dir().unwrap(),
                env,
                label: "auth",
            };
            let mut child: Child = super::spawn(&spec, StdioMode::Terminal).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            // Someone else changes a mode before the resume; that one has to stay.
            set(mode(&console) ^ ENABLE_MOUSE_INPUT);
            let before = mode(&console);
            runtime.block_on(child.tree.start()).unwrap();
            let until = Instant::now() + Duration::from_secs(20);
            while !std::path::Path::new("changed").exists() {
                assert!(Instant::now() < until, "the provider did not change the console");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_ne!(mode(&console), before);
            drop(child);
            assert_eq!(mode(&console), before, "the console modes stayed changed");
            // A provider that never resumed: a later change by someone else stays.
            let child: Child = super::spawn(&spec, StdioMode::Terminal).unwrap();
            set(before ^ ENABLE_ECHO_INPUT);
            drop(child);
            assert_eq!(mode(&console), before ^ ENABLE_ECHO_INPUT, "old modes were written back");
            // A skipped restore forgets the console, so the drop does not wait.
            let mut child: Child = super::spawn(&spec, StdioMode::Terminal).unwrap();
            child.tree.restore_terminal().unwrap();
            assert!(child.tree.console.is_none(), "the drop would wait for the job");
            drop(child);
            // A sign-in cancelled between its start and the resume.
            set(before);
            start_test_spawner();
            runtime.block_on(async {
                let (handle, stop) = stop_channel();
                let ready = Arc::new(Notify::new());
                let permit = Arc::new(Notify::new());
                let started = || Ok(());
                let sign_in = TEST_SPAWN_REPLY_DELAY.scope(
                    ("auth", ready.clone(), permit.clone()),
                    run_auth_command(
                        (spec, crate::system::process::StartGate::outside_local_only()),
                        &stop,
                        tokio::time::Instant::now() + Duration::from_secs(30),
                        AuthProgress::Terminal(&started),
                    ),
                );
                tokio::pin!(sign_in);
                tokio::select! {
                    result = &mut sign_in => panic!("the sign-in ended early: {result:?}"),
                    () = ready.notified() => {}
                }
                set(before ^ ENABLE_ECHO_INPUT);
                handle.request(StopReason::Cancel);
                permit.notify_one();
                assert_eq!(sign_in.await.unwrap_err().into_failure().code, "cancelled");
                assert_eq!(mode(&console), before ^ ENABLE_ECHO_INPUT, "old modes were written back");
            });
            set(before);
        }
        _ => {
            // A console of its own, without a window, so no other test shares it.
            let directory = crate::system::platform::TemporaryDirectory::for_test();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME])
                .env(ROLE, "core")
                .current_dir(directory.path())
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            crate::child_test::assert_ran_one_test(&output);
        }
    }
}
