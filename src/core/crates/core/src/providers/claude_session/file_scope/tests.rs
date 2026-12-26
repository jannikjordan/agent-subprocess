//! Synthetic documented requests, not captured native frames or live qualification.
use super::*;
use crate::{system::platform::TemporaryDirectory, providers::Provider};
use serde_json::json;
use std::{fs, path::PathBuf};
use tokio::time::{Duration, Instant};

struct Fixture {
    _temp: TemporaryDirectory,
    root: PathBuf,
    workspace: Workspace,
    screen: Screen,
}
impl Fixture {
    fn new() -> Self {
        let temp = TemporaryDirectory::for_test();
        let root = crate::system::platform::resolve(temp.path()).unwrap();
        let workspace = Workspace::retain(&root).unwrap();
        let screen = Screen::new(
            Provider::Claude,
            Default::default(),
            Instant::now() + Duration::from_secs(120),
        );
        Self {
            _temp: temp,
            root,
            workspace,
            screen,
        }
    }
    fn context(&self) -> Context<'_> {
        Context {
            workspace: &self.workspace,
            screen: &self.screen,
            thread: "session",
            prompt: "prompt",
            mode: "ask",
            generation: 1,
            turn: 1,
        }
    }
    fn input(&self, tool: &str) -> Value {
        let path = self.root.join("file");
        match tool {
            "Read" => json!({"file_path":path}),
            "Write" => json!({"file_path":path,"content":"new"}),
            _ => json!({"file_path":path,"old_string":"old","new_string":"new"}),
        }
    }
    fn approval(
        &self,
        tool: &str,
        input: Value,
    ) -> crate::providers::claude_session::codec::Approval {
        let mut frame =
            json!({"subtype":"can_use_tool","tool_name":tool,"tool_use_id":"item","input":input});
        let mut approval =
            super::super::codec::Approval::new(1, 1, "request", None, None, &mut frame, tool).unwrap();
        approval.qualify(&self.context());
        approval
    }
}
fn grant(request: &crate::session::approval::Request) -> crate::session::approval::Reply {
    crate::session::approval::Reply {
        key: request.key.clone(),
        decision: "allow".into(),
        fields: Default::default(),
        credit: None,
    }
}
fn offered(mut approval: super::super::codec::Approval) -> bool {
    approval.request.restrict_policy("auto_approve");
    approval.request.preview["decisions"]
        .as_array()
        .unwrap()
        .contains(&json!("allow"))
}

#[test]
fn documented_schemas_are_closed_and_types_are_required() {
    let f = Fixture::new();
    for tool in ["Read", "Write", "Edit"] {
        let input = f.input(tool);
        assert!(target(tool, &input).is_some());
        for field in input.as_object().unwrap().keys() {
            let mut missing = input.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(target(tool, &missing).is_none(), "{tool}/{field}/missing");
            for wrong in [Value::Null, json!(true), json!([]), json!({}), json!(1)] {
                let mut changed = input.clone();
                changed[field] = wrong;
                assert!(target(tool, &changed).is_none(), "{tool}/{field}/type");
            }
        }
        let mut extra = input.clone();
        extra["path"] = json!("/other");
        assert!(target(tool, &extra).is_none());
    }
    for (field, good) in [
        ("offset", json!(1)),
        ("limit", json!(20)),
        ("pages", json!("1-2")),
        ("allow_large", json!(true)),
    ] {
        let mut input = f.input("Read");
        input[field] = good;
        assert!(target("Read", &input).is_some());
        input[field] = Value::Null;
        assert!(target("Read", &input).is_none());
    }
    for (tool, field, value) in [
        ("Write", "pages", json!("1")),
        ("Edit", "allow_large", json!(true)),
        ("Read", "replace_all", json!(true)),
    ] {
        let mut input = f.input(tool);
        input[field] = value;
        assert!(target(tool, &input).is_none(), "{tool}/{field}");
    }
    let mut edit = f.input("Edit");
    edit["replace_all"] = json!(false);
    assert!(target("Edit", &edit).is_some());
    edit["replace_all"] = json!("false");
    assert!(target("Edit", &edit).is_none());
    for tool in [
        "read",
        "READ",
        "Write ",
        "MultiEdit",
        "NotebookEdit",
        "Bash",
        "WebFetch",
        "WebSearch",
        "Agent",
        "Task",
        "mcp__server__Read",
        "Unknown",
        "AskUserQuestion",
        "ExitPlanMode",
    ] {
        assert!(target(tool, &f.input("Read")).is_none(), "{tool}");
    }
}

