use super::*;

const TOOL_DATA: usize = 1024 * 1024;
const TOOL_TEXT: usize = 256 * 1024;

fn completed_command(id: &str, cwd: &str, command: &str, output: Option<&str>) -> Value {
    note(
        "item/completed",
        json!({"completedAtMs":2,"item":{
            "id":id,"type":"commandExecution","status":"completed","command":command,
            "cwd":cwd,"commandActions":[],"aggregatedOutput":output,"exitCode":0
        }}),
    )
}

fn output_delta(id: &str, delta: &str) -> Value {
    note(
        "item/commandExecution/outputDelta",
        json!({"itemId":id,"delta":delta}),
    )
}

fn terminal_tool(core: &Core, id: &str) -> Value {
    read_until(core, |frame| {
        frame["kind"] == "tool_call"
            && frame["data"]["call_id"] == id
            && frame["data"]["status"] == "completed"
    })["data"]
        .clone()
}

fn json_bytes(value: &Value) -> usize {
    value.to_string().len()
}

#[test]
fn terminal_command_keeps_the_longest_output_prefix_under_the_tool_data_cap() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let command = "\u{1}".repeat(120_000) + "abcde";
    let cwd = format!("/{}", "p".repeat(TOOL_TEXT));
    let room = TOOL_DATA - json_bytes(&json!(command)) - 2;
    assert_eq!(room % 6, 1);
    let prefix = "\u{2}".repeat(room / 6);
    let output = format!("{prefix}é end");
    let core = start_turn(
        &work,
        vec![
            start_response(),
            completed_command("escaped", &cwd, &command, Some(&output)),
            completed(),
        ],
    );
    let data = terminal_tool(&core, "escaped");
    assert_eq!(data["exit_code"], 0);
    assert!(
        data["output"] == prefix,
        "lost or extended the fitting prefix"
    );
    assert!(data["cwd"] == cwd);
    assert!(data["command"] == command);
    assert_eq!(data["truncated"], true);
    let used = json_bytes(&data["command"]) + json_bytes(&data["output"]);
    assert_eq!(used + 1, TOOL_DATA);
    assert!(used + 'é'.len_utf8() > TOOL_DATA);
    event(&core, "turn_finished");
    close(core);
}

#[test]
fn terminal_command_marks_skipped_deltas_and_never_uses_a_later_suffix() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let mut body = vec![start_response()];
    let cwd = work.cwd.to_str().unwrap();
    let capped_prefix = "é".repeat(TOOL_TEXT / 2 - 1) + "a";
    assert_eq!(capped_prefix.len(), TOOL_TEXT - 1);
    body.extend([
        output_delta("cached-0", &capped_prefix),
        output_delta("cached-0", "é"),
        output_delta("cached-0", "b"),
    ]);
    body.extend((1..16).map(|id| output_delta(&format!("cached-{id}"), "cached")));
    body.extend([
        output_delta("skipped", "lost prefix"),
        output_delta("native", "also lost"),
        completed_command("cached-0", cwd, "example", None),
        output_delta("skipped", "suffix"),
        completed_command("skipped", cwd, "example", None),
        completed_command("native", cwd, "example", Some("authoritative output")),
        output_delta("new", "one "),
        output_delta("new", "two"),
        completed_command("new", cwd, "example", None),
        completed_command("silent", cwd, "example", None),
        completed(),
    ]);
    let core = start_turn(&work, body);
    let cached = terminal_tool(&core, "cached-0");
    assert!(cached["output"] == capped_prefix);
    assert_eq!(cached["truncated"], true);
    let skipped = terminal_tool(&core, "skipped");
    assert!(skipped.get("output").is_none());
    assert_eq!(skipped["truncated"], true);
    let native = terminal_tool(&core, "native");
    assert_eq!(native["output"], "authoritative output");
    assert!(native.get("truncated").is_none());
    let new = terminal_tool(&core, "new");
    assert_eq!(new["output"], "one two");
    assert!(new.get("truncated").is_none());
    let silent = terminal_tool(&core, "silent");
    assert!(silent.get("output").is_none());
    assert!(silent.get("truncated").is_none());
    event(&core, "turn_finished");
    close(core);
}

fn file_change(method: &str, id: &str, changes: &Value) -> Value {
    let data = if method == "item/completed" {
        json!({"completedAtMs":3,"item":{
            "id":id,"type":"fileChange","status":"completed","changes":changes
        }})
    } else {
        json!({"itemId":id,"changes":changes})
    };
    note(method, data)
}

