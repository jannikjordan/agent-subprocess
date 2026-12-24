//! Which files `auto_approve` lets Codex add or edit. Every case runs a whole turn, checks
//! the native reply and compares the disk. The fake writes only after an `accept`.
use super::*;

/// Run one patch under `auto_approve`. A refused patch leaves the workspace and the folder
/// `outside` beside it as `setup` made them.
async fn patch(label: &str, setup: impl Fn(&Path), change_set: impl Fn(&Path) -> Value, granted: bool) {
    let codex = Codex::new();
    let outside = codex.base.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), "outside\n").unwrap();
    setup(&codex.case.cwd);
    let before = tree(&outside);
    let frames = patch_frames(&change_set(&codex.case.cwd)).into();
    let expected = if granted { "accept" } else { "decline" };
    policy_turn(&codex, Some("auto_approve"), label, frames, expected, vec![]).await;
    assert_eq!(tree(&outside), before, "{label}");
}

/// Apply edits under `auto_approve` and check the exact text of every file.
async fn edit(label: &str, edits: &[Edit<'_>], granted: bool) {
    let codex = Codex::new();
    for (name, old, _) in edits {
        if let Some(old) = old {
            let path = codex.case.cwd.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, old).unwrap();
        }
    }
    let frames = patch_frames(&changes(&codex.case.cwd, edits)).into();
    let expected = if granted { "accept" } else { "decline" };
    let effects = writes(&codex, edits);
    policy_turn(&codex, Some("auto_approve"), label, frames, expected, effects).await;
    for (name, old, new) in edits {
        let text = fs::read_to_string(codex.case.cwd.join(name)).ok();
        assert_eq!(text.as_deref(), if granted { Some(*new) } else { *old }, "{label} {name}");
    }
}

fn nothing(_: &Path) {}

/// A setup that writes one file with the text every edit here expects.
fn old(name: &'static str) -> impl Fn(&Path) {
    move |cwd| fs::write(cwd.join(name), "old\n").unwrap()
}

fn add(name: &'static str) -> impl Fn(&Path) -> Value {
    move |cwd| changes(cwd, &[(name, None, "new\n")])
}

fn update(name: &'static str) -> impl Fn(&Path) -> Value {
    move |cwd| changes(cwd, &[(name, Some("old\n"), "new\n")])
}

#[tokio::test]
async fn configured_codex_auto_approve_refuses_targets_it_cannot_prove() {
    patch("control add", nothing, add("file"), true).await;
    patch("control update", old("file"), update("file"), true).await;
    // Codex reports `add` for an existing file too, and replaces it.
    patch("add over a file", old("file"), add("file"), false).await;
    patch("update of a missing file", nothing, update("file"), false).await;
    let folder = |cwd: &Path| fs::create_dir(cwd.join("folder")).unwrap();
    patch("add over a directory", folder, add("folder"), false).await;
    patch("update of a directory", folder, update("folder"), false).await;
    patch("add below a file", old("file"), add("file/child"), false).await;
    patch("parent segment", nothing, add("new/../file"), false).await;
    patch("outside by segment", nothing, add("../outside/new"), false).await;
    let outside = |cwd: &Path| cwd.with_file_name("outside");
    patch("add outside", nothing, |cwd| add("new")(&outside(cwd)), false).await;
    patch("update outside", nothing, |cwd| update("file")(&outside(cwd)), false).await;
    let relative = |_: &Path| json!([{"path":"file","kind":{"type":"add"},"diff":"new\n"}]);
    patch("relative", nothing, relative, false).await;
    patch("lossy name", nothing, add("a\u{fffd}.txt"), false).await;
    patch("lossy existing name", old("a\u{fffd}.txt"), update("a\u{fffd}.txt"), false).await;
    let linked = |cwd: &Path| fs::hard_link(outside(cwd).join("file"), cwd.join("file")).unwrap();
    patch("hard link", linked, update("file"), false).await;
    let alias = |cwd: &Path| fake_cli::executable::link_directory(&cwd.join("alias"), &outside(cwd));
    patch("add below a linked parent", alias, add("alias/new"), false).await;
    patch("add far below a linked parent", alias, add("alias/deep/new"), false).await;
    patch("update below a linked parent", alias, update("alias/file"), false).await;
    let inner = |cwd: &Path| {
        fs::create_dir(cwd.join("folder")).unwrap();
        fake_cli::executable::link_directory(&cwd.join("alias"), &cwd.join("folder"));
    };
    patch("linked parent inside", inner, add("alias/new"), false).await;
    // The configuration this run was checked against, absent and present.
    patch("absent screened source", nothing, add("config.toml"), false).await;
    for alias in ["CONFIG.TOML", "con\u{fb01}g.toml", "conf\u{200c}ig.toml"] {
        patch("alias of an absent source", nothing, add(alias), false).await;
    }
    let screened = |cwd: &Path| fs::write(cwd.join("config.toml"), "").unwrap();
    patch("screened source", screened, update("config.toml"), false).await;
    patch("unscreened twin", nothing, add("other.toml"), true).await;
    #[cfg(any(target_os = "macos", windows))]
    {
        patch("add in another case", old("file"), add("FILE"), false).await;
        patch("update in another case", old("file"), update("FILE"), false).await;
        patch("parent in another case", folder, add("FOLDER/new"), false).await;
    }
}

