//! The host's policy through the real dispatcher, for frames as an SDK from
//! before "local only" sends them: without either member.

use crate::system::policy::Asked;
use super::serve;
use crate::run_test_hooks::BEFORE_SPAWN;
use crate::system::platform::TemporaryDirectory;
use crate::system::policy::TEST_ROOT;
use crate::system::process::Spec;
use crate::wire::protocol::{Inbound, Writer, parse_frame};
use std::cell::Cell;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::rc::Rc;
use tokio::sync::mpsc;

/// One refused request of every kind that can start a process: a run and a
/// chat that need more than the mode offers, a browser sign-in and host
/// maintenance.
const REQUESTS: [&str; 7] = [
    r#"{"type":"run","run_id":"r","provider":"codex","cwd":"/","prompt":"Hi","permissions":"workspace_read","deadline_seconds":30.0}"#,
    r#"{"type":"open_session","session_ref":"s","provider":"codex","cwd":"/"}"#,
    r#"{"type":"auth","auth_id":"a","provider":"codex","action":"sign_in","method":"browser","deadline_seconds":30.0}"#,
    r#"{"type":"auth","auth_id":"a","provider":"claude","action":"sign_in","method":"browser","deadline_seconds":30.0}"#,
    r#"{"type":"workspace_trust","operation_id":"o","provider":"claude","folder":"/","action":"inspect","deadline_seconds":30.0,"maintenance_window":false}"#,
    r#"{"type":"install_cli","operation_id":"o","provider":"claude","deadline_seconds":30.0}"#,
    r#"{"type":"cli_update","operation_id":"o","provider":"codex","action":"update","deadline_seconds":30.0}"#,
];

/// A listing with every launch an SDK can ask for. Both programs are named with
/// an extra argument, so that the mode refuses both entries.
const LISTINGS: [&str; 2] = [
    r#"{"type":"list_providers","deadline_seconds":30.0,"operation":"run","include_usage":true,"include_models":true,"executables":{"claude":["/bin/sh","-x"],"codex":["/bin/sh","-x"]}}"#,
    r#"{"type":"list_providers","deadline_seconds":30.0,"operation":"auth","include_usage":false,"operation_facts_v1":true,"executables":{"claude":["/bin/sh","-x"],"codex":["/bin/sh","-x"]}}"#,
];

/// A root of this user that holds a policy file which turns the mode on.
fn policy_root() -> TemporaryDirectory {
    let directory = TemporaryDirectory::new().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    let below: &[&str] = if cfg!(target_os = "macos") {
        &["private", "etc", "agent-subprocess"]
    } else {
        &["etc", "agent-subprocess"]
    };
    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(&root, 0o755);
    let mut folder = root;
    for name in below {
        folder.push(name);
        fs::create_dir(&folder).unwrap();
        mode(&folder, 0o755);
    }
    let file = folder.join("policy.toml");
    fs::write(&file, "local_only = true\n").unwrap();
    mode(&file, 0o644);
    directory
}

/// What the dispatcher finishes `line` with, and how many processes it tried
/// to start. No start succeeds.
async fn dispatched(line: &str) -> (String, u32) {
    let root = policy_root();
    let root = fs::canonicalize(root.path()).map(|path| (root, path)).unwrap();
    let frame = parse_frame(line.as_bytes(), true);
    assert!(!matches!(frame, Inbound::Invalid | Inbound::InvalidInventory), "{line}");
    let started = Rc::new(Cell::new(0));
    let counted = Rc::clone(&started);
    let finished = Rc::new(std::cell::RefCell::new(String::new()));
    let written = Rc::clone(&finished);
    let start_io = |_, sender: mpsc::Sender<Inbound>, _, _| {
        assert!(sender.try_send(frame).is_ok());
        let writer = Writer::new();
        let output = writer.clone();
        // The sender stays, so the core sees no end of input.
        Ok((writer, move || {
            drop(sender);
            let frame = output.take_finished_for_test().expect("nothing finished");
            *written.borrow_mut() = frame.to_string();
        }))
    };
    let hook = Box::new(move |_: &Spec| {
        counted.set(counted.get() + 1);
        Err(io::Error::other("no process in this test"))
    });
    let core = BEFORE_SPAWN.scope(hook, serve(start_io));
    assert_eq!(TEST_ROOT.scope(root.1, core).await, 0, "{line}");
    (finished.take(), started.get())
}

#[tokio::test]
async fn the_host_policy_refuses_every_operation_without_a_process() {
    for line in REQUESTS {
        let (finished, started) = dispatched(line).await;
        assert!(finished.contains("local_only_refused"), "{line} {finished}");
        assert_eq!(started, 0, "{line}");
    }
}

#[tokio::test]
async fn a_listing_under_the_host_policy_starts_no_process() {
    for line in LISTINGS {
        let (finished, started) = dispatched(line).await;
        assert!(finished.contains("local_only_refused"), "{line} {finished}");
        assert_eq!(started, 0, "{line}");
        let installer = finished.contains(r#""reason":"local_only""#);
        assert_eq!(installer, line.contains("operation_facts_v1"), "{finished}");
    }
}

/// The frames of one exchange through the dispatcher on a host without a
/// policy. No start succeeds.
async fn exchanged(frames: Vec<Inbound>) -> String {
    let directory = TemporaryDirectory::new().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    let finished = Rc::new(std::cell::RefCell::new(String::new()));
    let written = Rc::clone(&finished);
    let start_io = |_, sender: mpsc::Sender<Inbound>, _, _| {
        for frame in frames {
            assert!(sender.try_send(frame).is_ok());
        }
        let writer = Writer::new();
        let output = writer.clone();
        Ok((writer, move || {
            drop(sender);
            let frame = output.take_finished_for_test().expect("nothing finished");
            *written.borrow_mut() = frame.to_string();
        }))
    };
    let hook = Box::new(|_: &Spec| Err(io::Error::other("no process in this test")));
    let core = BEFORE_SPAWN.scope(hook, serve(start_io));
    assert_eq!(TEST_ROOT.scope(root, core).await, 0);
    finished.take()
}

#[tokio::test]
async fn the_wishes_of_an_opening_check_hold_for_the_run_it_opens() {
    let line = |text: &str| parse_frame(text.as_bytes(), true);
    let wished = Asked { local_only: true, require: false };
    let check = line(r#"{"type":"check","id":"c","operation":"run","selection":{}}"#);
    let finished =
        exchanged(vec![Inbound::LocalOnly(wished), check, line(REQUESTS[0])]).await;
    assert!(finished.contains("local_only_refused"), "{finished}");
}
