//! The stdin reader thread and its bounded lines.

use super::frames::{Inbound, SignInCode, parse_frame, parse_operation_frame, wishes};
use super::protocol::MAX_SDK_FRAME;
use super::writer::Writer;
use crate::base::failure::Failure;
use crate::system::policy::Asked;
use crate::system::process::{StopHandle, StopReason};
use serde_json::{Value, json};
use std::io::{self, BufRead, Read};
use tokio::sync::{mpsc, watch};

/// Read one newline-terminated frame of at most [`MAX_SDK_FRAME`] bytes.
/// Returns `Ok(None)` at a clean EOF and an error for an oversized or
/// unterminated frame.
pub fn read_line(input: &mut impl BufRead) -> Result<Option<Vec<u8>>, ()> {
    let mut line = Vec::new();
    let read = input
        .take(MAX_SDK_FRAME as u64)
        .read_until(b'\n', &mut line)
        .map_err(|_| ())?;
    if read == 0 {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') {
        return Err(());
    }
    Ok(Some(line))
}

/// Read SDK frames on a dedicated thread and forward them in order.
///
/// After the first invalid frame or EOF the reader stops: later bytes have
/// no effect on the operation.
pub fn spawn_reader(
    sender: mpsc::Sender<Inbound>,
    close: watch::Sender<Option<String>>,
    stop: StopHandle,
    writer: Writer,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let mut input = stdin.lock();
            read_frames(&mut input, sender, close, stop, writer);
        })
        .map(drop)
}

/// The next frame, read the way the kind of operation reads them.
fn next_frame(
    input: &mut impl BufRead,
    session: bool,
    auth: Option<bool>,
    first: bool,
    stop: &StopHandle,
) -> Inbound {
    match read_line(input) {
        Ok(Some(line)) if session => parse_operation_frame(&line, false, true),
        Ok(Some(line)) if let Some(codes) = auth => auth_frame(&line, codes, stop),
        Ok(Some(line)) => parse_frame(&line, first),
        Ok(None) => Inbound::Eof,
        Err(()) => Inbound::Invalid,
    }
}

/// What may follow a sign-in request: a cancel, and where the sign-in `reads_codes`
/// a code for its prompt.
fn auth_frame(line: &[u8], reads_codes: bool, stop: &StopHandle) -> Inbound {
    let mut frame = std::str::from_utf8(line)
        .ok()
        .and_then(|text| crate::providers::parse_object(text, &crate::providers::Shape::Unique))
        .unwrap_or_default();
    match (frame.get("type").and_then(Value::as_str), frame.len()) {
        (Some("cancel"), 1) => {
            stop.request(StopReason::Cancel);
            return Inbound::Cancel;
        }
        (Some("auth_code"), 2) if reads_codes => {
            if let Some(Value::String(code)) = frame.remove("code") {
                return Inbound::AuthCode(SignInCode::read(&code));
            }
        }
        _ => {}
    }
    stop.request(StopReason::Invalid);
    Inbound::Invalid
}

/// A request frame that may start an operation, with its "local only" wishes.
fn opening_frame(input: &mut impl BufRead) -> (Inbound, Asked) {
    match read_line(input) {
        Ok(Some(line)) => match wishes(&line) {
            Ok(asked) => (parse_frame(&line, true), asked),
            Err(()) => (Inbound::Invalid, Asked::default()),
        },
        Ok(None) => (Inbound::Eof, Asked::default()),
        Err(()) => (Inbound::Invalid, Asked::default()),
    }
}

/// Send the wishes ahead of their request. A request without wishes passes
/// alone, as it always did. End of input once nobody reads the frames.
fn announce(sender: &mpsc::Sender<Inbound>, frame: Inbound, asked: Asked) -> Inbound {
    if asked != Asked::default() && sender.blocking_send(Inbound::LocalOnly(asked)).is_err() {
        return Inbound::Eof;
    }
    frame
}

/// The first request, and before it the `check` that may precede it: after
/// one only the end of input or the run it asked about is in order. End of
/// input once nobody reads the frames.
fn first_request(input: &mut impl BufRead, sender: &mpsc::Sender<Inbound>) -> Inbound {
    let (frame, asked) = opening_frame(input);
    let Inbound::Check(check) = &frame else {
        return announce(sender, frame, asked);
    };
    let question = check.asked();
    let frame = announce(sender, frame, asked);
    if sender.blocking_send(frame).is_err() {
        return Inbound::Eof;
    }
    let (next, asked) = opening_frame(input);
    if question.allows(&next) {
        announce(sender, next, asked)
    } else {
        Inbound::Invalid
    }
}

