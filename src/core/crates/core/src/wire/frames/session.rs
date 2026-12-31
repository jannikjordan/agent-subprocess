//! `open_session` and the commands of an open session.

use super::{Inbound, REMOVED_ATTESTATION, WINDOW};
use crate::session::approval::POLICY_DECISION;
use crate::wire::fields::is_wire_id;
use crate::wire::members::{Field, Members, Projection, consent, payload, plain, raw_payload};
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) const SESSION_IDENTITY: &[Field] = &[plain("session_ref"), plain("provider")];

pub(in crate::wire) const OPEN_SESSION: &[Field] = &[
    Field {
        name: "event_window",
        projection: Projection::StrictObject(WINDOW),
    },
    plain("cwd"),
    plain("permissions"),
    consent("workspace_trusted"),
    consent("approval_mode"),
    consent("acknowledge_unrestricted"),
    plain("model"),
    plain("model_literal"),
    plain("effort"),
    consent("session"),
    plain("resume_session_id"),
    plain("title"),
    plain("startup_timeout_seconds"),
    plain("turn_deadline_seconds"),
    plain("idle_close_seconds"),
    plain("context_window"),
    plain("approval_timeout_seconds"),
    consent("approval_policy"),
    consent(POLICY_DECISION),
    consent("agent_approvals"),
    consent("provider_turns"),
    consent("context_events"),
    consent(crate::rules::sub_agents::FEATURE),
    payload("native_tools"),
    raw_payload("app_tools"),
    consent("system_prompt"),
    payload("auth"),
    payload(REMOVED_ATTESTATION),
    plain("executable"),
    plain("env_passthrough"),
    consent("trust_workspace"),
];
const TYPE_HEADER: &[Field] = &[payload("type")];
const COMMAND_ID: Field = payload("command_id");
const SEND: &[Field] = &[COMMAND_ID, payload("text")];
const SET_MODE: &[Field] = &[
    COMMAND_ID,
    payload("approval_mode"),
    payload("acknowledge_unrestricted"),
];
const SET_TITLE: &[Field] = &[COMMAND_ID, payload("title")];
const APPROVAL_REPLY: &[Field] = &[
    COMMAND_ID,
    payload("request_id"),
    Field {
        name: "review_id",
        projection: Projection::Presence,
    },
    payload("decision"),
    payload("message"),
    payload("answers"),
    payload("next_mode"),
];

/// Whether the object holds more than the type and the command ID.
fn has_other_members(text: &str) -> bool {
    serde_json::from_str::<BTreeMap<String, IgnoredAny>>(text)
        .is_ok_and(|members| members.keys().any(|name| name != "type" && name != "command_id"))
}

pub(in crate::wire) fn parse_session_frame(text: &str) -> Inbound {
    // The frame type decides which fields can affect the operation.
    let mut repeated = false;
    let header = Members {
        fields: TYPE_HEADER,
        repeated: Some(&mut repeated),
        presence_only: false,
    };
    let Some(header) = header.read(text) else {
        return Inbound::Invalid;
    };
    let kind = header
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if kind == "event_credit" {
        const FIELDS: &[Field] = &[plain("type"), plain("session_ref"), plain("through")];
        let mut repeated = false;
        return (Members {
            fields: FIELDS,
            repeated: Some(&mut repeated),
            presence_only: false,
        })
        .read(text)
        .filter(|_| !repeated)
        .and_then(|frame| {
            let id = frame.get("session_ref")?.as_str()?;
            let through = frame.get("through")?.as_u64()?;
            (is_wire_id(id) && through > 0).then(|| Inbound::EventCredit(id.to_owned(), through))
        })
        .unwrap_or(Inbound::Invalid);
    }
    let fields = match kind {
        "cancel" if !repeated => return Inbound::Cancel,
        "send" => SEND,
        "set_mode" => SET_MODE,
        "set_title" => SET_TITLE,
        "approval_reply" => APPROVAL_REPLY,
        "compact" | "interrupt" | "close" => &[COMMAND_ID],
        _ => return Inbound::Invalid,
    };
    let command = Members {
        fields,
        repeated: Some(&mut repeated),
        presence_only: false,
    };
    let Some(mut frame) = command.read(text) else {
        return Inbound::Invalid;
    };
    let Some(Value::String(id)) = frame.remove("command_id") else {
        return Inbound::Invalid;
    };
    if !is_wire_id(&id) {
        return Inbound::Invalid;
    }
    // `compact` takes no argument: a text beside it must not reach the CLI unnoticed.
    if repeated || kind == "compact" && has_other_members(text) {
        frame.clear();
    } else {
        frame.insert("type".to_owned(), json!(kind));
    }
    Inbound::Command(id, frame)
}