#[test]
fn ordinary_files_and_direct_creation_offer_one_use_original_input() {
    let f = Fixture::new();
    fs::write(f.root.join("file"), "old").unwrap();
    for tool in ["Read", "Write", "Edit"] {
        let input = f.input(tool);
        let approval = f.approval(tool, input.clone());
        let reply = grant(&approval.request);
        let native = super::super::codec::reply(approval.input.as_deref(), &reply);
        assert_eq!(
            native["response"]["response"],
            json!({"behavior":"allow","updatedInput":input})
        );
        assert!(offered(approval), "{tool}");
    }
    fs::remove_file(f.root.join("file")).unwrap();
    assert!(offered(f.approval("Write", f.input("Write"))));
    for tool in ["Read", "Edit"] {
        assert!(!offered(f.approval(tool, f.input(tool))));
    }
    let mut input = f.input("Write");
    input["file_path"] = json!(f.root.join("absent/child"));
    assert!(!offered(f.approval("Write", input)));
}

/// Whether each tool is offered a grant for a target whose parent exists.
/// A fresh root per call keeps spellings apart that one volume treats as equal.
fn offers(path: &str, exists: bool) -> [bool; 3] {
    let f = Fixture::new();
    // Join by component: the scope check needs the native separator on Windows.
    let path = path.split('/').fold(f.root.clone(), |p, part| p.join(part));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    if exists {
        fs::write(&path, "old").unwrap();
    }
    ["Read", "Write", "Edit"].map(|tool| {
        let mut input = f.input(tool);
        input["file_path"] = json!(path);
        offered(f.approval(tool, input))
    })
}

#[test]
fn metadata_changes_are_refused_and_twins_that_differ_in_the_name_are_granted() {
    for (name, twin) in [
        (".git", ".got"),
        (".agents", ".agentz"),
        (".codex", ".codez"),
        (".aws", ".awz"),
        (".claude", ".claudia"),
        (".GIT", ".GOT"),
        (".Claude", ".Claudia"),
        (".agent\u{17f}", ".agent\u{17e}"),
        (".git", ".gitignore"),
        (".git", ".gitattributes"),
        (".git", ".github"),
    ] {
        // The name as a file and as a folder, at the root and nested.
        for place in ["{}", "vendor/library/{}", "{}/x", "{}/hooks/x", "vendor/{}/x"] {
            let refused = place.replace("{}", name);
            let granted = place.replace("{}", twin);
            // Reads stay granted. A missing file has nothing to read or edit.
            assert_eq!(offers(&refused, true), [true, false, false], "{refused}");
            assert_eq!(offers(&granted, true), [true, true, true], "{granted}");
            assert_eq!(offers(&refused, false), [false; 3], "{refused}/missing");
            assert_eq!(offers(&granted, false), [false, true, false], "{granted}/missing");
        }
    }
}

/// On a case-insensitive volume the new file would be opened as the absent source.
#[test]
fn a_new_file_must_not_be_an_alias_of_an_absent_screened_source() {
    let mut f = Fixture::new();
    f.screen.read(&f.root.join("hooks.json")).unwrap();
    for (name, granted) in [
        ("other.json", true),
        ("hooks.jsonx", true),
        ("hooks.json", false),
        ("HOOKS.JSON", false),
        ("hook\u{17f}.json", false),
        ("hoo\u{212a}s.json", false),
        ("hooks\u{200c}.json", false),
        ("hooks.json.", false),
    ] {
        let mut input = f.input("Write");
        input["file_path"] = json!(f.root.join(name));
        assert_eq!(offered(f.approval("Write", input)), granted, "{name}");
    }
    // An existing file is told by its identity. Its own name decides nothing.
    let mut f = Fixture::new();
    f.screen.read(&f.root.join("absent.json")).unwrap();
    fs::write(f.root.join("present.json"), "old").unwrap();
    let mut input = f.input("Write");
    input["file_path"] = json!(f.root.join("present.json"));
    assert!(offered(f.approval("Write", input)));
}

#[test]
fn a_workspace_below_a_metadata_folder_keeps_its_grants() {
    let mut f = Fixture::new();
    f.root = f.root.join(".claude").join("worktrees").join("x");
    fs::create_dir_all(f.root.join(".claude")).unwrap();
    f.workspace = Workspace::retain(&f.root).unwrap();
    assert!(offered(f.approval("Write", f.input("Write"))));
    let mut input = f.input("Write");
    input["file_path"] = json!(f.root.join(".claude").join("file"));
    assert!(!offered(f.approval("Write", input)));
}