#[test]
fn completed_patch_recovers_each_typed_change_after_ignoring_all_updates() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let draft = json!([{"path":"draft.txt","kind":{"type":"add"},"diff":"draft"}]);
    let changes = json!([
        {"path":"new.txt","kind":{"type":"add"},"diff":"new content"},
        {"path":"existing.txt","kind":{"type":"update"},"diff":"replacement"},
        {"path":"old.txt","kind":{"type":"update","move_path":"moved.txt"},"diff":"edit during move"},
        {"path":"removed.txt","kind":{"type":"delete"},"diff":"removed content"}
    ]);
    let core = start_turn(
        &work,
        vec![
            start_response(),
            file_change("item/fileChange/patchUpdated", "patch", &draft),
            file_change("item/fileChange/patchUpdated", "patch", &changes),
            file_change("item/completed", "patch", &changes),
            completed(),
        ],
    );
    let data = terminal_tool(&core, "patch");
    assert_eq!(
        data["input"]["changes"],
        json!([
            {"path":"new.txt","kind":"add","diff":"new content"},
            {"path":"existing.txt","kind":"update","diff":"replacement"},
            {"path":"old.txt","kind":"move","move_path":"moved.txt","diff":"edit during move"},
            {"path":"removed.txt","kind":"delete","diff":"removed content"}
        ])
    );
    assert_eq!(
        data["paths"],
        json!([
            "new.txt",
            "existing.txt",
            "old.txt",
            "moved.txt",
            "removed.txt"
        ])
    );
    assert!(data.get("truncated").is_none());
    event(&core, "turn_finished");
    close(core);
}

#[test]
fn oversized_patch_keeps_later_file_identities_and_caps_serialized_diffs() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let diff = "\u{1}".repeat(TOOL_TEXT);
    let changes = json!([
        {"path":"big.txt","kind":{"type":"update"},"diff":diff},
        {"path":"old.txt","kind":{"type":"update","move_path":"moved.txt"},"diff":"small"}
    ]);
    let core = start_turn(
        &work,
        vec![
            start_response(),
            file_change("item/completed", "patch", &changes),
            completed(),
        ],
    );
    let data = terminal_tool(&core, "patch");
    let typed = &data["input"]["changes"];
    let kept = typed[0]["diff"].as_str().unwrap();
    assert!(!kept.is_empty() && kept.len() < diff.len() && diff.starts_with(kept));
    assert_eq!(typed[1]["path"], "old.txt");
    assert_eq!(typed[1]["move_path"], "moved.txt");
    assert_eq!(typed[1]["kind"], "move");
    assert_eq!(data["truncated"], true);
    let used = json_bytes(&data["input"]) + data.get("diff").map_or(0, json_bytes);
    assert!((TOOL_DATA - 6..=TOOL_DATA).contains(&used));
    event(&core, "turn_finished");
    close(core);
}

#[test]
fn saturated_event_lane_delivers_confirmed_and_provider_titles_with_one_result() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.env.push((
        hooks::WRITER_GATE.into(),
        work.root.path.clone().into_os_string(),
    ));
    let capacity = super::super::super::common::runner_seconds("session_queue_frames") as usize;
    let mut body = vec![start_response(), json!({"wait_for_file":"writer-paused"})];
    body.extend((0..=capacity).map(|_| {
        note(
            "item/agentMessage/delta",
            json!({"itemId":"msg","delta":"queued"}),
        )
    }));
    body.extend([
        expect_rename(8, "Confirmed"),
        json!({"send":{"id":8,"result":{}}}),
        name_update(ID, json!("Confirmed")),
        name_update(ID, json!("Provider draft")),
        name_update(ID, json!("Provider latest")),
        // The snapshot cannot fit. Its interrupt proves the preceding events
        // reached the saturated session queue while the writer was parked.
        note(
            "item/completed",
            json!({"completedAtMs":4,"item":{"id":"msg","type":"agentMessage","text":"Snapshot"}}),
        ),
        expect(json!({"id":9,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN_ID}})),
        json!({"send":{"id":9,"result":{}}}),
        note(
            "turn/completed",
            json!({"turn":{"id":TURN_ID,"items":[],"status":"interrupted"}}),
        ),
        json!({"touch":"interrupt-observed"}),
    ]);
    let mut core = start_turn(&work, body);
    work.wait("writer-paused");
    command(
        &mut core,
        json!({"type":"set_title","command_id":"rename","title":"Confirmed"}),
    );
    work.wait("interrupt-observed");
    work.touch("resume");

    let mut titles = Vec::new();
    let mut receipts = Vec::new();
    let last = read_until(&core, |frame| {
        match frame["kind"].as_str() {
            Some("title") => {
                assert!(frame["turn_id"].is_null());
                titles.push(frame["data"].clone());
            }
            Some("command_result") if frame["data"]["command_id"] == "rename" => {
                receipts.push(frame["data"].clone());
            }
            _ => {}
        }
        frame["kind"] == "turn_finished"
    });
    assert_eq!(last["data"]["error"]["reason"], "event_backlog_full");
    assert_eq!(
        titles,
        [
            json!({"title":"Confirmed","title_source":"set"}),
            json!({"title":"Provider latest","title_source":"provider"}),
        ]
    );
    assert_eq!(
        receipts,
        [json!({"command_id":"rename","outcome":"accepted","error":null})]
    );
    close(core);
}