/// Apply the event window the first frame asks for, before any output.
fn select_event_window(frame: &mut Inbound, writer: &Writer) {
    let selection = match &*frame {
        Inbound::OpenSession(id, Some(request)) => {
            Some((&id.run_id, request.get("event_window")))
        }
        Inbound::Run(request) if request.permissions == "user_cli" => {
            Some((&request.run_id, request.event_window.as_ref()))
        }
        _ => None,
    };
    if let Some((id, Some(window))) = selection {
        let request = json!({"event_window":window});
        if writer
            .configure_event_window(id, request.as_object().unwrap())
            .is_err()
            && let Inbound::Run(request) = frame
        {
            request.selector_failure = Some(Box::new(Failure::invalid_frame()));
        }
    }
}

/// Shared bounded parser for stdin and pipe-based transport tests.
pub(crate) fn read_frames(
    input: &mut impl BufRead,
    sender: mpsc::Sender<Inbound>,
    close: watch::Sender<Option<String>>,
    stop: StopHandle,
    writer: Writer,
) {
    let mut first = true;
    let mut session = false;
    let mut configured = false;
    // Set by a sign-in request: whether that sign-in reads codes.
    let mut auth = None;
    let mut trust = false;
    let mut overflow = false;
    let mut pending = Some(first_request(input, &sender));
    loop {
        let mut frame = pending.take().unwrap_or_else(|| next_frame(input, session, auth, first, &stop));
        if first {
            select_event_window(&mut frame, &writer);
        }
        if trust {
            stop.request(match frame {
                Inbound::Cancel | Inbound::Eof => StopReason::Cancel,
                _ => StopReason::Invalid,
            });
            return;
        }
        if session {
            if let Inbound::EventCredit(id, through) = &frame {
                if writer.acknowledge(id, *through).is_err() {
                    stop.request(StopReason::Invalid);
                    return;
                }
                continue;
            }
            if configured
                && matches!(&frame, Inbound::Command(_, command) if command.get("type").and_then(Value::as_str) != Some("approval_reply"))
            {
                stop.request(StopReason::Invalid);
                return;
            }
            let reason = match frame {
                Inbound::Cancel => Some(StopReason::Cancel),
                Inbound::Eof => Some(StopReason::Eof),
                Inbound::Invalid => Some(StopReason::Invalid),
                _ => None,
            };
            if let Some(reason) = reason {
                stop.request(reason);
                return;
            }
            if let Inbound::Command(id, command) = &frame
                && command.get("type").and_then(Value::as_str) == Some("close")
                && close.send_if_modified(|first| {
                    if first.is_some() {
                        return false;
                    }
                    *first = Some(id.clone());
                    true
                })
            {
                continue;
            }
            // This is the sole producer. The final slot is reserved
            // for the overflow marker, so neither write can block.
            if !overflow {
                overflow = sender.capacity() == 1;
                let queued = if overflow {
                    Inbound::SessionOverflow
                } else {
                    frame
                };
                if sender.try_send(queued).is_err() {
                    return;
                }
            }
            continue;
        }
        trust = matches!(
            frame,
            Inbound::WorkspaceTrust(..) | Inbound::InstallCli(..) | Inbound::CliUpdate(..) | Inbound::SelfTest(..) | Inbound::ChatChange(..)
        );
        first = false;
        if let Inbound::Auth(id, request) = &frame {
            auth = Some(request.as_ref().is_some_and(|request| request.reads_codes(id)));
        }
        configured = matches!(&frame, Inbound::Run(request) if request.permissions == "user_cli");
        session |= matches!(frame, Inbound::OpenSession(..)) || configured;
        let last = matches!(
            frame,
            Inbound::Eof
                | Inbound::Invalid
                | Inbound::InvalidRun { .. }
                | Inbound::InvalidInventory
        );
        if sender.blocking_send(frame).is_err() || last {
            return;
        }
    }
}

#[cfg(test)]
mod auth_frame_tests {
    use super::*;

    #[test]
    fn only_a_sign_in_with_a_prompt_reads_a_code() {
        let line = br#"{"type":"auth_code","code":"synthetic-code"}"#;
        let (handle, _stop) = crate::system::process::stop_channel();
        assert!(matches!(auth_frame(line, true, &handle), Inbound::AuthCode(Some(_))));
        assert!(matches!(auth_frame(line, false, &handle), Inbound::Invalid));
    }
}
