//! The managed requirements of Codex, asked before an account call of "local
//! calls only". A run asks in its own process, before it opens its thread.

use super::probe::{ControlProbe, run_control_probe};
use super::*;
use crate::providers::codex_app_server::rpc::experimental_initialize_request;
use crate::account::local_only::codex_start;
use crate::providers::codex_app_server::proof::no_requirements;
use crate::system::policy::LocalOnly;

const FUNCTION: &str = "This Codex account call";

#[derive(Default)]
struct Requirements {
    bytes: usize,
    verdict: Option<std::result::Result<(), Failure>>,
}

impl ControlProbe for Requirements {
    fn initial(&self) -> Vec<u8> {
        rpc(&[experimental_initialize_request(1)])
    }

    fn handle(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        self.bytes += record.len();
        if self.bytes > MAX_STATUS_BYTES {
            return Err(unproven());
        }
        let message = object(record, &Shape::Unique).map_err(|_| unproven())?;
        Ok(match message.get("id").and_then(Value::as_u64) {
            Some(1) if message.contains_key("result") => Reply::Send(rpc(&[
                initialized_notification(),
                json!({"id":2, "method":"configRequirements/read"}),
            ])),
            Some(2) if message.contains_key("result") => {
                self.verdict = Some(no_requirements(&message["result"], FUNCTION));
                Reply::Close
            }
            Some(_) => return Err(unproven()),
            None => Reply::Nothing,
        })
    }
}

/// A CLI that gives no report is not used either, but told as what it is: a
/// CLI this library cannot work with.
fn unproven() -> Failure {
    Failure::unsupported("Codex did not report its managed requirements.")
}

/// Refuse an account call of the mode on a computer whose Codex reports a
/// managed requirement. `command` is the account launch of that call.
pub(crate) async fn screen_codex(
    command: &[OsString],
    cwd: &Path,
    local_only: LocalOnly,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    if local_only == LocalOnly::Off {
        return Ok(());
    }
    let mut probe = Requirements::default();
    let start = (command, codex_start(local_only));
    run_control_probe(start, cwd, &mut probe, hook_label!("account"), stop, deadline).await?;
    probe.verdict.unwrap_or_else(|| Err(unproven())).map_err(Into::into)
}