#[cfg(unix)]
#[test]
fn static_exclusions_and_path_mutations_never_offer_grants() {
    use std::os::unix::fs::symlink;
    let mut f = Fixture::new();
    fs::write(f.root.join("file"), "old").unwrap();
    let protected = f.root.join("settings.json");
    fs::write(&protected, "{}").unwrap();
    f.screen.read(&protected).unwrap();
    fs::hard_link(&protected, f.root.join("protected-alias")).unwrap();
    fs::hard_link(f.root.join("file"), f.root.join("hardlink")).unwrap();
    symlink(f.root.join("file"), f.root.join("symlink")).unwrap();
    let single = f.root.join("single");
    fs::write(&single, "old").unwrap();
    let alias = f.root.join("single-symlink");
    symlink(&single, &alias).unwrap();
    for tool in ["Read", "Write", "Edit"] {
        let mut input = f.input(tool);
        input["file_path"] = json!(alias);
        assert!(
            !offered(f.approval(tool, input)),
            "single-link symlink/{tool}"
        );
    }
    let protected_single = f.root.join("control.json");
    fs::write(&protected_single, "{}").unwrap();
    f.screen.read(&protected_single).unwrap();
    let mut protected_input = f.input("Write");
    protected_input["file_path"] = json!(protected_single);
    assert!(!offered(f.approval("Write", protected_input)));
    let outside = TemporaryDirectory::for_test();
    let other = fs::canonicalize(outside.path()).unwrap().join("file");
    fs::write(&other, "outside").unwrap();
    symlink(&other, f.root.join("outside-link")).unwrap();
    let fifo = f.root.join("fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: the C string is terminated and valid for this call.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    for path in [
        f.root.clone(),
        protected,
        f.root.join("protected-alias"),
        f.root.join("hardlink"),
        f.root.join("symlink"),
        f.root.join("outside-link"),
        fifo,
        other,
    ] {
        for tool in ["Write", "Edit"] {
            let mut input = f.input(tool);
            input["file_path"] = json!(path);
            assert!(!offered(f.approval(tool, input)), "{tool}/{path:?}");
        }
    }
    for spelling in [
        "relative",
        "./file",
        "C:relative",
        "C:\\file",
        "\\\\server\\file",
        "/dev/null",
        "",
        "/a\0b",
    ] {
        let mut input = f.input("Write");
        input["file_path"] = json!(spelling);
        assert!(!offered(f.approval("Write", input)), "{spelling}");
    }
    for suffix in ["file:stream", "file\\name"] {
        let mut input = f.input("Write");
        input["file_path"] = json!(f.root.join(suffix));
        assert!(!offered(f.approval("Write", input)));
    }
    for suffix in ["/./file", "//file", "/../file", "/file/"] {
        let mut input = f.input("Write");
        input["file_path"] = json!(format!("{}{suffix}", f.root.display()));
        assert!(!offered(f.approval("Write", input)), "{suffix}");
    }
    assert_eq!(fs::read_to_string(f.root.join("file")).unwrap(), "old");
}

#[cfg(unix)]
#[test]
fn queued_positive_is_retired_by_independent_scope_mutations() {
    use crate::session::approval::Live;
    for mutation in [
        "content",
        "replace",
        "links",
        "parent",
        "configuration",
        "input",
        "request",
        "generation",
    ] {
        let mut f = Fixture::new();
        let source = f.root.join("settings.json");
        fs::write(&source, "{}").unwrap();
        f.screen.read(&source).unwrap();
        fs::write(f.root.join("file"), "old").unwrap();
        let mut approval = f.approval("Write", f.input("Write"));
        assert!(offered(f.approval("Write", f.input("Write"))));
        match mutation {
            "content" => fs::write(f.root.join("file"), "longer").unwrap(),
            "replace" => {
                fs::rename(f.root.join("file"), f.root.join("saved")).unwrap();
                fs::write(f.root.join("file"), "old").unwrap();
            }
            "links" => fs::hard_link(f.root.join("file"), f.root.join("link")).unwrap(),
            "parent" => {
                fs::rename(&f.root, f.root.with_extension("old")).unwrap();
                fs::create_dir(&f.root).unwrap();
            }
            "configuration" => fs::write(source, "{ }").unwrap(),
            "input" => approval.request.preview["action"]["input"]["content"] = json!("other"),
            "request" => approval.request.key.request.push('x'),
            "generation" => approval.request.key.generation += 1,
            _ => unreachable!(),
        }
        let live = Live::with_policy(&approval.request, Some("auto_approve".into()));
        assert!(!live.accepts(&grant(&approval.request)), "{mutation}");
    }
}

