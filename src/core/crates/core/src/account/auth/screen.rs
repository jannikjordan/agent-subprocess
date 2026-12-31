//! The managed requirements of Codex, asked before an account call of "local
//! calls only" in the App Server that performs it. A run asks in its own
//! process, before it opens its thread.

use super::probe::ControlProbe;
use super::*;
use crate::providers::codex_app_server::proof::no_requirements;
use crate::providers::codex_app_server::rpc::{Message, RequestId};
use crate::providers::unknown_required_switch;
use crate::system::policy::LocalOnly;

pub(crate) const FUNCTION: &str = "This Codex account call";
const REQUEST: &str = "local-only-requirements";

enum Stage {
    Initializing,
    /// The requests of the probe wait for the answer about the requirements.
    Asked(Vec<u8>),
    Passed,
}

/// A probe of the App Server whose first requests wait until Codex has
/// reported that it has no managed requirements.
pub(super) struct Screened<'a> {
    probe: &'a mut dyn ControlProbe,
    local_only: LocalOnly,
    stage: Stage,
    bytes: usize,
}

/// `probe`, behind the question about the requirements where the mode is on.
pub(super) fn screened(probe: &mut dyn ControlProbe, local_only: LocalOnly) -> Screened<'_> {
    let stage = if local_only == LocalOnly::Off { Stage::Passed } else { Stage::Initializing };
    Screened { probe, local_only, stage, bytes: 0 }
}

/// A CLI that gives no report is not used either, but told as what it is: a
/// CLI this library cannot work with.
fn unproven() -> Failure {
    Failure::unsupported("Codex did not report its managed requirements.")
}

impl Screened<'_> {
    /// Hold back what the probe sends after the handshake and ask first.
    fn ask(&mut self, reply: Reply) -> std::result::Result<Reply, Failure> {
        let Reply::Send(mut requests) = reply else {
            return Ok(reply);
        };
        let handshake = rpc(&[initialized_notification()]);
        if !requests.starts_with(&handshake) {
            return Err(unproven());
        }
        self.stage = Stage::Asked(requests.split_off(handshake.len()));
        let question = json!({"id":REQUEST, "method":"configRequirements/read"});
        Ok(Reply::Send(rpc(&[initialized_notification(), question])))
    }

    /// The answer about the requirements, which releases the held requests.
    fn answer(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        self.bytes += record.len();
        if self.bytes > MAX_STATUS_BYTES {
            return Err(unproven());
        }
        match Message::decode(record).ok_or_else(unproven)? {
            Message::Notification { .. } => self.probe.handle(record),
            Message::Response { id: RequestId::Text(id), result } if id == REQUEST => {
                no_requirements(&result, FUNCTION)?;
                let Stage::Asked(requests) = std::mem::replace(&mut self.stage, Stage::Passed) else {
                    return Err(unproven());
                };
                Ok(Reply::Send(requests))
            }
            _ => Err(unproven()),
        }
    }
}

impl ControlProbe for Screened<'_> {
    fn initial(&self) -> Vec<u8> {
        self.probe.initial()
    }

    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        match self.stage {
            Stage::Initializing => {
                let reply = self.probe.handle(record)?;
                self.ask(reply)
            }
            Stage::Asked(_) => self.answer(record),
            Stage::Passed => self.probe.handle(record),
        }
    }

    fn diagnose(&self, stderr: &str) -> Option<Failure> {
        let switch = unknown_required_switch(stderr).filter(|_| self.local_only != LocalOnly::Off)?;
        Some(crate::rules::local_only::unknown_switch(FUNCTION, switch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A probe that sends its one request after the handshake.
    struct Probe;

    impl ControlProbe for Probe {
        fn initial(&self) -> Vec<u8> {
            Vec::new()
        }

        fn handle(&mut self, _record: &[u8]) -> std::result::Result<Reply, Failure> {
            Ok(Reply::Send(rpc(&[initialized_notification(), json!({"id":2, "method":"account/read"})])))
        }
    }

    fn sent(reply: std::result::Result<Reply, Failure>) -> String {
        match reply {
            Ok(Reply::Send(bytes)) => String::from_utf8(bytes).unwrap(),
            _ => panic!("nothing was sent"),
        }
    }

    #[test]
    fn a_local_only_probe_waits_for_the_one_clean_answer_about_the_requirements() {
        const CLEAN: &str = r#"{"id":"local-only-requirements","result":{"requirements":null}}"#;
        for (reply, released) in [
            (CLEAN, true),
            (r#"{"id":1,"result":{"requirements":null}}"#, false),
            (r#"{"id":"local-only-requirements","result":{"requirements":null},"error":{"code":1,"message":""}}"#, false),
            (r#"{"id":"local-only-requirements","result":{"requirements":{"a":1}}}"#, false),
        ] {
            let mut probe = Probe;
            let mut screened = screened(&mut probe, LocalOnly::On(crate::system::policy::Source::Client));
            let asked = sent(screened.handle(b"{}"));
            assert!(asked.contains("configRequirements/read") && !asked.contains("account/read"), "{asked}");
            match screened.handle(reply.as_bytes()) {
                Ok(next) => assert!(released && sent(Ok(next)).contains("account/read"), "{reply}"),
                Err(_) => assert!(!released, "{reply}"),
            }
        }
    }
}
