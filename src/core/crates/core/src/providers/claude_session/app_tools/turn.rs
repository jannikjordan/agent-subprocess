//! The state of a one-shot turn and the checks of what Claude reports.

use super::*;
use super::calls::stream_continuation;
use tokio::sync::oneshot;

pub(super) struct Turn<'a> {
    pub(super) request: &'a RunFrame,
    pub(super) writer: &'a Writer,
    pub(super) decoder: &'a mut Decoder,
    pub(super) account: &'a mut Evidence,
    pub(super) stop: &'a Stop,
    pub(super) deadline: Instant,
    pub(super) startup: Instant,
    pub(super) store: Store,
    pub(super) guard: Guard<'a>,
    pub(super) replies: server::Replies,
}

#[derive(Default)]
pub(super) struct Control {
    next_id: u64,
    /// Answers once the outstanding request is written completely.
    pub(super) written: Option<oneshot::Receiver<()>>,
    pub(super) outstanding: Option<(String, &'static str, Instant)>,
}

impl Control {
    pub(super) fn request(&mut self, subtype: &'static str, deadline: Instant) -> Value {
        self.next_id += 1;
        let id = format!("app-tools-{}", self.next_id);
        let frame = codec::control(&id, subtype);
        self.outstanding = Some((id, subtype, deadline));
        self.written = None;
        frame
    }

    /// Whether Claude has the whole outstanding request.
    pub(super) fn delivered(&mut self) -> bool {
        self.written.take().is_some_and(|mut written| written.try_recv().is_ok())
    }

    pub(super) fn overdue(&self) -> bool {
        matches!(&self.outstanding, Some((_, _, by)) if Instant::now() >= *by)
    }

    pub(super) fn reply<'a>(&mut self, frame: &'a Value) -> Result<(&'static str, &'a Value)> {
        let Some((id, subtype, _)) = self.outstanding.take() else {
            return Err(Failure::protocol("Claude sent an unsolicited control reply.").into());
        };
        let response = &frame["response"];
        if response["request_id"] != id {
            return Err(Failure::protocol("Claude sent an uncorrelated control reply.").into());
        }
        if response["subtype"] != "success" {
            let code = response["error_code"]
                .as_str()
                .or_else(|| response["error"]["code"].as_str());
            if let Some(reason) = match code {
                Some("managed_mcp_conflict") => Some("managed_mcp_conflict"),
                Some("mcp_sideload_disabled") => Some("mcp_sideload_disabled"),
                Some("mcp_server_filtered") => Some("mcp_server_filtered"),
                _ => None,
            } {
                return Err(policy_failure(
                    reason,
                    "Claude reported a policy conflict with the app MCP launch.",
                )
                .into());
            }
            return Err(Failure::unsupported(
                "Claude rejected the app_tools startup or inventory control request.",
            )
            .into());
        }
        let body = &response["response"];
        if !body.is_object() {
            return Err(
                Failure::protocol("Claude sent a malformed app_tools control reply.").into(),
            );
        }
        Ok((subtype, body))
    }
}

pub(super) fn count_informational(kind: &str, ignored: &mut u32) -> Result<()> {
    // A long healthy run sends any number of heartbeats.
    *ignored += u32::from(kind != "keep_alive");
    if *ignored > max_ignored() {
        return Err(Failure::protocol("Claude sent too many informational app_tools records.").into());
    }
    Ok(())
}

/// The status check admitted a subscription, and a checked `system/init` shows
/// that this process uses it.
pub(super) fn observe_account(account: &mut Evidence, frame: &Value, step: Option<&Step>) {
    if contradicts_account(frame) {
        account.revoke();
    } else if matches!(step, Some(Step::Opened(_))) {
        account.confirm(None);
    }
}

/// Whether Claude reports an API key or rejects the sign-in, in any phase.
pub(super) fn contradicts_account(frame: &Value) -> bool {
    let failure = match frame["type"].as_str() {
        Some("system") => return frame["subtype"] == "init" && frame["apiKeySource"] != "none",
        Some("assistant") => configured::assistant_error(&frame["error"]),
        Some("result") if frame["is_error"] == true => result_failure(frame),
        _ => None,
    };
    failure.is_some_and(|failure| crate::account::auth::invalidates_source(failure.code))
}

