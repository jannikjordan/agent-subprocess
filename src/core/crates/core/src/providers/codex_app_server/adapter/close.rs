//! How a configured run closes and what it still checks then.

use super::*;

/// Configured runs settle within the one-turn close budget, so the exit and
/// settlement verdict lands before the session's own drain deadline.
pub(super) fn one_turn_close(events: &ProviderEvents, diagnostic: Option<&process::CloseDiagnostic>) -> Instant {
    if let Some(trace) = diagnostic {
        trace.record("close_started", None);
    }
    close_deadline(Instant::now(), events.graceful_close_deadline(), diagnostic.is_some())
}

fn close_deadline(now: Instant, graceful: Option<Instant>, diagnostic: bool) -> Instant {
    if diagnostic {
        let budget = now + process::CODEX_CLOSE_OBSERVATION;
        return graceful.map_or(budget, |until| until.min(budget));
    }
    let Some(until) = graceful else {
        return now + process::ONE_TURN_CLOSE;
    };
    // A late worker still needs time to clean up and publish its verdict.
    (now + process::CODEX_ONE_TURN_CLOSE).min(until - CLOSE_GRACE / 2)
}

#[cfg(test)]
#[test]
fn configured_codex_close_deadline_reserves_verdict_time() {
    let now = Instant::now();
    let until = now + process::CODEX_ONE_TURN_CLOSE + CLOSE_GRACE;
    assert_eq!(close_deadline(now, Some(until), false), now + process::CODEX_ONE_TURN_CLOSE);
    assert_eq!(close_deadline(now + CLOSE_GRACE, Some(until), false), until - CLOSE_GRACE / 2);
    assert_eq!(close_deadline(now, None, false), now + process::ONE_TURN_CLOSE);
    assert_eq!(close_deadline(now, Some(until), true), until);
    assert_eq!(close_deadline(now, None, true), now + process::CODEX_CLOSE_OBSERVATION);
}

/// The connection checks a configured drain still applies after stdin closed.
pub(super) struct Late<'a> {
    pub(super) thread: &'a str,
    pub(super) settings: &'a ThreadSettings,
    pub(super) plan: Option<&'a str>,
}

/// Read stdout after a configured run closed stdin, through EOF before the close
/// deadline. Account and settings reports keep their live checks; other reports
/// must agree with the ended turn; a request can no longer be refused.
/// Return true on EOF and false after reporting close budget expiry.
pub(super) async fn drain(
    reader: &mut rpc::Reader<BufReader<ChildOutput>>,
    late: Late<'_>,
    mut ended: Option<&mut Turn>,
    events: &ProviderEvents,
    until: Instant,
) -> Result<bool> {
    loop {
        let Ok(frame) = timeout_at(until, reader.next()).await else {
            // Unvalidated output, even an unfinished frame, cannot end in success.
            events.send(ProviderEvent::RunCloseFailed(Failure::protocol(
                "Codex App Server output did not end within the close budget.",
            ))).await?;
            return Ok(false);
        };
        let message =
            frame.map_err(|error| exchange_failure("drain", ExchangeError::Read(error)))?;
        let Some(message) = message else {
            return Ok(true);
        };
        if let Some(plan) = late.plan {
            account_drift(plan, &message)?;
        }
        match message {
            Message::Request { .. } => {
                return Err(
                    Failure::protocol("Codex sent a request after its input closed.").into(),
                );
            }
            Message::Notification {
                method,
                params: Some(params),
            } if params["threadId"] == late.thread => {
                if method == SETTINGS_UPDATED {
                    late.settings
                        .attest_update(&params["threadSettings"])
                        .map_err(AttestationRefusal::failure)?;
                } else if let Some(turn) = ended.as_deref_mut() {
                    turn.ended_notification(&method, &params, events).await?;
                }
            }
            _ => {}
        }
    }
}
