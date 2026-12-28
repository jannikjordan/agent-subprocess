use super::decode::codex_items::{AssistantItem, CodexAuthority, CodexObservation, CodexScope};
use super::decode::reports::{ClaudeReports, ClaudeSlot, ClaudeText};
use super::*;
use crate::run::reports::{BlockId, Parser as ReportParser};
use crate::base::failure::Failure;
use serde_json::{Value, json};

#[test]
fn claude_block_index_keeps_distinct_messages_out_of_lookup() {
    let mut claude = ClaudeReports::new(ReportParser::new(None, 0));
    for group in 0..16_000 {
        let message = group.to_string();
        let slot = claude.slot(Some(BlockId { message, index: 3 })).unwrap();
        assert_eq!(slot, (group, 3));
    }
    let key = |index| {
        Some(BlockId {
            message: "0".into(),
            index,
        })
    };
    assert_eq!(claude.slot(key(1)).unwrap(), (0, 1));
    assert_eq!(claude.slot(key(3)).unwrap(), (0, 3));
    assert_eq!(claude.blocks.keys().next(), Some(&(0, 1)));
    assert_eq!(claude.blocks.keys().next_back(), Some(&(15_999, 3)));
    assert_eq!(claude.messages.len(), 16_000);
}

#[test]
fn unidentified_claude_slots_charge_metadata() {
    let mut claude = ClaudeReports::new(ReportParser::new(None, 0));
    claude.metadata_bytes =
        crate::run::operation::MAX_ANSWER_BYTES - std::mem::size_of::<(ClaudeSlot, ClaudeText)>();
    assert_eq!(claude.slot(None), Ok((0, 0)));
    assert_eq!(claude.slot(None).unwrap_err().code, "protocol_error");
    assert_eq!(claude.blocks.len(), 1);
}