/// Whether a record takes part in the turn or controls it. Claude adds other
/// records at any time and in any phase. They only inform a user interface.
pub(super) fn carries_turn(kind: &str, frame: &Value) -> bool {
    match kind {
        "assistant" | "user" | "stream_event" | "result" | "tool_progress" | "tool_use_summary" => {
            true
        }
        // A background task is tool activity.
        "system" => frame["subtype"]
            .as_str()
            .is_some_and(|subtype| subtype == "init" || subtype.starts_with("task_")),
        _ => kind.starts_with("control_"),
    }
}

/// Whether a record after the result shows that Claude still works. Answers to
/// the core's requests and the other traffic of the app servers do not.
pub(super) fn continues(frame: &Value) -> bool {
    match frame["type"].as_str() {
        Some("control_response") => false,
        Some("control_request") => {
            frame["request"]["subtype"] != "mcp_message"
                || frame["request"]["message"]["method"] == "tools/call"
        }
        Some(kind) => !is_stream_ping(kind, frame) && carries_turn(kind, frame),
        None => false,
    }
}

/// Stream pings and extensions, which take part in nothing.
pub(super) fn is_stream_ping(kind: &str, frame: &Value) -> bool {
    kind == "stream_event"
        && frame["event"]["type"]
            .as_str()
            .is_some_and(|kind| kind != "message_start" && !stream_continuation(kind))
}

pub(super) fn check_mode(frame: &Value) -> Result<()> {
    if frame
        .get("permissionMode")
        .is_some_and(|mode| mode != "dontAsk")
    {
        return Err(mismatch("Claude reported a different app_tools permission mode.").into());
    }
    Ok(())
}

/// The CLI names a control-channel server's origin `sdk` or `dynamic`, or omits it.
fn relayed_origin(origin: Option<&str>) -> bool {
    matches!(origin, None | Some("sdk" | "dynamic"))
}

pub(super) fn check_provenance(server: &Value, name: &str) -> Result<()> {
    let differs =
        |value: Option<&Value>, expected: &str| value.is_some_and(|value| value != expected);
    let launch = server.get("config");
    if differs(server.get("transport"), "sdk")
        || server
            .get("scope")
            .is_some_and(|scope| scope.is_null() || !relayed_origin(scope.as_str()))
        || launch.is_some_and(|launch| {
            !launch.is_object()
                || differs(launch.get("type"), "sdk")
                || differs(launch.get("name"), name)
        })
    {
        return Err(mismatch("Claude reported different app MCP launch metadata.").into());
    }
    Ok(())
}

/// "Local calls only" needs what today's CLI reports for a server over the
/// control channel, not only the absence of a contradiction.
pub(super) fn complete_provenance(server: &Value) -> bool {
    let named = |name: &str| server[name].as_str().is_some_and(|value| !value.is_empty());
    named("transport") && named("scope") && named("source")
}

pub(super) fn status_matches(inventory: &ToolInventory, config: &Config, active: bool) -> Result<bool> {
    let mut seen = HashSet::new();
    let mut connected = true;
    for server in &inventory.mcp_servers {
        let expected = config.servers.iter().find(|(name, _)| *name == server.name);
        let Some((_, expected)) = expected
            .filter(|_| seen.insert(&server.name) && relayed_origin(server.source.as_deref()))
        else {
            return Err(
                mismatch("Claude reported an unexpected app MCP server provenance.").into(),
            );
        };
        match server.status.as_str() {
            "pending" if !active => {
                connected = false;
                continue;
            }
            "failed" | "disconnected" | "needs-auth" | "pending" => {
                return Err(server_error(active).into());
            }
            "connected" => {}
            _ => {
                return Err(
                    Failure::protocol("Claude reported an unknown MCP server status.").into(),
                );
            }
        }
        let tools = server.tools.as_deref().ok_or_else(|| {
            Failure::protocol("Claude did not report the connected app MCP tools.")
        })?;
        if !same_names(tools, &expected.allowed_tools) {
            return Err(mismatch(
                "Claude reported app MCP tools outside the exact requested inventory.",
            )
            .into());
        }
    }
    if seen.len() != config.servers.len() {
        if active {
            return Err(mismatch("Claude did not report the requested app MCP servers.").into());
        }
        return Ok(false);
    }
    Ok(connected)
}
