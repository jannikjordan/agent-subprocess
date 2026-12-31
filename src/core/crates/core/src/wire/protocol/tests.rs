use super::*;
use crate::base::failure::Failure;
use crate::providers::EventKind;
use crate::rules::run_rules::TITLE_PERMITS;
use crate::wire::frames::{OPEN_SESSION, parse_operation_frame, parse_session_frame, run_selector_failure};
use crate::wire::members::{Field, members, plain, raw_payload};
use crate::wire::output::{write_frames, write_line};
use crate::wire::queue::Pending;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Instant;

#[test]
fn model_family_wire_keeps_literal_values_and_rejects_ambiguous_frames() {
    let run = |selection| {
        let frame = format!(r#"{{"type":"run","run_id":"run","provider":"codex","cwd":".","prompt":"test","permissions":"prompt_only","deadline_seconds":1,{selection}}}"#);
        parse_frame(frame.as_bytes(), true)
    };
    let Inbound::Run(literal) = run(r#""model":"luna""#) else {
        panic!("literal model must parse");
    };
    assert_eq!(literal.selection.model.as_deref(), Some("luna"));
    assert!(literal.model_family.is_none());
    let Inbound::Run(alias) = run(r#""model_selector":{"family":"luna"}"#) else {
        panic!("family selector must parse");
    };
    assert_eq!(alias.model_family.as_deref(), Some("luna"));
    assert!(alias.selection.model.is_none());
    for selection in [
        r#""model":"luna","model_selector":{"family":"luna"}"#,
        r#""model_selector":{"family":"luna","family":"astra"}"#,
        r#""model_selector":{"family":"o3"}"#,
    ] {
        assert!(matches!(run(selection), Inbound::InvalidRun { .. }));
    }
}

/// A run without any opt-in asks the rules of `check` too.
#[test]
fn a_plain_run_asks_check() {
    let frame = r#"{"type":"run","run_id":"run","provider":"claude","cwd":".","prompt":"test","permissions":"prompt_only","deadline_seconds":1,"max_used_percent":[]}"#;
    let Inbound::Run(request) = parse_frame(frame.as_bytes(), true) else {
        panic!("{frame}");
    };
    assert_eq!(request.selector_failure.expect("refused").code, "invalid_request");
}

#[test]
fn model_literal_leaves_the_choice_between_id_and_family_to_the_core() {
    let run = |members: &str| {
        let frame = format!(r#"{{"type":"run","run_id":"run","provider":"codex","cwd":".","prompt":"test","permissions":"prompt_only","deadline_seconds":1,{members}}}"#);
        parse_frame(frame.as_bytes(), true)
    };
    for (members, family) in [
        (r#""model":"luna","model_literal":false"#, true),
        (r#""model":"luna","model_literal":true"#, false),
        (r#""model":"luna""#, false),
        (r#""model":"gpt-6-luna","model_literal":false"#, false),
    ] {
        let Inbound::Run(request) = run(members) else {
            panic!("{members}");
        };
        assert_eq!(request.model_family.is_some(), family, "{members}");
        assert_eq!(request.selection.model.is_none(), family, "{members}");
    }
    assert!(matches!(run(r#""model":"luna","model_literal":1"#), Inbound::InvalidRun { .. }));
}

use crate::base::exact_json::{Payload, ReadError};

#[test]
fn native_tools_refuse_configured_runs_and_resume_in_the_wire_selector() {
    for (fields, reason) in [
        (
            json!({"permissions":"user_cli","workspace_trusted":true}),
            "configured",
        ),
        (
            json!({"permissions":"prompt_only","session":"persistent","resume_session_id":"00000000-0000-0000-0000-000000000001"}),
            "resume",
        ),
    ] {
        let mut frame = fields.as_object().unwrap().clone();
        frame.insert("deadline_seconds".to_owned(), json!(5));
        frame.insert("provider".to_owned(), json!("codex"));
        frame.insert("native_tools".to_owned(), json!(["image_generation"]));
        let failure = run_selector_failure(&frame).unwrap().to_json();
        assert_eq!(failure["code"], "unsupported_setting");
        assert_eq!(failure["tool"], "image_generation");
        assert_eq!(failure["reason"], reason);
    }
}

#[test]
fn removed_attestation_is_refused_on_every_operation() {
    for (permissions, fields) in [
        ("app_tools", r#","app_tools":{"command":"/synthetic/server","allowed_tools":["ping"]}"#),
        ("prompt_only", ""),
    ] {
        for value in ["true", "false", "null"] {
            let frame = format!(
                r#"{{"type":"run","run_id":"old","provider":"claude","cwd":"/synthetic","prompt":"Synthetic","deadline_seconds":5,"permissions":"{permissions}"{fields},"host_policy_attested":{value}}}"#
            );
            let Inbound::Run(request) = parse_frame(frame.as_bytes(), true) else {
                panic!("attributable request");
            };
            let failure = request.selector_failure.expect("refused");
            assert_eq!(failure.code, "unsupported_setting", "{frame}");
            assert!(failure.message.contains("supervisor"));
        }
    }
}

#[test]
fn configured_consent_is_explicit_and_duplicate_aware() {
    let prefix = r#"{"type":"run","run_id":"configured","provider":"claude","cwd":"/synthetic","prompt":"Synthetic","permissions":"user_cli","deadline_seconds":5"#;
    for (consent, accepted) in [
        ("", false),
        (",\"workspace_trusted\":false", false),
        (",\"workspace_trusted\":null", false),
        (",\"workspace_trusted\":true", true),
    ] {
        let Inbound::Run(request) =
            parse_frame(format!("{prefix}{consent}}}").as_bytes(), true)
        else {
            panic!("attributable request");
        };
        assert_eq!(request.workspace_trusted, accepted);
        assert_eq!(request.selector_failure.is_none(), accepted);
    }
    assert!(matches!(
        parse_frame(
            format!("{prefix},\"workspace_trusted\":true,\"workspace_trusted\":true}}")
                .as_bytes(),
            true
        ),
        Inbound::InvalidRun { .. }
    ));
}

#[test]
fn raw_request_projection_retains_attribution_and_rejects_repeated_payloads() {
    const FIELDS: &[Field] = &[
        plain("type"),
        plain("run_id"),
        plain("provider"),
        raw_payload("output_schema"),
    ];
    let project = |body: &str| {
        members(
            &format!(r#"{{"type":"run","run_id":"job","provider":"claude",{body}}}"#),
            FIELDS,
        )
        .unwrap()
    };
    let captured =
        project(r#""output_schema":{"value":9007199254740993.0},"ignored":1e999,"ignored":2"#);
    assert_eq!(captured["output_schema"], r#"{"value":9007199254740993.0}"#);
    assert!(!captured.contains_key("ignored"));
    let nullable = project(r#""output_schema":null"#);
    assert_eq!(nullable["output_schema"], "null");
    let missing = project(r#""ignored":null"#);
    assert!(!missing.contains_key("output_schema"));

    let repeated = project(r#""output_schema":{},"\u006futput_schema":{}"#);
    assert_eq!(repeated["run_id"], "job");
    assert_eq!(repeated["provider"], "claude");
    assert!(repeated["output_schema"].is_null());

    let nested = project(r#""output_schema":{"x":1,"\u0078":2}"#);
    let raw = nested["output_schema"].as_str().unwrap();
    assert_eq!(
        Payload::read(raw.as_bytes(), 1024).err(),
        Some(ReadError::DuplicateMember)
    );
}

#[test]
fn credit_reserves_exact_bytes_and_cumulative_prefix() {
    let writer = Writer::new();
    writer
        .configure_event_window(
            "s1",
            json!({"event_window":{"frames":2,"bytes":33554432}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    for _ in 0..3 {
        writer.session_event(
            json!({"kind":"answer_snapshot", "data":{"text":"x"}}),
            SessionCapacity::Event,
        );
    }
    {
        let mut queue = writer.shared.0.lock().unwrap();
        assert!(queue.next_write(8).is_some());
        assert!(queue.next_write(9).is_some());
        assert!(queue.next_write(10).is_none());
        let credit = queue.credit.as_ref().unwrap();
        assert_eq!(
            credit.ledger.iter().map(|(_, size)| size).sum::<usize>(),
            credit.used
        );
        let mut encoded = json!({"kind":"answer_snapshot", "data":{"text":"x"}, "sequence":9});
        assert_eq!(
            credit.ledger[0].1,
            serde_json::to_vec(&encoded).unwrap().len() + 1
        );
        encoded["sequence"] = json!(10);
        assert_eq!(
            credit.ledger[1].1,
            serde_json::to_vec(&encoded).unwrap().len() + 1
        );
    }
    assert!(writer.acknowledge("wrong", 10).is_err());
    assert!(writer.acknowledge("s1", 11).is_err());
    writer.acknowledge("s1", 10).unwrap();
    assert!(writer.acknowledge("s1", 9).is_err());
    let mut queue = writer.shared.0.lock().unwrap();
    assert_eq!(queue.credit.as_ref().unwrap().used, 0);
    assert!(queue.next_write(10).is_some());
}

#[test]
fn byte_credit_barrier_and_title_reservations_are_independent() {
    let writer = Writer::new();
    writer
        .configure_event_window(
            "s1",
            json!({"event_window":{"frames":512,"bytes":33554432}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    // A maximum-sized outstanding frame independently exhausts bytes.
    {
        let mut queue = writer.shared.0.lock().unwrap();
        let credit = queue.credit.as_mut().unwrap();
        credit.used = 33554432;
        credit.ledger.push_back((1, 33554432));
    }
    writer.session_event(json!({"kind":"turn_finished"}), SessionCapacity::Report);
    assert!(writer.shared.0.lock().unwrap().next_write(1).is_none());
    writer.admit_command("ordinary", false);
    writer.admit_command("close", true);
    writer.session_event(
        json!({"kind":"command_result", "data":{"command_id":"ordinary"}}),
        SessionCapacity::Command(Arc::new(writer.command_slots_for_test())),
    );
    assert!(writer.shared.0.lock().unwrap().next_write(1).is_some());
    writer.finish_session(
        json!({"session_ref":"s1","provider":"codex","status":"closed","error":null}),
    );
    {
        let mut queue = writer.shared.0.lock().unwrap();
        let Some(Pending::Barrier(barrier)) = queue.next_write(2) else {
            panic!("barrier missing")
        };
        assert_eq!(barrier["last_sequence"], 2);
        assert_eq!(barrier["ordinary_count"], 1);
        assert_eq!(barrier["close_id"], "close");
        assert!(queue.next_write(2).is_some());
    }
    let permits: Vec<_> = (0..256).map(|_| writer.title_slot().unwrap()).collect();
    assert!(writer.title_slot().is_none());
    drop(permits);
    assert!(writer.title_slot().is_some());
}

#[test]
fn maximum_legal_frame_waits_for_byte_credit_and_oversize_fails() {
    let writer = Writer::new();
    writer
        .configure_event_window(
            "s1",
            json!({"event_window":{"frames":512,"bytes":33554432}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    writer.session_event(
        json!({"kind":"answer_snapshot","data":{"text":"small"}}),
        SessionCapacity::Event,
    );
    let mut frame = json!({"kind":"answer_snapshot","data":{"text":""},"sequence":2});
    let overhead = serde_json::to_vec(&frame).unwrap().len() + 1;
    frame["data"]["text"] = json!("x".repeat(MAX_CORE_FRAME - overhead));
    writer.session_event(frame.clone(), SessionCapacity::Event);
    {
        let mut queue = writer.shared.0.lock().unwrap();
        assert!(queue.next_write(0).is_some());
        assert!(queue.next_write(1).is_none());
    }
    writer.acknowledge("s1", 1).unwrap();
    assert!(writer.shared.0.lock().unwrap().next_write(1).is_some());
    assert_eq!(
        writer
            .shared
            .0
            .lock()
            .unwrap()
            .credit
            .as_ref()
            .unwrap()
            .used,
        MAX_CORE_FRAME
    );
    writer.acknowledge("s1", 2).unwrap();
    frame["data"]["text"].as_str().unwrap();
    frame["data"]["text"] = json!("x".repeat(MAX_CORE_FRAME - overhead + 1));
    writer.session_event(frame, SessionCapacity::Event);
    let mut queue = writer.shared.0.lock().unwrap();
    assert!(queue.next_write(2).is_none());
    assert!(queue.closed);
}

#[test]
fn credit_and_window_require_strict_unsigned_unique_members() {
    for text in [
        r#"{"type":"event_credit","session_ref":"s1","through":1.0}"#,
        r#"{"type":"event_credit","session_ref":"s1","through":1e0}"#,
        r#"{"type":"event_credit","session_ref":"s1","through":1,"through":2}"#,
        r#"{"type":"event_credit","session_ref":"s1","through":18446744073709551616}"#,
        r#"{"type":"event_credit","session_ref":"s1","through":0}"#,
    ] {
        assert!(
            matches!(parse_session_frame(text), Inbound::Invalid),
            "{text}"
        );
    }
    assert!(matches!(
        parse_session_frame(
            r#"{"type":"event_credit","session_ref":"s1","through":18446744073709551615,"unknown":0}"#
        ),
        Inbound::EventCredit(_, u64::MAX)
    ));
    let writer = Writer::new();
    assert!(writer.acknowledge("s1", 1).is_err());
    for window in [
        json!({"frames":0,"bytes":33554432}),
        json!({"frames":1,"bytes":33554431}),
        json!({"frames":1}),
        json!({"frames":1.0,"bytes":33554432}),
    ] {
        assert!(
            writer
                .configure_event_window(
                    "s1",
                    json!({"event_window":window}).as_object().unwrap()
                )
                .is_err()
        );
    }
    assert!(
        members(
            r#"{"event_window":{"frames":1,"frames":2,"bytes":33554432}}"#,
            OPEN_SESSION
        )
        .is_none()
    );
}

#[test]
fn partial_pipe_writes_publish_credit_and_receipts_precede_terminal_drain() {
    struct Pipe {
        bytes: Vec<u8>,
        lines: std::sync::mpsc::Sender<Value>,
        resume: std::sync::mpsc::Receiver<()>,
    }
    impl Write for Pipe {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let size = data.len().min(7);
            self.bytes.extend_from_slice(&data[..size]);
            if self.bytes.last() == Some(&b'\n') {
                self.lines
                    .send(serde_json::from_slice(&self.bytes).unwrap())
                    .unwrap();
                self.bytes.clear();
                self.resume
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            }
            Ok(size)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let writer = Writer::new();
    writer
        .configure_event_window(
            "s1",
            json!({"event_window":{"frames":1,"bytes":33554432}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    writer.session_event(
        json!({"kind":"answer_snapshot","data":{"text":"first"}}),
        SessionCapacity::Event,
    );
    writer.session_event(
        json!({"kind":"turn_finished","data":{"outcome":"completed"}}),
        SessionCapacity::Report,
    );
    let (lines, receive) = std::sync::mpsc::channel();
    let (resume, next) = std::sync::mpsc::channel();
    let shared = writer.shared.clone();
    let thread = std::thread::spawn(move || {
        write_frames(
            &mut Pipe {
                bytes: Vec::new(),
                lines,
                resume: next,
            },
            &shared,
            &Mutex::new(None),
        )
    });
    let read = || {
        receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
    };
    let first = read();
    assert_eq!(first["sequence"], 1);
    // Acknowledgement can arrive before write_all returns from its final partial write.
    writer.acknowledge("s1", 1).unwrap();
    resume.send(()).unwrap();
    let terminal = read();
    assert_eq!(terminal["kind"], "turn_finished");
    writer.admit_command("c1", false);
    writer.session_event(json!({"kind":"command_result","data":{"command_id":"c1","outcome":"rejected","error":{"code":"invalid_request","message":"x".repeat(4096)}}}), SessionCapacity::Command(Arc::new(writer.command_slots_for_test())));
    writer.session_event(
        json!({"kind":"title"}),
        SessionCapacity::ConfirmedTitle(Arc::new(writer.title_slot().unwrap())),
    );
    writer.session_event(json!({"kind":"approval_resolved"}), SessionCapacity::Event);
    resume.send(()).unwrap();
    let receipt = read();
    assert_eq!(receipt["kind"], "command_result");
    assert_eq!(receipt["sequence"], 3);
    assert_eq!(
        receipt["data"]["error"]["message"],
        "The command was rejected."
    );
    assert_eq!(receipt["data"]["error"]["code"], "invalid_request");
    assert_eq!(writer.command_slots.available_permits(), WRITER_QUEUE - 1);
    writer.finish_session(
        json!({"session_ref":"s1","provider":"codex","status":"closed","error":null}),
    );
    resume.send(()).unwrap();
    let barrier = read();
    assert_eq!(barrier["type"], "commands_done");
    assert_eq!(writer.command_slots.available_permits(), WRITER_QUEUE);
    assert_eq!(barrier["last_sequence"], 3);
    resume.send(()).unwrap();
    assert_eq!(read()["kind"], "title");
    assert_eq!(writer.title_slots.available_permits(), TITLE_PERMITS - 1);
    resume.send(()).unwrap();
    assert_eq!(read()["kind"], "approval_resolved");
    assert_eq!(writer.title_slots.available_permits(), TITLE_PERMITS);
    resume.send(()).unwrap();
    assert_eq!(read()["type"], "finished");
    resume.send(()).unwrap();
    thread.join().unwrap();
}

fn kinds(writer: &Writer) -> (Vec<&'static str>, bool) {
    let (lock, _) = &*writer.shared;
    let mut queue = lock.lock().unwrap();
    let mut kinds = Vec::new();
    while let Some(frame) = queue.next() {
        kinds.push(match frame {
            Pending::Hello => "hello",
            Pending::Auth(..) => "auth",
            Pending::Barrier(_) => "commands_done",
            Pending::Event(RunEvent::Plain(kind, _)) => kind.name(),
            Pending::Event(RunEvent::Report(_)) => "report",
            Pending::Event(RunEvent::Usage(_)) => "usage",
            Pending::Event(RunEvent::ToolInventory(_)) => "tool_inventory",
            Pending::Event(RunEvent::AppTool(_)) => "app_tool",
            Pending::Session(..) => "session_event",
        });
    }
    (kinds, queue.truncated)
}

fn idle_writer() -> Writer {
    Writer::new()
}

#[test]
fn session_queue_policy_matches_the_wire_contract() {
    let runner: Value =
        serde_json::from_str(include_str!("../../../../../../../tests/conformance/runner.json"))
            .unwrap();
    assert_eq!(
        runner["close_grace_seconds"].as_f64(),
        Some(crate::session::CLOSE_GRACE.as_secs_f64())
    );
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../../protocol/schema/session-event.schema.json"
    ))
    .unwrap();
    let statuses = [
        Value::Null,
        json!("updated"),
        json!("started"),
        json!("completed"),
        json!("declined"),
        json!("failed"),
    ];
    for kind in schema["properties"]["kind"]["enum"].as_array().unwrap() {
        for status in &statuses {
            let allowed = schema["x-droppable"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| {
                    &entry["kind"] == kind
                        && (entry["status"].is_null() || &entry["status"] == status)
                });
            assert_eq!(
                droppable_kind(kind.as_str().unwrap(), &json!({"status":status})),
                allowed
            );
        }
    }
}

#[test]
fn provider_titles_use_ordinary_slots_before_replacing_reserved_updates() {
    let writer = idle_writer();
    let title = |name| json!({"kind":"title","data":{"title":name}});
    for name in ["first", "second"] {
        assert!(writer.session_event(title(name), SessionCapacity::TitleUpdate));
    }
    for _ in 2..WRITER_QUEUE {
        assert!(writer.session_event(Value::Null, SessionCapacity::Event));
    }
    for name in ["superseded", "latest"] {
        assert!(writer.session_event(title(name), SessionCapacity::TitleUpdate));
    }
    assert_eq!(writer.take_session_event(), Some(title("first")));
    assert_eq!(writer.take_session_event(), Some(title("second")));
    for _ in 2..WRITER_QUEUE {
        assert_eq!(writer.take_session_event(), Some(Value::Null));
    }
    assert_eq!(writer.take_session_event(), Some(title("latest")));
    let notice = writer.take_session_event().unwrap();
    assert_eq!(
        notice["data"],
        json!({"reason":"events_discarded","count":1})
    );
    assert!(writer.take_session_event().is_none());
}

#[test]
fn close_cutoff_keeps_the_latest_provider_title_in_event_order() {
    let writer = idle_writer();
    let title = |name| json!({"kind":"title","data":{"title":name}});
    for _ in 0..WRITER_QUEUE {
        assert!(writer.session_event(Value::Null, SessionCapacity::Event));
    }
    assert!(writer.session_event(title("older"), SessionCapacity::TitleUpdate));
    assert_eq!(writer.take_session_event(), Some(Value::Null));

    let credit = Arc::new(writer.reserve_command_slot());
    let confirmed = title("confirmed");
    let receipt = json!({"kind":"command_result","data":{"command_id":"rename","outcome":"accepted","error":null}});
    assert!(writer.session_event(
        confirmed.clone(),
        SessionCapacity::ConfirmedTitle(Arc::clone(&credit))
    ));
    assert!(writer.session_event(title("latest"), SessionCapacity::TitleUpdate));
    assert!(writer.session_event(receipt.clone(), SessionCapacity::Command(credit)));

    writer.discard_session_events_after(Instant::now());
    assert_eq!(writer.take_session_event(), Some(receipt));
    assert_eq!(writer.take_session_event(), Some(confirmed));
    assert_eq!(writer.take_session_event(), Some(title("latest")));
    let notice = writer.take_session_event().unwrap();
    assert_eq!(
        notice["data"],
        json!({"reason":"events_discarded","count":WRITER_QUEUE})
    );
    assert!(writer.take_session_event().is_none());
}

#[test]
fn close_counts_protected_and_progress_discards_together() {
    let writer = idle_writer();
    for kind in ["answer_delta", "answer_snapshot", "answer_delta"] {
        writer.session_event(json!({"kind":kind}), SessionCapacity::Event);
    }
    writer.discard_session_events_after(Instant::now());
    let notice = writer.take_session_event().unwrap();
    assert_eq!(
        notice["data"],
        json!({"reason":"events_discarded","count":3})
    );
    assert!(writer.take_session_event().is_none());
}

#[test]
fn writing_turn_finished_allows_an_immediate_follow_up() {
    struct FollowUpOnWrite<'a> {
        writer: &'a Writer,
        next_turn: Option<OwnedSemaphorePermit>,
    }

    impl Write for FollowUpOnWrite<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            assert!(bytes.ends_with(b"\n"));
            let frame: Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(frame["kind"], "turn_finished");
            // The reader can submit the next turn before this write returns.
            self.next_turn = self.writer.turn_slot();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let writer = idle_writer();
    let terminal = writer.turn_slot().unwrap();
    assert!(writer.session_event(
        json!({"kind":"turn_finished"}),
        SessionCapacity::TurnEnd(terminal),
    ));
    assert!(writer.turn_slot().is_none());
    writer.close();
    let mut output = FollowUpOnWrite {
        writer: &writer,
        next_turn: None,
    };
    write_frames(&mut output, &writer.shared, &Mutex::new(None));
    assert!(
        output.next_turn.is_some(),
        "the follow-up could not reserve its turn"
    );
}

#[test]
fn a_context_reading_without_credit_starts_no_deadline_and_holds_nothing_back() {
    let writer = Writer::new();
    writer
        .configure_event_window(
            "s1",
            json!({"event_window":{"frames":1,"bytes":33554432}}).as_object().unwrap(),
        )
        .unwrap();
    writer.session_event(json!({"kind":"approval_resolved"}), SessionCapacity::Event);
    assert!(writer.select_credit_for_test(0));
    writer.session_event(json!({"kind":"context"}), SessionCapacity::Context);
    assert!(writer.next_credit_frame_for_test(1).is_none());
    assert!(writer.credit_deadline().is_none());
    // A frame that needs no credit passes the waiting reading.
    writer.session_event(json!({"kind":"answer_delta","data":{}}), SessionCapacity::Event);
    assert_eq!(writer.next_credit_frame_for_test(1).expect("passes")["kind"], "answer_delta");
    // A required frame behind it starts the deadline as ever.
    writer.session_event(json!({"kind":"approval_resolved"}), SessionCapacity::Event);
    assert!(writer.next_credit_frame_for_test(2).is_none());
    assert!(writer.credit_deadline().is_some());
    writer.acknowledge("s1", 1).unwrap();
    assert_eq!(writer.next_credit_frame_for_test(2).expect("due")["kind"], "approval_resolved");
    writer.acknowledge("s1", 3).unwrap();
    assert_eq!(writer.next_credit_frame_for_test(3).expect("waited")["kind"], "context");
}

#[tokio::test]
async fn negotiated_command_saturation_does_not_block_credit_or_barrier() {
    use std::future::Future;
    let writer = Writer::new();
    writer
        .configure_event_window(
            "s1",
            json!({"event_window":{"frames":1,"bytes":33554432}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    writer.session_event(json!({"kind":"answer_snapshot"}), SessionCapacity::Event);
    assert!(writer.select_credit_for_test(0));
    writer.session_event(json!({"kind":"approval_resolved"}), SessionCapacity::Event);
    assert!(!writer.select_credit_for_test(1));
    for number in 0..WRITER_QUEUE {
        writer.admit_command(&format!("c{number}"), false);
        let permit = writer.command_slot().await.unwrap();
        writer.session_event(
            json!({"kind":"command_result","data":{"command_id":format!("c{number}")}}),
            SessionCapacity::Command(permit.into()),
        );
    }
    assert_eq!(writer.command_slots.available_permits(), 0);
    let waiting = writer.command_slot();
    tokio::pin!(waiting);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(waiting.as_mut().poll(&mut cx).is_pending());
    writer.acknowledge("s1", 1).unwrap();
    assert!(waiting.as_mut().poll(&mut cx).is_pending());
    assert!(writer.select_credit_for_test(1));
    drop(waiting.await.unwrap());
    writer.finish_session(
        json!({"session_ref":"s1","provider":"codex","status":"closed","error":null}),
    );
    let mut queue = writer.shared.0.lock().unwrap();
    for sequence in 2..=WRITER_QUEUE as u64 {
        let Some(Pending::Session(frame, _)) = queue.next_write(sequence) else {
            panic!("missing receipt")
        };
        assert_eq!(frame["kind"], "command_result");
    }
    let Some(Pending::Barrier(done)) = queue.next_write(257) else {
        panic!("missing barrier")
    };
    assert_eq!(done["ordinary_count"], WRITER_QUEUE);
    let Some(Pending::Session(frame, _)) = queue.next_write(257) else {
        panic!("lost protected event")
    };
    assert_eq!(frame["kind"], "approval_resolved");
    assert!(queue.commands.is_empty());
    assert!(queue.frames.is_empty());
    assert_eq!(queue.counts, [0, 0]);
}

#[tokio::test]
async fn protected_session_frames_have_independent_capacity() {
    let writer = idle_writer();
    let terminal = writer.turn_slot().unwrap();
    for _ in 0..WRITER_QUEUE {
        assert!(writer.session_event(Value::Null, SessionCapacity::Event));
        let result = writer.command_slot().await.unwrap();
        assert!(writer.session_event(Value::Null, SessionCapacity::Command(result.into())));
    }
    assert!(!writer.session_event(Value::Null, SessionCapacity::Event));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), writer.command_slot())
            .await
            .is_err()
    );
    assert!(writer.session_event(Value::Null, SessionCapacity::TurnEnd(terminal)));
    assert_eq!(kinds(&writer).0.len(), WRITER_QUEUE * 2 + 2);
    assert!(writer.command_slot().await.is_some());
    assert_eq!(writer.turn_slots.available_permits(), 1);
}

#[test]
fn close_ignores_extensions_owned_by_other_command_variants() {
    let close = br#"{"type":"close","command_id":"c1","text":1e999,"text":0,"approval_mode":1e999,"provider":1e999}"#;
    let Inbound::Command(id, frame) = parse_operation_frame(close, false, true) else {
        panic!("close was refused");
    };
    assert_eq!(id, "c1");
    assert_eq!(Value::Object(frame), json!({"type":"close"}));
}

#[test]
fn repeated_command_members_keep_the_first_id_and_no_dispatchable_kind() {
    for raw in [
        r#"{"type":"interrupt","command_id":"c1","command_id":"c2"}"#,
        r#"{"type":"close","command_id":"c1","\u0074ype":"cancel"}"#,
    ] {
        let Inbound::Command(id, frame) = parse_operation_frame(raw.as_bytes(), false, true)
        else {
            panic!("command was not attributable: {raw}");
        };
        assert_eq!(id, "c1", "{raw}");
        assert!(frame.is_empty(), "{frame:?}");
    }
}

#[test]
fn out_of_order_frame_type_cannot_be_attributed_as_a_command() {
    let raw = br#"{"type":"open_session","command_id":"extension","command_id":"repeated"}"#;
    assert!(matches!(
        parse_operation_frame(raw, false, true),
        Inbound::Invalid
    ));
}

#[tokio::test(start_paused = true)]
async fn configured_delta_grace_notice_keeps_identity_and_cancelled_result() {
    let writer = idle_writer();
    for _ in 0..2 {
        assert!(writer.session_event(
            json!({"type":"event","run_id":"configured",
            "provider":"codex","kind":"answer_delta","text":"partial"}),
            SessionCapacity::Event
        ));
    }
    writer.discard_session_events_after(Instant::now() + std::time::Duration::from_secs(5));
    writer.finish_run(RunResult {
        run_id: "configured".into(),
        provider: "codex",
        status: "cancelled",
        text: None,
        error: Some(json!({"code":"cancelled","message":"Cancelled."})),
        native_session_id: None,
        actual_model: None,
    resolved_model: None,
        usage: None,
        usage_summary: None,
        auth_source: None,
        partial_text: None,
        tool_inventory: None,
        structured_output: None,
        artifacts: Vec::new(),
        usage_readings: Vec::new(),
        image_cleanup_error: None,
        compact_message: None,
    });
    tokio::time::advance(std::time::Duration::from_secs(6)).await;
    let mut queue = writer.shared.0.lock().unwrap();
    let Some(Pending::Session(notice, _)) = queue.next() else {
        panic!("discard notice");
    };
    assert_eq!(notice["session_ref"], "configured");
    assert_eq!(notice["provider"], "codex");
    assert_eq!(notice["kind"], "notice");
    assert_eq!(
        notice["data"],
        json!({"reason":"events_discarded","count":2})
    );
    assert!(queue.next().is_none());
    let terminal = serde_json::to_value(queue.finished.as_ref().unwrap()).unwrap();
    assert_eq!(terminal["result"]["status"], "cancelled");
    assert_eq!(terminal["result"]["run_id"], "configured");
}

#[test]
fn overflow_drops_live_updates_and_keeps_the_newest_snapshot() {
    let writer = idle_writer();
    for _ in 0..WRITER_QUEUE {
        writer.event(RunEvent::Plain(
            EventKind::Activity,
            Some("turn_started".to_owned()),
        ));
    }
    for (kind, text) in [
        (EventKind::AnswerDelta, "lost"),
        (EventKind::AnswerSnapshot, "old"),
        (EventKind::AnswerSnapshot, "new"),
    ] {
        writer.event(RunEvent::Plain(kind, Some(text.to_owned())));
    }
    {
        let (lock, _) = &*writer.shared;
        let queue = lock.lock().unwrap();
        assert_eq!(
            queue.frames.len() + usize::from(queue.snapshot.is_some()),
            WRITER_QUEUE
        );
    }
    let (kinds, truncated) = kinds(&writer);
    assert!(truncated);
    assert_eq!(kinds.len(), WRITER_QUEUE);
    assert_eq!(kinds.last(), Some(&"answer_snapshot"));
}

#[test]
fn unknown_members_are_skipped_without_parsing_them() {
    let deep = "[".repeat(100_000) + &"]".repeat(100_000);
    let run = format!(
        r#"{{"type":"run","run_id":"r1","provider":"codex","cwd":"/w","prompt":"Hi","permissions":"prompt_only","deadline_seconds":1,"deep":{deep},"huge":1e1000}}"#
    );
    assert!(matches!(parse_frame(run.as_bytes(), true), Inbound::Run(_)));
    let inventory = format!(
        r#"{{"type":"list_providers","include_usage":false,"deadline_seconds":1,"deep":{deep},"huge":-1e1000}}"#
    );
    assert!(matches!(
        parse_frame(inventory.as_bytes(), true),
        Inbound::Inventory(_)
    ));
    let nested = format!(
        r#"{{"type":"list_providers","include_usage":false,"deadline_seconds":1,"executables":{{"codex":["/bin/codex"],"other":1e1000,"deep":{deep}}}}}"#
    );
    match parse_frame(nested.as_bytes(), true) {
        Inbound::Inventory(inventory) => {
            assert_eq!(inventory.codex, Some(vec!["/bin/codex".to_owned()]));
            assert_eq!(inventory.claude, None);
        }
        other => panic!("expected an inventory, got {other:?}"),
    }
    let cancel = format!(r#"{{"type":"cancel","deep":{deep}}}"#);
    assert!(matches!(
        parse_frame(cancel.as_bytes(), false),
        Inbound::Cancel
    ));
    // A malformed known member still names its run.
    let bad = r#"{"type":"run","run_id":"r1","provider":"codex","cwd":"/w","prompt":"Hi","permissions":"prompt_only","deadline_seconds":1e1000}"#;
    assert!(matches!(
        parse_frame(bad.as_bytes(), true),
        Inbound::InvalidRun { .. }
    ));
    let broken = r#"{"type":"run","run_id":"r1","provider":"codex","deep":[}"#;
    assert!(matches!(
        parse_frame(broken.as_bytes(), true),
        Inbound::Invalid
    ));
}

#[test]
fn overflowing_run_selectors_remain_attributable() {
    for (parameter, message) in [
        (
            "deadline_seconds",
            "The deadline must be a finite number of seconds above zero.",
        ),
        (
            "permissions",
            "Invalid permissions. Expected prompt_only, workspace_read or user_cli.",
        ),
        (
            "session",
            "Invalid session. Expected ephemeral or persistent.",
        ),
        (
            "resume_session_id",
            "Invalid resume_session_id. Expected a lowercase UUID.",
        ),
    ] {
        let mut frame = json!({"type":"run", "run_id":"r1", "provider":"claude", "cwd":"/w",
            "prompt":"Synthetic.", "permissions":"prompt_only", "deadline_seconds":1,
            "output_schema":{}, "reports":{}});
        frame[parameter] = json!("overflow-selector");
        let raw = frame.to_string().replace("\"overflow-selector\"", "1e1000");
        let Inbound::Run(request) = parse_frame(raw.as_bytes(), true) else {
            panic!("a selector decode failure lost attribution: {parameter}");
        };
        let failure = request.selector_failure.unwrap();
        assert_eq!(failure.code, "invalid_request");
        assert_eq!(failure.message, message);
    }
}

#[test]
fn repeated_run_fields_precede_selector_and_mode_validation() {
    for (parameter, value) in [
        ("deadline_seconds", "20"),
        ("permissions", "\"prompt_only\""),
        ("session", "\"persistent\""),
        (
            "resume_session_id",
            "\"00000000-0000-0000-0000-000000000000\"",
        ),
        ("cwd", "\"/w\""),
        ("prompt", "\"Synthetic.\""),
        ("model", "\"synthetic\""),
        ("effort", "\"low\""),
        ("executable", "[\"/absent-synthetic-cli\"]"),
        ("output_schema", "{}"),
        ("reports", "{}"),
    ] {
        for (first, last) in [("1e1000", value), (value, "1e1000"), (value, value)] {
            for features_first in [true, false] {
                let mut frame = json!({"type":"run", "run_id":"r1", "provider":"claude", "cwd":"/w",
                    "prompt":"Synthetic.", "permissions":"prompt_only", "deadline_seconds":20,
                    "output_schema":{}, "reports":{}});
                frame.as_object_mut().unwrap().remove(parameter);
                let text = frame.to_string();
                let body = &text[1..text.len() - 1];
                let duplicate = format!("\"{parameter}\":{first},\"{parameter}\":{last}");
                let raw = if features_first {
                    format!("{{{body},{duplicate}}}")
                } else {
                    format!("{{{duplicate},{body}}}")
                };
                assert!(
                    matches!(
                        parse_frame(raw.as_bytes(), true),
                        Inbound::InvalidRun { scoped: true, .. }
                    ),
                    "{raw}"
                );
            }
        }
    }
    for duplicate in [
        r#""deadline_seconds":1e1000,"deadl\u0069ne_seconds":20"#,
        r#""deadline_seconds":1e1000,"deadline_seconds":20,"deadline_seconds":30"#,
        r#""deadline_seconds":0,"deadline_seconds":20"#,
    ] {
        let raw = format!(
            r#"{{"type":"run","run_id":"r1","provider":"claude","cwd":"/w","prompt":"Synthetic.",{duplicate},"permissions":"prompt_only","output_schema":{{}},"reports":{{}}}}"#
        );
        let Inbound::InvalidRun {
            scoped,
            run_id,
            provider,
        } = parse_frame(raw.as_bytes(), true)
        else {
            panic!("a duplicate field escaped frame validation");
        };
        assert!(scoped);
        let failure = Failure::invalid_frame();
        assert_eq!(failure.code, "invalid_request");
        assert_eq!(failure.message, "The SDK sent an invalid protocol frame.");
        assert_eq!(
            failed_result(&run_id, provider, &failure).error.unwrap()["message"],
            failure.message
        );
    }
}

#[test]
fn frames_are_validated() {
    let run = br#"{"type":"run","run_id":"r1","provider":"codex","cwd":"/w","prompt":"Hi","permissions":"prompt_only","deadline_seconds":1,"extra":true}"#;
    assert!(matches!(parse_frame(run, true), Inbound::Run(_)));
    assert!(matches!(parse_frame(run, false), Inbound::Invalid));
    let bad = br#"{"type":"run","run_id":"r1","provider":"codex","cwd":"/w","prompt":"Hi","permissions":"prompt_only","deadline_seconds":0}"#;
    assert!(matches!(parse_frame(bad, true), Inbound::InvalidRun { .. }));
    let anonymous = br#"{"type":"run","provider":"codex"}"#;
    assert!(matches!(parse_frame(anonymous, true), Inbound::Invalid));
    assert!(matches!(
        parse_frame(br#"{"type":"list_providers"}"#, true),
        Inbound::InvalidInventory
    ));
    assert!(matches!(
        parse_frame(br#"{"type":"cancel"}"#, true),
        Inbound::Invalid
    ));
    assert!(matches!(
        parse_frame(br#"{"type":"cancel"}"#, false),
        Inbound::Cancel
    ));
    assert!(matches!(parse_frame(b"[1]", true), Inbound::Invalid));
    assert!(matches!(parse_frame(b"\xff", true), Inbound::Invalid));
}

#[test]
fn unterminated_and_oversized_lines_are_errors() {
    let mut input = io::Cursor::new(b"{}\n{}".to_vec());
    assert_eq!(read_line(&mut input), Ok(Some(b"{}\n".to_vec())));
    assert_eq!(read_line(&mut input), Err(()));
    let mut big = io::Cursor::new(vec![b' '; MAX_SDK_FRAME + 1]);
    assert_eq!(read_line(&mut big), Err(()));
    let mut empty = io::Cursor::new(Vec::new());
    assert_eq!(read_line(&mut empty), Ok(None));
}

#[test]
fn outbound_frame_cap_counts_the_newline_before_writing() {
    let mut sink = Vec::new();
    let mut text = "x".repeat(MAX_CORE_FRAME - 3);
    write_line(&mut sink, &text).unwrap();
    assert_eq!(sink.len(), MAX_CORE_FRAME);
    assert_eq!(sink.last(), Some(&b'\n'));
    sink.clear();
    text.push('x');
    assert!(write_line(&mut sink, &text).is_err());
    assert!(sink.is_empty());
}

#[test]
fn a_newer_context_reading_replaces_the_unwritten_one() {
    let writer = Writer::new();
    writer.session_event(json!({"kind":"context","data":1}), SessionCapacity::Context);
    writer.session_event(json!({"kind":"context","data":2}), SessionCapacity::Context);
    let mut queue = writer.shared.0.lock().unwrap();
    let readings: Vec<_> = std::iter::from_fn(|| queue.next())
        .filter_map(|pending| match pending {
            Pending::Session(frame, _) => Some(frame["data"].clone()),
            _ => None,
        })
        .collect();
    assert_eq!(readings, [json!(2)]);
}

#[test]
fn an_identity_after_a_reset_removes_the_waiting_context_reading() {
    let writer = Writer::new();
    writer.session_event(json!({"kind":"context"}), SessionCapacity::Context);
    writer.session_event(json!({"kind":"session"}), SessionCapacity::Identity);
    let mut queue = writer.shared.0.lock().unwrap();
    let kinds: Vec<_> = std::iter::from_fn(|| queue.next())
        .filter_map(|pending| match pending {
            Pending::Session(frame, _) => Some(frame["kind"].clone()),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, [json!("session")]);
}

#[test]
fn identity_reports_of_two_resets_are_never_merged() {
    let writer = Writer::new();
    for (id, capacity) in [
        ("first", SessionCapacity::Identity),
        ("second", SessionCapacity::Identity),
        ("status", SessionCapacity::Report),
        ("latest", SessionCapacity::Report),
    ] {
        writer.session_event(json!({"kind":"session", "data":{"native_session_id":id}}), capacity);
    }
    let mut queue = writer.shared.0.lock().unwrap();
    let ids: Vec<_> = std::iter::from_fn(|| queue.next())
        .filter_map(|pending| match pending {
            Pending::Session(frame, _) => Some(frame["data"]["native_session_id"].clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, [json!("first"), json!("second"), json!("latest")]);
}

#[test]
fn compact_takes_no_other_member() {
    let command = |members: &str| {
        let frame = format!(r#"{{"type":"compact","command_id":"c"{members}}}"#);
        let Inbound::Command(id, fields) = parse_session_frame(&frame) else {
            panic!("no command: {frame}");
        };
        assert_eq!(id, "c");
        fields
    };
    assert_eq!(command("")["type"], "compact");
    assert!(command(r#","text":"focus on the tests""#).is_empty());
}
