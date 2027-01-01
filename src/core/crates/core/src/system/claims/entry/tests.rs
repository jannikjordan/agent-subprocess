use super::*;
use crate::providers::Provider;
use crate::system::platform::TemporaryDirectory;
use std::fs;
use std::os::unix::fs::PermissionsExt;

const ID: &str = "00000000-0000-4000-8000-0000000000aa";
const MODE: &str = "prompt_only";

struct Host {
    root: TemporaryDirectory,
}

impl Host {
    fn new() -> Self {
        let host = Self {
            root: TemporaryDirectory::for_test(),
        };
        for name in ["store", "workspace", "claims"] {
            platform::create_private_directory(&host.path(name)).unwrap();
        }
        host
    }

    fn path(&self, name: &str) -> PathBuf {
        platform::resolve(self.root.path()).unwrap().join(name)
    }

    fn store(&self) -> Store {
        Store::new(Provider::Claude, Some(self.path("store")))
            .with_fixture_namespace(self.path("claims"))
    }

    fn chat(&self, mode: &str, resumed: Option<&str>) -> Result<StartedChat, Failure> {
        let resumed = resumed.map(str::to_owned);
        StartedChat::bind(self.store(), &self.path("workspace"), mode, resumed)
    }

    fn resume(&self, mode: &str) -> Result<(), Failure> {
        self.chat(mode, Some(ID))?.confirm()
    }

    fn keep(&self) -> PathBuf {
        let chat = self.chat(MODE, None).unwrap();
        let (path, _) = chat.entry(ID).unwrap();
        let claim = self.claim();
        chat.keep(&claim).unwrap();
        path
    }

    fn claim(&self) -> Claim {
        let store = self.store();
        store.bind(false, false).unwrap();
        store.acquire(ID, false, || Ok(())).unwrap()
    }
}

fn refusal(result: Result<(), Failure>) -> &'static str {
    result.unwrap_err().code
}

#[test]
fn a_kept_chat_resumes_with_the_same_values_only() {
    let host = Host::new();
    assert_eq!(refusal(host.resume(MODE)), "local_only_refused", "nothing kept");
    let entry = host.keep();
    host.resume(MODE).unwrap();
    assert_eq!(fs::metadata(&entry).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(refusal(host.resume("workspace_read")), "local_only_refused");
    let other = StartedChat::bind(host.store(), &host.path("claims"), MODE, Some(ID.into()));
    assert_eq!(refusal(other.unwrap().confirm()), "local_only_refused");
    let foreign = "00000000-0000-4000-8000-0000000000bb";
    assert_eq!(refusal(host.chat(MODE, Some(foreign)).unwrap().confirm()), "local_only_refused");
}

#[test]
fn a_damaged_or_loosened_entry_is_refused() {
    let host = Host::new();
    let entry = host.keep();
    let good = fs::read_to_string(&entry).unwrap();
    let cases = [
        ("empty", String::new()),
        ("truncated", good[..good.len() - 2].to_owned()),
        ("garbage", "{".to_owned()),
        ("extra member", good.replacen('{', r#"{"extra":1,"#, 1)),
        ("repeated member", good.replacen('{', r#"{"mode":"prompt_only","#, 1)),
        ("another id", good.replace("00aa", "00bb")),
        ("too long", format!("{good}{}", " ".repeat(2000))),
    ];
    for (name, text) in cases {
        fs::write(&entry, text).unwrap();
        assert_eq!(refusal(host.resume(MODE)), "local_only_refused", "{name}");
    }
    fs::write(&entry, &good).unwrap();
    host.resume(MODE).unwrap();
    for mode in [0o644, 0o660, 0o400] {
        fs::set_permissions(&entry, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(refusal(host.resume(MODE)), "local_only_refused", "{mode:o}");
    }
    fs::remove_file(&entry).unwrap();
    let target = host.path("target");
    fs::write(&target, &good).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target, &entry).unwrap();
    assert_eq!(refusal(host.resume(MODE)), "local_only_refused", "link");
}

#[test]
fn a_folder_that_changed_after_the_check_is_refused_and_not_kept() {
    for name in ["store", "workspace"] {
        let host = Host::new();
        host.keep();
        let resumed = host.chat(MODE, Some(ID)).unwrap();
        let fresh = host.chat(MODE, None).unwrap();
        let claim = host.claim();
        resumed.confirm().unwrap();
        fs::rename(host.path(name), host.path("moved")).unwrap();
        platform::create_private_directory(&host.path(name)).unwrap();
        assert_eq!(refusal(resumed.confirm()), "local_only_refused", "{name}");
        assert_eq!(refusal(fresh.keep(&claim)), "local_only_refused", "{name}");
        // Another folder at the same path, as on another disk, has no entry.
        assert_eq!(refusal(host.resume(MODE)), "local_only_refused", "{name}");
    }
}

#[test]
fn a_failed_write_leaves_no_temporary_file() {
    let host = Host::new();
    let chat = host.chat(MODE, None).unwrap();
    let (entry, _) = chat.entry(ID).unwrap();
    platform::create_private_directory(&entry).unwrap();
    assert_eq!(refusal(chat.keep(&host.claim())), "local_only_refused");
    assert!(!entry.with_extension("entry-new").exists());
}

#[test]
fn a_missing_account_folder_binds_no_chat() {
    let host = Host::new();
    fs::remove_dir(host.path("store")).unwrap();
    for resumed in [None, Some(ID)] {
        assert_eq!(host.chat(MODE, resumed).err().unwrap().code, "local_only_refused");
    }
    assert!(!host.path("store").exists());
}

#[test]
fn a_stopped_writer_leaves_nothing_usable_and_blocks_no_later_one() {
    let host = Host::new();
    let chat = host.chat(MODE, None).unwrap();
    let (entry, _) = chat.entry(ID).unwrap();
    fs::write(entry.with_extension("entry-new"), "half").unwrap();
    assert_eq!(refusal(host.resume(MODE)), "local_only_refused");
    host.keep();
    host.keep();
    host.resume(MODE).unwrap();
    assert!(!entry.with_extension("entry-new").exists());
}

#[test]
fn an_entry_behind_an_unreachable_folder_is_told() {
    let host = Host::new();
    host.keep();
    let claim = host.claim();
    let claims = host.path("claims");
    fs::set_permissions(&claims, fs::Permissions::from_mode(0o000)).unwrap();
    let forgotten = host.store().forget(&claim);
    fs::set_permissions(&claims, fs::Permissions::from_mode(0o700)).unwrap();
    let message = forgotten.unwrap_err().message;
    assert!(message.contains("could not be taken back"), "{message}");
}

#[test]
fn an_entry_that_cannot_be_written_again_is_told() {
    let host = Host::new();
    let entry = host.keep();
    let mut chat = host.chat(MODE, Some(ID)).unwrap();
    let claim = host.claim();
    chat.suspend(&claim).unwrap();
    // A folder in its place keeps the entry from being published.
    fs::create_dir(&entry).unwrap();
    fs::write(entry.join("content"), "").unwrap();
    let told = chat.restore(&claim).unwrap_err();
    assert_eq!((told.code, told.message.as_str()), ("core_error", UNWRITTEN));
    assert!(!told.message.contains(ID));
}