#[cfg(windows)]
#[test]
fn windows_unsupported_forms_are_refused() {
    let f = Fixture::new();
    for path in [
        "C:relative",
        "\\rooted",
        "C:\\ordinary\\file",
        "D:\\file",
        "\\\\host\\share\\file",
        "\\\\?\\C:\\file",
        "\\\\.\\NUL",
        "C:\\file:stream",
        "C:/file",
        "c:\\FILE",
        "C:\\NUL.txt",
        "C:\\file.",
        "C:\\file ",
        "C:\\a\\..\\file",
    ] {
        let mut input = f.input("Write");
        input["file_path"] = json!(path);
        assert!(
            qualify("Write", &input, &f.context(), &[]).is_none(),
            "{path}"
        );
    }
}

#[test]
fn native_envelope_and_excluded_tool_mutations_remove_positive() {
    let f = Fixture::new();
    fs::write(f.root.join("file"), "old").unwrap();
    for tool in [
        "Bash",
        "WebFetch",
        "WebSearch",
        "Agent",
        "Task",
        "NotebookEdit",
        "MultiEdit",
        "mcp__test__Read",
        "Unknown",
        "read",
        "AskUserQuestion",
        "ExitPlanMode",
    ] {
        let input = match tool {
            "Bash" => json!({"command":"printf synthetic"}),
            "WebFetch" => json!({"url":"https://example.invalid","prompt":"Synthetic"}),
            "WebSearch" => json!({"query":"Synthetic"}),
            "Task" | "Agent" => json!({"prompt":"Synthetic","subagent_type":"general-purpose"}),
            "NotebookEdit" => json!({"notebook_path":f.root.join("file"),"new_source":"Synthetic"}),
            "AskUserQuestion" => json!({"questions":[]}),
            "ExitPlanMode" => json!({"plan":"Synthetic"}),
            _ => f.input("Read"),
        };
        let mut approval = f.approval(tool, input);
        approval.request.restrict_policy("auto_approve");
        let decisions = approval.request.preview["decisions"].as_array().unwrap();
        assert!(decisions.contains(&json!("deny")), "{tool}");
        assert!(
            decisions.iter().all(|v| v == "deny" || v == "cancel"),
            "{tool}"
        );
    }
    for mutation in ["extra", "tool", "subtype"] {
        let mut frame = json!({"subtype":"can_use_tool","tool_name":"Write","tool_use_id":"item","input":f.input("Write")});
        match mutation {
            "extra" => frame["extra_authority"] = json!(true),
            "tool" => frame["tool_name"] = json!("Edit"),
            "subtype" => frame["subtype"] = json!("other"),
            _ => unreachable!(),
        }
        let mut approval =
            super::super::codec::Approval::new(1, 1, "request", None, None, &mut frame, "Write").unwrap();
        approval.qualify(&f.context());
        assert!(!offered(approval), "{mutation}");
    }
}

#[cfg(unix)]
#[test]
fn synthetic_fake_cli_observes_one_use_reply_and_effect_controls() {
    use std::{
        io::{BufRead, BufReader, Write},
        process::{Command, Stdio},
    };
    for tool in [
        "Read",
        "Write",
        "Edit",
        "Bash",
        "NotebookEdit",
        "WebFetch",
        "Task",
        "mcp__test__Read",
    ] {
        let f = Fixture::new();
        fs::write(f.root.join("file"), "old").unwrap();
        let input = f.input(if matches!(tool, "Read" | "Write" | "Edit") {
            tool
        } else {
            "Read"
        });
        let positive = matches!(tool, "Read" | "Write" | "Edit");
        // Observed 2.1.351 outer key names, with synthetic metadata values.
        let request = json!({"subtype":"can_use_tool","tool_name":tool,"tool_use_id":"item","input":input,
            "description":"Synthetic","display_name":"Synthetic","permission_suggestions":[{"type":"synthetic"}],
            "decision_reason":null,"decision_reason_type":"synthetic"});
        let payload = if positive {
            json!({"behavior":"allow","updatedInput":input})
        } else {
            json!({"behavior":"deny","message":"Tool use was denied by the host."})
        };
        let expected = json!({"type":"control_response","response":{"subtype":"success","request_id":"request","response":payload}});
        let mut steps = vec![
            json!({"stdout":format!("{}\n",request)}),
            json!({"read_stdin":{"expect":format!("{}\n",expected)}}),
        ];
        if positive {
            steps.push(json!({"touch":"effect"}));
        }
        let scenario = f.root.join("scenario.json");
        fs::write(&scenario, json!({"run":{"steps":steps}}).to_string()).unwrap();
        let mut child = Command::new(crate::rules::evidence::schema_fake_cli())
            .arg(&scenario)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let mut native: Value = serde_json::from_str(&line).unwrap();
        let mut approval =
            super::super::codec::Approval::new(1, 1, "request", None, None, &mut native, tool).unwrap();
        approval.qualify(&f.context());
        approval.request.restrict_policy("auto_approve");
        let reply = if approval.request.preview["decisions"]
            .as_array()
            .unwrap()
            .contains(&json!("allow"))
        {
            grant(&approval.request)
        } else {
            approval.request.denial()
        };
        let response = super::super::codec::reply(approval.input.as_deref(), &reply);
        writeln!(child.stdin.take().unwrap(), "{response}").unwrap();
        assert!(child.wait().unwrap().success(), "{tool}");
        assert_eq!(f.root.join("effect").exists(), positive, "{tool}");
        assert_eq!(fs::read_to_string(f.root.join("file")).unwrap(), "old");
    }
}

