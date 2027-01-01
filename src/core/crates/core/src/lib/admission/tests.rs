use super::*;
use crate::wire::protocol::{parse_frame, read_frames};
use std::io::Cursor;
use tokio::sync::{mpsc, watch};

/// One request of every kind that can start a process.
const REQUESTS: [&str; 8] = [
    r#"{"type":"run","run_id":"r","provider":"claude","cwd":"/w","prompt":"Hi","permissions":"prompt_only","deadline_seconds":1.0}"#,
    r#"{"type":"open_session","session_ref":"s","provider":"claude","cwd":"/w"}"#,
    r#"{"type":"auth","auth_id":"a","provider":"claude","action":"status","deadline_seconds":1.0}"#,
    r#"{"type":"auth","auth_id":"a","provider":"claude","action":"sign_in","method":"browser","deadline_seconds":1.0}"#,
    r#"{"type":"workspace_trust","operation_id":"o","provider":"claude","folder":"/w","action":"inspect","deadline_seconds":1.0,"maintenance_window":false}"#,
    r#"{"type":"install_cli","operation_id":"o","provider":"claude","deadline_seconds":1.0}"#,
    r#"{"type":"cli_update","operation_id":"o","provider":"claude","action":"check","deadline_seconds":1.0}"#,
    r#"{"type":"cli_update","operation_id":"o","provider":"claude","action":"update","deadline_seconds":1.0}"#,
];
const WISHED: Asked = Asked {
    local_only: true,
    require: false,
};

fn parsed(line: &str) -> Inbound {
    let frame = parse_frame(line.as_bytes(), true);
    assert!(!matches!(frame, Inbound::Invalid | Inbound::InvalidRun { .. }), "{line}");
    frame
}

#[test]
fn a_wish_refuses_what_the_table_does_not_offer_in_its_own_shape() {
    // The run, status, update check and update of both providers; all of it is
    // refused on Windows.
    for (index, line) in REQUESTS.iter().enumerate() {
        for provider in ["claude", "codex"] {
            let line = line.replace("claude", provider);
            let offered = cfg!(unix) && [0, 2, 6, 7].contains(&index);
            let writer = Writer::new();
            let admitted = admit(&parsed(&line), WISHED, &writer);
            assert_eq!(admitted.is_some(), offered, "{line}");
            if !offered {
                let finished = writer.take_finished_for_test().expect(&line).to_string();
                assert!(finished.contains("local_only_refused"), "{finished}");
            }
        }
    }
}

#[test]
fn an_update_without_one_known_action_is_admitted_as_nothing() {
    let update = REQUESTS[7].replace("claude", "codex");
    for action in ["", r#""action":"remove","#, r#""action":7,"#, r#""action":"check","action":"update","#] {
        let line = update.replace(r#""action":"update","#, action);
        let frame = parse_frame(line.as_bytes(), true);
        let writer = Writer::new();
        // The core reads no request from it, so it names no action to run.
        assert!(matches!(frame, Inbound::CliUpdate(_, None) | Inbound::Invalid), "{line}");
        assert!(operation(&frame).is_none(), "{line}");
        assert!(writer.take_finished_for_test().is_none(), "{line}");
    }
}

#[test]
fn without_a_wish_every_operation_passes() {
    for line in REQUESTS {
        let writer = Writer::new();
        assert_eq!(admit(&parsed(line), Asked::default(), &writer), Some(LocalOnly::Off), "{line}");
        assert!(writer.take_finished_for_test().is_none(), "{line}");
    }
}

#[test]
fn a_required_policy_that_is_missing_refuses() {
    let asked = Asked {
        local_only: false,
        require: true,
    };
    let writer = Writer::new();
    assert!(admit(&parsed(REQUESTS[0]), asked, &writer).is_none());
    let finished = writer.take_finished_for_test().unwrap().to_string();
    assert!(finished.contains("local_only_required"), "{finished}");
}

/// What the dispatcher receives for the frames on stdin.
fn received(input: &str) -> Vec<Inbound> {
    let (sender, mut frames) = mpsc::channel(8);
    let (close, _closed) = watch::channel(None);
    let (stop, _stopped) = crate::system::process::stop_channel();
    read_frames(&mut Cursor::new(input.as_bytes()), sender, close, stop, Writer::new());
    std::iter::from_fn(|| frames.try_recv().ok()).collect()
}

#[test]
fn the_reader_sends_wishes_ahead_of_their_request() {
    let wished = REQUESTS[0].replace("{", r#"{"local_only":true,"#);
    let frames = received(&format!("{wished}\n"));
    assert!(matches!(&frames[..], [Inbound::LocalOnly(asked), Inbound::Run(_), ..] if *asked == WISHED));
    let plain = received(&format!("{}\n", REQUESTS[0]));
    assert!(matches!(&plain[..], [Inbound::Run(_), ..]));
}

#[test]
fn a_repeated_or_wrong_wish_is_an_invalid_frame() {
    for wishes in [r#""local_only":true,"local_only":false,"#, r#""require_local_only":"true","#] {
        let line = REQUESTS[0].replace('{', &format!("{{{wishes}"));
        let frames = received(&format!("{line}\n"));
        assert!(matches!(&frames[..], [Inbound::Invalid]), "{line}");
    }
}