#[tokio::test]
async fn configured_codex_auto_approve_refuses_a_patch_that_would_fail_halfway() {
    for read_only in [false, true] {
        let codex = Codex::new();
        let edits = [("a.txt", Some("old\n"), "new\n"), ("b.txt", Some("old\n"), "new\n")];
        for (name, ..) in edits {
            old(name)(&codex.case.cwd);
        }
        let target = codex.case.cwd.join("b.txt");
        let writable = fs::metadata(&target).unwrap().permissions();
        let mut permissions = writable.clone();
        permissions.set_readonly(read_only);
        fs::set_permissions(&target, permissions).unwrap();
        let frames = patch_frames(&changes(&codex.case.cwd, &edits)).into();
        let expected = if read_only { "decline" } else { "accept" };
        policy_turn(&codex, Some("auto_approve"), "read-only", frames, expected, vec![]).await;
        // Windows cannot remove a read-only file with the fixture.
        fs::set_permissions(&target, writable).unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn configured_codex_auto_approve_refuses_a_new_file_in_a_read_only_folder() {
    use std::os::unix::fs::PermissionsExt;
    for (mode, expected) in [(0o755, "accept"), (0o555, "decline")] {
        for name in ["folder/b.txt", "folder/new/b.txt"] {
            let codex = Codex::new();
            old("a.txt")(&codex.case.cwd);
            let folder = codex.case.cwd.join("folder");
            fs::create_dir(&folder).unwrap();
            fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
            let edits = [("a.txt", Some("old\n"), "new\n"), (name, None, "new\n")];
            let frames = patch_frames(&changes(&codex.case.cwd, &edits)).into();
            policy_turn(&codex, Some("auto_approve"), name, frames, expected, vec![]).await;
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn configured_codex_auto_approve_refuses_links_and_special_files() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    let link = |cwd: &Path| {
        fs::write(cwd.join("file"), "old\n").unwrap();
        symlink(cwd.join("file"), cwd.join("link")).unwrap();
    };
    patch("linked file", link, update("link"), false).await;
    let dangling = |cwd: &Path| symlink(cwd.join("absent"), cwd.join("link")).unwrap();
    patch("dangling link", dangling, add("link"), false).await;
    let fifo = |cwd: &Path| {
        let path = std::ffi::CString::new(cwd.join("fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: the C string is terminated and valid for this call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    };
    patch("fifo", fifo, update("fifo"), false).await;
    for (label, suffix) in [
        ("doubled separator", "new//file"),
        ("trailing separator", "new/"),
        ("current segment", "./file"),
        ("stream", "file:stream"),
        ("backslash", "new\\file"),
    ] {
        let spelled = |cwd: &Path| {
            let path = format!("{}/{suffix}", cwd.display());
            json!([{"path":path,"kind":{"type":"add"},"diff":"new\n"}])
        };
        patch(label, nothing, spelled, false).await;
    }
}

/// Each refused name has a twin that differs in nothing else, so no other rule refuses it.
#[tokio::test]
async fn configured_codex_auto_approve_refuses_metadata_folders_by_name_alone() {
    for (name, twin) in [
        (".git", ".got"),
        (".agents", ".agentz"),
        (".codex", ".codez"),
        (".aws", ".awz"),
        (".claude", ".claudia"),
        (".GIT", ".GOT"),
        (".agent\u{17f}", ".agent\u{17e}"),
    ] {
        for (name, granted) in [(name, false), (twin, true)] {
            for place in ["{}", "{}/hooks/x", "vendor/library/{}/x"] {
                let path = place.replace("{}", name);
                edit(&format!("add {path}"), &[(&path, None, "new\n")], granted).await;
                if place == "{}" {
                    // Codex setup checks read an existing `.git` file before the run.
                    continue;
                }
                let sibling = format!("{path}-sibling");
                let beside = [(&*sibling, Some("old\n"), "new\n"), (&*path, None, "new\n")];
                edit(&format!("add beside {path}"), &beside, granted).await;
                edit(&format!("update {path}"), &[(&path, Some("old\n"), "new\n")], granted).await;
            }
        }
    }
}

#[tokio::test]
async fn configured_codex_auto_approve_limits_the_number_of_changes() {
    for (count, granted) in [(256, true), (257, false)] {
        let names: Vec<_> = (0..count).map(|index| format!("file-{index}")).collect();
        let edits: Vec<Edit> = names.iter().map(|name| (&**name, None, "new\n")).collect();
        let change_set = |cwd: &Path| changes(cwd, &edits);
        patch(&count.to_string(), nothing, change_set, granted).await;
    }
}

/// Wait for the next card and keep the events published before it.
async fn next_card(writer: &Writer, events: &mut Vec<Value>) -> Value {
    poll_fixture(|| {
        let event = writer.take_event_for_one_turn_test()?;
        if event["kind"] == "approval_request" {
            return Some(event);
        }
        events.push(event);
        None
    })
    .await
    .expect("approval card")
}

async fn send(inbound: &mpsc::Sender<Inbound>, command: &str, card: &Value, decision: &str) {
    let reply = json!({"type":"approval_reply","request_id":card["data"]["request_id"],"decision":decision});
    inbound
        .send(Inbound::Command(command.into(), reply.as_object().unwrap().clone()))
        .await
        .unwrap();
}

/// Queue a positive reply, change something before its native write, and release it.
async fn queued_grant(
    codex: &Codex,
    change: impl FnOnce(),
    drift: bool,
) -> (Value, Vec<Value>) {
    let hold = std::sync::Arc::new(transport::ApprovalHold::default());
    let mut request = codex.request();
    request.approval_policy = Some("auto_approve".into());
    let released = hold.clone();
    let observer = |writer: Writer, _, inbound: mpsc::Sender<Inbound>| async move {
        let card = next_card(&writer, &mut Vec::new()).await;
        policy_assertions::choice(&card, "accept", true);
        send(&inbound, "queued", &card, "accept").await;
        tokio::time::timeout(FIXTURE_BUDGET, released.entered.notified())
            .await
            .unwrap();
        change();
        if drift {
            tokio::time::timeout(FIXTURE_BUDGET, released.stopped.notified())
                .await
                .expect("drift closes the held grant");
        }
        released.resume.notify_one();
    };
    transport::TEST_APPROVAL_HOLD
        .scope(
            hold,
            codex
                .case
                .run_controlled(request, codex.case.fixture(), vec![], observer),
        )
        .await
}

#[tokio::test]
async fn configured_codex_auto_approve_rechecks_the_disk_at_the_native_write() {
    for mutation in [
        "none", "content", "replaced", "linked", "removed", "created", "parent", "parent file",
    ] {
        let codex = Codex::new();
        let cwd = codex.case.cwd.clone();
        fs::write(cwd.join("b.txt"), "old\n").unwrap();
        let edits = [("b.txt", Some("old\n"), "new\n"), ("new/dir/a.txt", None, "alpha\n")];
        let granted = mutation == "none";
        let decision = if granted { "accept" } else { "decline" };
        let mut traffic: Vec<_> = patch_frames(&changes(&cwd, &edits)).into();
        traffic.push(json!({"expect":{"id":"srv-1","result":{"decision":decision}},"exact":true}));
        if granted {
            traffic.extend(writes(&codex, &edits));
        }
        traffic.extend(answer("Answer"));
        codex.script(codex.turn(traffic));
        let snapshot = std::cell::RefCell::default();
        let change = || {
            let target = cwd.join("b.txt");
            match mutation {
                "none" => (),
                "content" => fs::write(&target, "another\n").unwrap(),
                "replaced" => {
                    fs::rename(&target, cwd.join("saved")).unwrap();
                    fs::write(&target, "old\n").unwrap();
                }
                "linked" => fs::hard_link(&target, cwd.join("link")).unwrap(),
                "removed" => fs::remove_file(&target).unwrap(),
                "created" => {
                    fs::create_dir_all(cwd.join("new/dir")).unwrap();
                    fs::write(cwd.join("new/dir/a.txt"), "kept\n").unwrap();
                }
                "parent" => {
                    fs::create_dir(cwd.join("elsewhere")).unwrap();
                    fake_cli::executable::link_directory(&cwd.join("new"), &cwd.join("elsewhere"));
                }
                "parent file" => fs::write(cwd.join("new"), "kept\n").unwrap(),
                _ => unreachable!(),
            }
            snapshot.replace(tree(&cwd));
        };
        let (result, events) = queued_grant(&codex, change, false).await;
        assert_eq!(result["result"]["status"], "succeeded", "{mutation}: {result}");
        policy_assertions::native_reply(
            &codex.records(),
            |x| x["id"] == "srv-1",
            json!({"id":"srv-1","result":{"decision":decision}}),
        );
        if granted {
            assert_eq!(fs::read_to_string(cwd.join("new/dir/a.txt")).unwrap(), "alpha\n");
        } else {
            assert_eq!(tree(&cwd), snapshot.take(), "{mutation}");
        }
        assert!(
            events.iter().any(|e| e["kind"] == "approval_resolved" && e["data"]["decision"] == decision),
            "{mutation}: {events:?}"
        );
        codex.assert_no_failed_assertions();
    }
}

#[tokio::test]
async fn configured_codex_auto_approve_stops_on_drift_before_the_native_write() {
    let codex = Codex::new();
    let cwd = codex.cwd();
    let mut traffic: Vec<_> = patch_frames(&changes(&codex.case.cwd, &[("a.txt", None, "new\n")])).into();
    traffic.extend([
        json!({"wait_for_file":"drift"}),
        notify(
            "thread/settings/updated",
            json!({"threadId":ID,"threadSettings":{
                "cwd":cwd,"approvalPolicy":"never","approvalsReviewer":"user","activePermissionProfile":null,
                "sandboxPolicy":{"type":"readOnly","networkAccess":false},
                "environments":[{"environmentId":"local","cwd":cwd,"runtimeWorkspaceRoots":[cwd]}],
            }}),
        ),
        json!({"expect":{"id":9,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN}},
            "exact":true,"defer":[{"id":"srv-1"}]}),
        json!({"expect":{"id":"srv-1","result":{"decision":"decline"}},"exact":true}),
        json!({"send":{"id":9,"result":{}}}),
        completed("interrupted"),
    ]);
    codex.script(codex.turn(traffic));
    let release = codex.base.join("drift");
    let (result, _) = queued_grant(&codex, || fs::write(release, "").unwrap(), true).await;
    assert_eq!(result["result"]["status"], "failed", "{result}");
    assert_eq!(
        result["result"]["error"]["message"],
        "Codex returned a different approval policy."
    );
    assert!(tree(&codex.case.cwd).is_empty());
    codex.assert_no_failed_assertions();
}

#[tokio::test]
async fn configured_codex_auto_approve_grants_one_use_and_checks_each_patch_again() {
    let codex = Codex::new();
    let edits = [("a.txt", None, "first\n")];
    let [started, request] = patch_frames(&changes(&codex.case.cwd, &edits));
    let mut traffic = vec![started, request];
    traffic.push(json!({"expect":{"id":"srv-1","result":{"decision":"accept"}},"exact":true}));
    traffic.extend(writes(&codex, &edits));
    // A second patch adds the same file and would replace it.
    let second = [("a.txt", None, "second\n")];
    let [mut started, mut request] = patch_frames(&changes(&codex.case.cwd, &second));
    mutate(&mut started, "/send/params/item/id", Some(json!("file-2")));
    mutate(&mut request, "/send/params/itemId", Some(json!("file-2")));
    mutate(&mut request, "/send/id", Some(json!("srv-2")));
    traffic.extend([started, request]);
    traffic.push(json!({"expect":{"id":"srv-2","result":{"decision":"decline"}},"exact":true}));
    traffic.extend(answer("Answer"));
    codex.script(codex.turn(traffic));
    let mut run = codex.request();
    run.approval_policy = Some("auto_approve".into());
    let mut earlier = Vec::new();
    let earlier_events = &mut earlier;
    let observer = |writer: Writer, _, inbound: mpsc::Sender<Inbound>| async move {
        let card = next_card(&writer, earlier_events).await;
        assert_eq!(card["data"]["decisions"], json!(["accept", "decline", "cancel"]));
        send(&inbound, "lasting", &card, "accept_for_session").await;
        send(&inbound, "first", &card, "accept").await;
        let card = next_card(&writer, earlier_events).await;
        assert_eq!(card["data"]["decisions"], json!(["decline", "cancel"]));
        send(&inbound, "forged", &card, "accept").await;
        send(&inbound, "second", &card, "decline").await;
    };
    let (result, events) = codex
        .case
        .run_controlled(run, codex.case.fixture(), vec![], observer)
        .await;
    assert_eq!(result["result"]["status"], "succeeded", "{result}");
    for (command, outcome) in [
        ("lasting", "rejected"),
        ("first", "accepted"),
        ("forged", "rejected"),
        ("second", "accepted"),
    ] {
        let receipts: Vec<_> = earlier
            .iter()
            .chain(&events)
            .filter(|e| e["kind"] == "command_result" && e["data"]["command_id"] == command)
            .map(|e| &e["data"]["outcome"])
            .collect();
        assert_eq!(receipts, [outcome], "{command}");
    }
    assert_eq!(
        fs::read_to_string(codex.case.cwd.join("a.txt")).unwrap(),
        "first\n"
    );
    codex.assert_no_failed_assertions();
}