#[test]
fn observed_metadata_is_ignored_and_blocked_targets_constrain_qualification() {
    let f = Fixture::new();
    fs::write(f.root.join("file"), "old").unwrap();
    let base = json!({"subtype":"can_use_tool","tool_name":"Write","tool_use_id":"item","input":f.input("Write")});
    let metadata = [
        "description",
        "display_name",
        "permission_suggestions",
        "decision_reason",
        "decision_reason_type",
        "suggestions",
        "decisionReason",
        "toolUseID",
        "agentID",
        "agent_id",
    ];
    for value in [
        Value::Null,
        json!(true),
        json!(["synthetic"]),
        json!({"synthetic":"rule"}),
        json!(42),
        json!("synthetic"),
    ] {
        let mut frame = base.clone();
        for key in metadata {
            frame[key] = value.clone();
        }
        let mut approval =
            super::super::codec::Approval::new(1, 1, "request", None, None, &mut frame, "Write").unwrap();
        approval.qualify(&f.context());
        let response =
            super::super::codec::reply(approval.input.as_deref(), &grant(&approval.request));
        assert_eq!(
            response["response"]["response"],
            json!({"behavior":"allow","updatedInput":f.input("Write")})
        );
        assert!(offered(approval));
    }
    for key in ["blocked_path", "blockedPath"] {
        for (blocked, expected) in [
            (json!(f.root.join("file")), true),
            (json!(f.root.join("other")), false),
            (json!("relative"), false),
            (Value::Null, false),
            (json!(42), false),
        ] {
            let mut frame = base.clone();
            frame[key] = blocked;
            let mut approval =
                super::super::codec::Approval::new(1, 1, "request", None, None, &mut frame, "Write").unwrap();
            approval.qualify(&f.context());
            assert_eq!(offered(approval), expected, "{key}");
        }
    }
    for key in ["subtype", "tool_name", "tool_use_id", "input"] {
        for value in [Value::Null, json!(true), json!([]), json!(17)] {
            let mut frame = base.clone();
            frame[key] = value;
            let eligible = super::super::codec::Approval::new(1, 1, "request", None, None, &mut frame, "Write")
                .map(|mut a| {
                    a.qualify(&f.context());
                    offered(a)
                })
                .unwrap_or(false);
            assert!(!eligible, "{key}");
        }
    }
}

#[test]
fn portable_filesystem_guards_refuse_static_exclusions() {
    let mut f = Fixture::new();
    let path = f.root.join("file");
    fs::write(&path, "old").unwrap();
    assert!(offered(f.approval("Write", f.input("Write"))));
    fs::hard_link(&path, f.root.join("link")).unwrap();
    for tool in ["Write", "Edit"] {
        assert!(!offered(f.approval(tool, f.input(tool))));
    }
    fs::remove_file(f.root.join("link")).unwrap();
    f.screen.read(&path).unwrap();
    assert!(!offered(f.approval("Write", f.input("Write"))));
    let other = Fixture::new();
    for path in [f.root.clone(), other.root.join("file")] {
        let mut input = f.input("Write");
        input["file_path"] = json!(path);
        assert!(!offered(f.approval("Write", input)));
    }
}

#[cfg(windows)]
#[test]
fn windows_unsupported_names_fail_before_filesystem_observation() {
    use crate::session::approval::filesystem::validate_native_path;
    for path in [
        r"C:relative",
        r"\rooted",
        r"\\host\share\file",
        r"\\?\C:\file",
        r"\\.\NUL",
        r"C:\file:stream",
        r"C:\NUL.txt",
        r"C:\COM1",
        r"C:\file.",
        "C:\\file ",
        r"C:\a\..\file",
        r"C:\a\.\file",
    ] {
        assert!(validate_native_path(Path::new(path)).is_err(), "{path}");
    }
}