#[test]
fn plain_codex_usage_identity_does_not_change_legacy_decoding() {
    for collect_usage in [false, true] {
        let mut decoder = Decoder::new(Provider::Codex, Permission::PromptOnly)
            .collect_usage(collect_usage);
        decoder.decode(br#"{"type":"thread.started","thread_id":"thread"}"#).unwrap();
        decoder.decode(br#"{"type":"turn.started"}"#).unwrap();
        decoder.decode(br#"{"type":"item.completed","item":{"type":"agent_message","text":"Ready.","id":1e1000,"thread_id":1e1000,"turn_id":1e1000}}"#).unwrap();
        decoder.decode(br#"{"type":"turn.completed","usage":{"input_tokens":2}}"#).unwrap();
        assert!(decoder.terminal);
        assert_eq!(decoder.text.as_deref(), Some("Ready."));
        assert_eq!(decoder.usage.unwrap()["input_tokens"], 2);
        assert_eq!(decoder.usage_summary.is_some(), collect_usage);
    }
}

#[test]
fn codex_tool_update_without_completion_leaves_tool_count_unknown() {
    for complete in [false, true] {
        let mut decoder = Decoder::new(Provider::Codex, Permission::WorkspaceRead)
            .collect_usage(true);
        decoder.decode(br#"{"type":"thread.started","thread_id":"thread"}"#).unwrap();
        decoder.decode(br#"{"type":"turn.started","turn_id":"turn"}"#).unwrap();
        decoder.decode(br#"{"type":"item.updated","thread_id":"thread","turn_id":"turn","item":{"type":"command_execution","id":"read"}}"#).unwrap();
        if complete {
            decoder.decode(br#"{"type":"item.completed","thread_id":"thread","turn_id":"turn","item":{"type":"command_execution","id":"read"}}"#).unwrap();
        }
        decoder.decode(br#"{"type":"turn.completed","thread_id":"thread","turn_id":"turn","usage":{"input_tokens":2}}"#).unwrap();
        let summary = decoder.usage_summary.unwrap();
        assert_eq!(summary.input_tokens, Some(2));
        assert_eq!(summary.tool_calls, complete.then_some(1));
    }
}

#[test]
fn codex_selection_and_replay_share_exec_and_acknowledged_scope() {
    let scope = || CodexScope {
        thread: Some("thread"),
        turn: Some("turn"),
    };
    let item = |id, phase, completed_text| CodexObservation::Item {
        id,
        assistant: Some(AssistantItem {
            phase,
            completed_text,
        }),
    };
    for mut selection in [
        CodexAuthority::default(),
        CodexAuthority::acknowledged("thread", "turn").unwrap(),
    ] {
        assert!(
            !selection
                .observe(
                    scope(),
                    item("comment", Some("commentary"), Some("earlier")),
                    false
                )
                .unwrap()
        );
        assert!(
            !selection
                .observe(scope(), item("answer", Some("final_answer"), None), false)
                .unwrap()
        );
        assert!(
            !selection
                .observe(scope(), item("answer", None, Some("final text")), false)
                .unwrap()
        );
        assert!(
            selection
                .observe(scope(), item("answer", None, Some("final text")), false)
                .unwrap()
        );
        assert!(
            selection
                .observe(scope(), item("answer", None, Some("changed")), false)
                .is_err()
        );
        assert_eq!(selection.final_text(), Some("final text"));
    }
    assert!(CodexAuthority::acknowledged("", "turn").is_err());
    let mut acknowledged = CodexAuthority::acknowledged("thread", "turn").unwrap();
    for scope in [
        CodexScope::default(),
        CodexScope {
            thread: None,
            turn: Some("turn"),
        },
        CodexScope {
            thread: Some("thread"),
            turn: None,
        },
        CodexScope {
            thread: Some("foreign"),
            turn: Some("turn"),
        },
        CodexScope {
            thread: Some("thread"),
            turn: Some("foreign"),
        },
    ] {
        assert!(
            acknowledged
                .observe(scope, item("answer", None, Some("untrusted")), false)
                .is_err()
        );
    }
    assert!(acknowledged.final_text().is_none());
}
use crate::base::exact_json::{MAX_OUTPUT_BYTES, Payload, ReadError};

#[test]
fn raw_provider_projection_keeps_exact_payload_and_rejects_repetition() {
    const RESULT: &Shape =
        &Shape::Object(&[("type", Shape::Leaf), ("structured_output", Shape::Raw)]);
    let line = r#"{"type":"result","ignored":1e999,"ignored":[true],"structured_output":{"x":1e-308}}"#;
    let projected = parse_object(line, RESULT).unwrap();
    assert_eq!(projected["type"], "result");
    assert!(!projected.contains_key("ignored"));
    let raw = projected["structured_output"].as_str().unwrap();
    assert_eq!(
        Payload::read(raw.as_bytes(), MAX_OUTPUT_BYTES)
            .unwrap()
            .compact(),
        r#"{"x":1e-308}"#
    );

    let duplicate = r#"{"structured_output":{},"structured_\u006futput":{}}"#;
    assert!(parse_object(duplicate, RESULT).is_none());
    let nested = r#"{"structured_output":{"entries":[{"x":1,"\u0078":2}]}}"#;
    let projected = parse_object(nested, RESULT).unwrap();
    let raw = projected["structured_output"].as_str().unwrap();
    assert_eq!(
        Payload::read(raw.as_bytes(), MAX_OUTPUT_BYTES).err(),
        Some(ReadError::DuplicateMember)
    );

    let huge = r#"{"structured_output":{"x":1e309}}"#;
    let projected = parse_object(huge, RESULT).unwrap();
    let raw = projected["structured_output"].as_str().unwrap();
    assert_eq!(
        Payload::read(raw.as_bytes(), MAX_OUTPUT_BYTES).err(),
        Some(ReadError::Number)
    );
}

#[test]
fn tokens_follow_the_reference_pattern() {
    assert!(is_token("gpt-6-luna"));
    assert!(is_token("claude-haiku:1/2+3.4_5"));
    assert!(!is_token(""));
    assert!(!is_token("-low"));
    assert!(!is_token("low effort"));
    assert!(is_token(&"a".repeat(200)));
    assert!(!is_token(&"a".repeat(201)));
}

const RESUME_ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

#[test]
fn session_ids_are_canonical_lowercase_uuids() {
    assert!(is_session_id(RESUME_ID));
    for refused in [
        "0F8FAD5B-D9CB-469F-A165-70867728950E",
        "{0f8fad5b-d9cb-469f-a165-70867728950e}",
        "0f8fad5bd9cb469fa16570867728950e",
        "0f8fad5b-d9cb-469f-a165-70867728950",
        "0f8fad5b-d9cb-469f-a165-70867728950e0",
        "0f8fad5b-d9cb-469f-a165_70867728950e",
        "0f8fad5b-d9cb-469f-a165-70867728950g",
        "../sessions/0f8fad5b-d9cb-469f-a165",
        "my-session",
        "",
    ] {
        assert!(!is_session_id(refused), "{refused}");
    }
}

#[test]
fn resume_options_stay_before_the_nested_subcommand() {
    let launch = codex_run_launch(
        Permission::PromptOnly,
        Some("m"),
        None,
        "/w",
        Session::Resume(RESUME_ID),
    );
    let argv: Vec<&str> = launch.argv().map(String::as_str).collect();
    assert_eq!(argv[..2], ["exec", "--json"]);
    assert_eq!(
        argv[argv.len() - 5..],
        ["-C", "/w", "resume", RESUME_ID, "-"]
    );
    assert!(!argv.contains(&"--ephemeral"));
    let required: Vec<Requirement> = launch.required().collect();
    assert_eq!(required.len(), 2);
    assert_eq!(required[0].scope, ["exec"]);
    let options = &required[0].options;
    assert!(options.contains(&"-C") && options.contains(&"--sandbox"));
    assert_eq!(required[0].positionals, None);
    assert_eq!(required[1].scope, ["exec", "resume"]);
    assert!(required[1].options.is_empty());
    assert_eq!(required[1].positionals, Some(&["SESSION_ID", "PROMPT"][..]));

    let claude = claude_launch(
        Permission::PromptOnly,
        None,
        None,
        "text",
        Session::Resume(RESUME_ID),
    );
    let argv: Vec<&str> = claude.argv().map(String::as_str).collect();
    assert!(!argv.contains(&"--no-session-persistence"));
    let after = |flag: &str| {
        argv.iter()
            .position(|arg| *arg == flag)
            .map(|index| argv[index + 1])
    };
    assert_eq!(after("--system-prompt-snapshot"), Some("off"));
    assert_eq!(after("--resume"), Some(RESUME_ID));
}

#[test]
fn missing_sessions_are_classified_only_for_the_requested_id_before_start() {
    const OTHER: &str = "11111111-2222-4333-8444-555555555555";
    let claude = |id: &str| format!("No conversation found with session ID: {id}");
    let codex = |id: &str| {
        format!(
            "Error: thread/resume: thread/resume failed: no rollout found for thread id {id} (code -32600)"
        )
    };
    let decoder = |provider, resume| {
        Decoder::new(provider, Permission::PromptOnly).persistent(true, resume)
    };
    let code = |decoder: &Decoder, text: &str| decoder.recognize(text).map(|f| f.code);
    for (provider, own, foreign) in [
        (Provider::Claude, claude(RESUME_ID), codex(RESUME_ID)),
        (Provider::Codex, codex(RESUME_ID), claude(RESUME_ID)),
    ] {
        let resumed = decoder(provider, Some(RESUME_ID));
        assert_eq!(code(&resumed, &own), Some("session_not_found"));
        assert_eq!(
            code(&resumed, &own.to_uppercase()),
            Some("session_not_found")
        );
        // Another provider's wording, another ID, a longer token, no resume.
        assert_eq!(code(&resumed, &foreign), None);
        assert_eq!(code(&resumed, &own.replace(RESUME_ID, OTHER)), None);
        assert_eq!(
            code(&resumed, &own.replace(RESUME_ID, &format!("{RESUME_ID}0"))),
            None
        );
        assert_eq!(code(&decoder(provider, None), &own), None);
        assert_eq!(code(&resumed, "please log in"), Some("auth_required"));
    }
    // After the session started, the same text is an ordinary failure.
    let mut started = decoder(Provider::Codex, Some(RESUME_ID));
    started.decode(br#"{"type":"turn.started"}"#).unwrap();
    assert_eq!(code(&started, &codex(RESUME_ID)), None);
    // A not-found hint seen before the start does not survive it.
    let mut hinted = decoder(Provider::Codex, Some(RESUME_ID));
    let error = serde_json::json!({"type": "error", "message": codex(RESUME_ID)}).to_string();
    hinted.decode(error.as_bytes()).unwrap();
    assert_eq!(
        hinted.hint.as_ref().map(|hint| hint.code),
        Some("session_not_found")
    );
    hinted
        .decode(br#"{"type":"thread.started","thread_id":"t"}"#)
        .unwrap();
    assert!(hinted.hint.is_none());
}

#[test]
fn a_refused_persistent_claude_init_keeps_its_session_id() {
    let init = format!(
        r#"{{"type":"system","subtype":"init","session_id":"{RESUME_ID}","tools":["Bash"],"mcp_servers":[]}}"#
    );
    for (persistent, kept) in [(true, Some(RESUME_ID)), (false, None)] {
        let mut claude =
            Decoder::new(Provider::Claude, Permission::PromptOnly).persistent(persistent, None);
        assert_eq!(
            claude.decode(init.as_bytes()).unwrap_err().code,
            "permission_denied"
        );
        assert_eq!(claude.native_session_id.as_deref(), kept);
    }
}

#[test]
fn codex_never_combines_the_sandbox_with_workspace_permission_keys() {
    // S0 X4: with both, a resumed session read outside the workspace.
    let sessions = [Session::Ephemeral, Session::Resume(RESUME_ID)];
    let profiles = [Permission::PromptOnly, Permission::WorkspaceRead];
    for (permissions, session) in profiles.into_iter().flat_map(|p| sessions.map(|s| (p, s))) {
        let launch = codex_run_launch(permissions, None, None, "/work", session);
        let args: Vec<&str> = launch.argv().map(String::as_str).collect();
        // Separate or attached values: --sandbox x, --sandbox=x, -s x, -sx.
        let sandbox = args.iter().any(|arg| {
            arg.starts_with("--sandbox") || (arg.starts_with("-s") && !arg.starts_with("--"))
        });
        let workspace_keys = args.iter().any(|arg| {
            arg.contains("default_permissions") || arg.contains("permissions.provider-proxy")
        });
        assert_ne!(sandbox, workspace_keys, "{permissions:?}: {args:?}");
    }
}

#[test]
fn every_restricted_turn_launch_turns_sub_agents_off() {
    let sessions = [
        Session::Ephemeral,
        Session::Persistent,
        Session::Resume(RESUME_ID),
    ];
    let turns = [Permission::PromptOnly, Permission::WorkspaceRead]
        .into_iter()
        .flat_map(|p| sessions.map(|s| codex_run_launch(p, None, None, "/w", s)))
        .chain([codex_app_server::images::launch("/w")]);
    for launch in turns {
        for setting in CODEX_SUBAGENTS_DISABLED {
            assert!(launch.argv().any(|arg| arg == setting), "{setting}");
        }
    }
    // These start no turn and must keep running on older Codex versions.
    for launch in [codex_account_launch("/w"), codex_auth_launch("/w")] {
        assert!(!launch.argv().any(|arg| arg.starts_with("agents.")));
    }
}

fn nested(depth: usize) -> String {
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

#[test]
fn deeply_nested_ignored_members_do_not_fail_decoding() {
    let deep = nested(10_000);
    let mut codex = Decoder::new(Provider::Codex, Permission::PromptOnly);
    let record = format!(
        r#"{{"type":"turn.completed","meta":{deep},"usage":{{"input_tokens":3,"x":{deep}}}}}"#
    );
    assert_eq!(codex.decode(record.as_bytes()), Ok(None));
    let usage = codex.usage.expect("usage");
    assert_eq!(Value::Object(usage), serde_json::json!({"input_tokens": 3}));

    let mut claude = Decoder::new(Provider::Claude, Permission::WorkspaceRead);
    let init = r#"{"type":"system","subtype":"init","tools":["Read"],"mcp_servers":[]}"#;
    claude.decode(init.as_bytes()).unwrap();
    let tool = format!(
        r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Read","input":{deep}}}]}}}}"#
    );
    assert_eq!(
        claude.decode(tool.as_bytes()),
        Ok(Some((EventKind::Activity, "tool_started".to_owned())))
    );
}

#[test]
fn an_unusable_count_drops_only_itself() {
    let big = "9".repeat(401);
    let usage = format!(
        r#"{{"input_tokens":{big},"output_tokens":-0,"cached_input_tokens":1.0,"reasoning_output_tokens":18446744073709551615,"cache_read_input_tokens":-3}}"#
    );
    let mut codex = Decoder::new(Provider::Codex, Permission::PromptOnly);
    let record = format!(r#"{{"type":"turn.completed","usage":{usage}}}"#);
    assert_eq!(codex.decode(record.as_bytes()), Ok(None));
    let expected = serde_json::json!({
        "output_tokens": 0,
        "reasoning_output_tokens": u64::MAX,
    });
    assert_eq!(Value::Object(codex.usage.unwrap()), expected);

    let mut claude = Decoder::new(Provider::Claude, Permission::PromptOnly);
    let init = r#"{"type":"system","subtype":"init","tools":[],"mcp_servers":[]}"#;
    claude.decode(init.as_bytes()).unwrap();
    let result = format!(
        r#"{{"type":"result","subtype":"success","is_error":false,"result":"Done.","usage":{usage}}}"#
    );
    assert_eq!(
        claude.decode(result.as_bytes()),
        Ok(Some((EventKind::AnswerSnapshot, "Done.".to_owned())))
    );
    assert_eq!(Value::Object(claude.usage.unwrap()), expected);
}

#[test]
fn kept_members_keep_their_kind() {
    let mut claude = Decoder::new(Provider::Claude, Permission::PromptOnly);
    let servers = format!(
        r#"{{"type":"system","subtype":"init","tools":[],"mcp_servers":[{{"name":{}}}]}}"#,
        nested(1_000)
    );
    assert_eq!(
        claude.decode(servers.as_bytes()).unwrap_err().code,
        "permission_denied"
    );
    let mut claude = Decoder::new(Provider::Claude, Permission::PromptOnly);
    let tools = format!(
        r#"{{"type":"system","subtype":"init","tools":[{}],"mcp_servers":[]}}"#,
        nested(1_000)
    );
    assert_eq!(
        claude.decode(tools.as_bytes()).unwrap_err().code,
        "protocol_error"
    );
    assert!(claude.decode(b"{\"type\":\"result\"} x").is_err());
}

#[test]
fn recognized_errors_are_classified() {
    assert_eq!(
        recognized_error("Error: Unknown option --x").unwrap().code,
        "unsupported_setting"
    );
    assert_eq!(
        recognized_error("Please LOG IN").unwrap().code,
        "auth_required"
    );
    assert_eq!(
        recognized_error("status 429").unwrap().code,
        "quota_exceeded"
    );
    assert!(recognized_error("something else").is_none());
}

const REFUSAL_ID: &str = "00000000-0000-4000-8000-000000000399";

fn refusal_init() -> Value {
    json!({"type":"system","subtype":"init","session_id":REFUSAL_ID,"tools":[],"mcp_servers":[]})
}

fn refusal() -> Value {
    json!({"type":"assistant","session_id":REFUSAL_ID,"message":{"model":"<synthetic>"},
        "local_command_outcome":{"kind":"unavailable_headless"}})
}

/// The next turn of the run answers: nothing before it stuck.
fn assert_answers(claude: &mut Decoder, route: &str) {
    let mut result = zero_turn_result();
    result["num_turns"] = json!(1);
    result["result"] = json!("Synthetic answer.");
    result["structured_output"] = json!({});
    feed(claude, &result).unwrap_or_else(|failure| panic!("{route}: {failure:?}"));
    assert!(claude.terminal && claude.error.is_none(), "{route}: {:?}", claude.error);
}

fn zero_turn_result() -> Value {
    json!({"type":"result","subtype":"success","is_error":false,"session_id":REFUSAL_ID,
        "num_turns":0,"result":"/compact isn't available in this environment."})
}

fn feed(claude: &mut Decoder, record: &Value) -> Result<Decoded, Failure> {
    claude.decode(record.to_string().as_bytes())
}

/// A decoder that has read the init of its session.
fn opened(mut claude: Decoder) -> Decoder {
    feed(&mut claude, &refusal_init()).unwrap();
    claude
}

fn plain() -> Decoder {
    Decoder::new(Provider::Claude, Permission::PromptOnly)
}

#[test]
fn only_an_own_live_top_level_record_refuses_a_command() {
    for (member, value, refused) in [
        ("uuid", json!("any"), true),
        ("session_id", json!("other"), false),
        ("isReplay", json!(true), false),
        ("parent_tool_use_id", json!("parent"), false),
        ("agent_id", json!("agent"), false),
        ("message", json!({"model":"claude-haiku-5-5"}), false),
        ("local_command_outcome", json!({"kind":"other"}), false),
    ] {
        let mut record = refusal();
        record[member] = value;
        let mut claude = opened(plain());
        feed(&mut claude, &record).unwrap();
        assert_eq!(claude.error.is_some(), refused, "{member}");
    }
}

#[test]
fn a_refusal_counts_only_while_the_turn_is_open() {
    let mut early = plain();
    feed(&mut early, &refusal()).unwrap();
    assert!(early.error.is_none());

    let mut late = opened(plain());
    let mut answered = zero_turn_result();
    answered["result"] = json!("Ready.");
    feed(&mut late, &answered).unwrap();
    feed(&mut late, &refusal()).unwrap();
    assert!(late.error.is_none());
    assert_eq!(late.text.as_deref(), Some("Ready."));
}

#[test]
fn no_answer_event_follows_a_refused_command() {
    let delta = json!({"type":"stream_event","session_id":REFUSAL_ID,
        "event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"late"}}});
    let message = json!({"type":"assistant","session_id":REFUSAL_ID,
        "message":{"model":"claude-haiku-5-5","content":[{"type":"text","text":"late"}]}});
    let mut claude = opened(plain());
    feed(&mut claude, &refusal()).unwrap();
    for record in [delta, message, zero_turn_result()] {
        assert_eq!(feed(&mut claude, &record).unwrap(), None, "{record}");
    }
    assert!(claude.text.is_none());
    assert_eq!(claude.error.as_ref().unwrap().code, "invalid_request");
}

#[test]
fn a_refusal_drops_the_pending_report_text() {
    let delta = |text: &str| json!({"type":"stream_event","session_id":REFUSAL_ID,
        "event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}});
    for before in [true, false] {
        let mut claude = plain();
        claude.enable_reports(
            crate::run::reports::ReportSpec::read(
                br#"{"reports":[{"name":"checked","fields":{"name":"string"}}]}"#,
            )
            .unwrap(),
        );
        feed(&mut claude, &refusal_init()).unwrap();
        let records = [delta("@@report {\"name\":"), refusal()];
        let records = if before { records } else { [records[1].clone(), records[0].clone()] };
        for record in records {
            feed(&mut claude, &record).unwrap();
        }
        claude.take_report_record();
        assert!(claude.interrupt_reports().is_empty(), "before: {before}");
    }
}

#[test]
fn a_foreign_result_after_a_refusal_changes_nothing() {
    let mut claude = opened(plain());
    feed(&mut claude, &refusal()).unwrap();
    let mut foreign = zero_turn_result();
    foreign["session_id"] = json!("foreign");
    foreign["usage"] = json!({"input_tokens":7});
    feed(&mut claude, &foreign).unwrap();
    assert_eq!(claude.native_session_id.as_deref(), Some(REFUSAL_ID));
    assert!(claude.usage.is_none() && !claude.terminal);
    assert_eq!(claude.error.as_ref().unwrap().code, "invalid_request");
}

#[test]
fn the_result_of_a_refused_command_passes_the_usual_checks() {
    let turns = |limit, count: u64| {
        let mut claude = opened(plain().expect_max_turns(Some(limit)));
        feed(&mut claude, &refusal()).unwrap();
        let mut result = zero_turn_result();
        result["num_turns"] = json!(count);
        feed(&mut claude, &result).map(|_| claude.error.map(|error| error.code))
    };
    assert_eq!(turns(1, 0).unwrap(), Some("invalid_request"));
    assert_eq!(turns(1, 3).unwrap_err().code, "protocol_error");

    let mut failed = zero_turn_result();
    failed["subtype"] = json!("error_during_execution");
    failed["is_error"] = json!(true);
    let mut claude = opened(plain());
    feed(&mut claude, &refusal()).unwrap();
    feed(&mut claude, &failed).unwrap();
    assert_eq!(claude.error.as_ref().unwrap().code, "invalid_request");

    let mut claude = opened(plain());
    feed(&mut claude, &refusal()).unwrap();
    let mut malformed = zero_turn_result();
    malformed["result"] = json!(1);
    assert_eq!(feed(&mut claude, &malformed).unwrap_err().code, "protocol_error");
}

/// One decoder per Claude route, with its init read.
fn routes() -> [(&'static str, Decoder); 5] {
    let mut schema = plain();
    schema.enable_output_schema();
    let mut reports = plain();
    reports.enable_reports(
        crate::run::reports::ReportSpec::read(
            br#"{"reports":[{"name":"checked","fields":{"name":"string"}}]}"#,
        )
        .unwrap(),
    );
    let mut native = plain();
    native.require_web_search();
    [
        ("plain", plain()),
        ("max_turns", plain().expect_max_turns(Some(2))),
        ("schema", schema),
        ("reports", reports),
        ("native", native),
    ]
    .map(|(route, mut claude)| {
        let mut init = refusal_init();
        if route == "native" {
            init["tools"] = json!(["WebSearch"]);
            init["permissionMode"] = json!("dontAsk");
        }
        feed(&mut claude, &init).unwrap();
        (route, claude)
    })
}

/// The refusal record with `members` written in front of its own.
fn refusal_with(members: &str) -> String {
    format!("{{{members},{}", &refusal().to_string()[1..])
}

#[test]
fn odd_or_repeated_refusal_members_fail_no_record() {
    let repeated = [
        r#""local_command_outcome":{"kind":"other"}"#,
        r#""local_command_outcome":1e999"#,
    ];
    let unrelated = [
        r#""local_command_outcome":1,"local_command_outcome":2"#,
        r#""local_command_outcome":{"kind":"a","kind":"b"}"#,
        r#""local_command_outcome":{"kind":1e999}"#,
        r#""message":{"model":"a","model":"b"}"#,
        r#""message":{"model":1e999}"#,
    ];
    for (route, mut claude) in routes() {
        for members in unrelated {
            // These routes read the model before there was a refusal to find.
            if ["reports", "max_turns"].contains(&route) && members.starts_with(r#""message""#) {
                continue;
            }
            let record = format!(r#"{{"type":"rate_limit_event",{members}}}"#);
            assert!(claude.decode(record.as_bytes()).is_ok(), "{route}: {members}");
        }
        for members in repeated {
            claude.decode(refusal_with(members).as_bytes()).unwrap();
            assert!(claude.error.is_none(), "{route}: {members}");
        }
        assert_answers(&mut claude, route);
    }
    for members in [r#""isReplay":1e999"#, r#""agent_id":1e999"#] {
        let mut claude = opened(plain());
        claude.decode(refusal_with(members).as_bytes()).unwrap();
        assert!(claude.error.is_none(), "{members}");
    }
}

#[test]
fn a_repeated_model_never_counts_as_a_refusal() {
    let record = refusal().to_string().replace(
        r#""model":"<synthetic>""#,
        r#""model":"claude-haiku","model":"<synthetic>""#,
    );
    for (route, mut claude) in routes() {
        // Strict routes end the run here; the others keep the member as ambiguous.
        let read = claude.decode(record.as_bytes());
        assert!(claude.error.is_none(), "{route}: {:?}", claude.error);
        match read {
            Ok(_) => assert_answers(&mut claude, route),
            Err(failure) => assert_eq!(failure.code, "protocol_error", "{route}"),
        }
    }
}

#[test]
fn a_record_the_identified_routes_cannot_read_is_still_rejected_without_usage() {
    for members in [r#""isReplay":1e999"#, r#""agent_id":1e999"#, r#""isReplay":false,"isReplay":false"#] {
        for (route, mut claude) in routes() {
            let read = claude.decode(refusal_with(members).as_bytes());
            let strict = ["max_turns", "schema", "reports"].contains(&route);
            assert_eq!(read.is_err(), strict, "{route}: {members}");
            assert!(claude.error.is_none(), "{route}: {members}");
            if !strict {
                assert_answers(&mut claude, route);
            }
        }
    }
}
