//! The clean-up of `self_test` on storage prepared as a failed run of "local
//! calls only" leaves it: a stored chat and no entry of the mode.

use super::delete_own;
use crate::providers::Provider;
use crate::system::claims::Store;
use crate::system::platform::{self, TemporaryDirectory};
use crate::system::policy::{LocalOnly, Source};
use crate::system::process::stop_channel;
use serde_json::json;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

const ID: &str = "00000000-0000-4000-8000-0000000000a1";
const CHILD: &str = "OWN_DELETE_TEST_CHILD";

/// The account folder, the folder of the test and the private folder of the run.
struct Folders {
    home: PathBuf,
    work: PathBuf,
    private: PathBuf,
    resumed: PathBuf,
    other: PathBuf,
}

/// Run `name` again in a process whose account folder is a temporary one.
fn in_child(name: &str, store_variable: &str) -> Option<Folders> {
    if std::env::var_os(CHILD).is_none() {
        let root = TemporaryDirectory::for_test();
        let base = platform::resolve(root.path()).unwrap();
        for folder in ["home", "work", "private", "resumed", "other"] {
            std::fs::DirBuilder::new().mode(0o700).create(base.join(folder)).unwrap();
        }
        crate::child_test::run_in_child(
            &format!("chats::own_tests::{name}"),
            &[
                (CHILD, base.as_os_str()),
                ("HOME", base.as_os_str()),
                (store_variable, base.join("home").as_os_str()),
                (crate::base::hooks::CONFINE, base.as_os_str()),
            ],
        );
        return None;
    }
    let base = PathBuf::from(std::env::var_os(CHILD)?);
    let folder = |name| base.join(name);
    let (home, work, private) = (folder("home"), folder("work"), folder("private"));
    Some(Folders { home, work, private, resumed: folder("resumed"), other: folder("other") })
}

fn write(path: &Path, text: &str, mode: u32) {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

async fn clean_up(provider: Provider, folders: &Folders, executable: &Path, wait: Duration) -> Option<&'static str> {
    crate::system::process::start_test_spawner();
    let (_cancel, stop) = stop_channel();
    let executable = [executable.to_str().unwrap().to_owned()];
    let private = [folders.private.clone(), folders.resumed.clone()];
    let made = (folders.work.to_str().unwrap(), &executable[..], &private[..]);
    let until = (LocalOnly::On(Source::Client), &stop, Instant::now() + wait);
    delete_own((provider, ID), made, until).await.err().map(|failure| failure.code)
}

#[tokio::test]
async fn claude_takes_the_chat_of_a_failed_run_and_leaves_it_after_the_deadline() {
    let name = "claude_takes_the_chat_of_a_failed_run_and_leaves_it_after_the_deadline";
    let Some(folders) = in_child(name, "CLAUDE_CONFIG_DIR") else {
        return;
    };
    let transcript = folders.home.join(format!("projects/-work/{ID}.jsonl"));
    let record = json!({"type": "user", "sessionId": ID, "cwd": folders.work});
    write(&transcript, &format!("{record}\n"), 0o600);
    let unused = folders.work.join("claude");
    assert_eq!(clean_up(Provider::Claude, &folders, &unused, Duration::ZERO).await, Some("timeout"));
    assert!(transcript.exists());
    assert_eq!(clean_up(Provider::Claude, &folders, &unused, Duration::from_secs(20)).await, None);
    assert!(!transcript.exists());
}

/// The chat app-server fake of the Python tests, with one chat working in `cwd`.
fn codex(folders: &Folders, cwd: &Path) -> (PathBuf, PathBuf) {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../tests");
    let script = std::fs::read_to_string(tests.join("sdks/python/_chat_app_server.py")).unwrap();
    let helps = tests.join("conformance/help");
    let executable = folders.work.parent().unwrap().join("codex");
    // The launch gets a bare environment, whose `python3` may be an older one.
    let which = ["-c", "import sys; print(sys.executable)"];
    let python = std::process::Command::new("python3").args(which).output().unwrap().stdout;
    let script = script.replace("/usr/bin/env python3", String::from_utf8(python).unwrap().trim());
    write(&executable, &script.replace("@HELPS@", helps.to_str().unwrap()), 0o700);
    let rollout = folders.home.join(format!("sessions/2027/01/02/rollout-2027-01-02T00-00-00-{ID}.jsonl"));
    write(&rollout, "{}\n", 0o600);
    let chats = json!({"chats": {ID: {"cwd": cwd, "parent": null}}, "mode": null});
    write(&folders.home.join("fake.json"), &chats.to_string(), 0o600);
    (executable, rollout)
}

#[tokio::test]
async fn codex_takes_the_chat_of_a_private_folder_of_the_runs() {
    let name = "codex_takes_the_chat_of_a_private_folder_of_the_runs";
    let Some(folders) = in_child(name, "CODEX_HOME") else {
        return;
    };
    // Where the last run that resumed it left it.
    let (executable, rollout) = codex(&folders, &folders.resumed);
    assert_eq!(clean_up(Provider::Codex, &folders, &executable, Duration::from_secs(20)).await, None);
    assert!(!rollout.exists());
}

#[tokio::test]
async fn codex_keeps_a_chat_of_another_folder_also_with_an_entry_of_the_mode() {
    let name = "codex_keeps_a_chat_of_another_folder_also_with_an_entry_of_the_mode";
    let Some(folders) = in_child(name, "CODEX_HOME") else {
        return;
    };
    let (executable, rollout) = codex(&folders, &folders.other);
    // As a run leaves it that reported the ID of an older chat as its new one.
    let store = Store::new(Provider::Codex, Some(folders.home.clone()));
    store.bind(false, false).unwrap();
    let (_cancel, stop) = stop_channel();
    let claim = store.claim(ID, true, &stop, Instant::now() + Duration::from_secs(20)).await.unwrap();
    store.keep_entry(&claim, &folders.work, "prompt_only").unwrap();
    drop(claim);
    let kept = clean_up(Provider::Codex, &folders, &executable, Duration::from_secs(20)).await;
    assert_eq!(kept, Some("permission_denied"));
    assert!(rollout.exists());
}
