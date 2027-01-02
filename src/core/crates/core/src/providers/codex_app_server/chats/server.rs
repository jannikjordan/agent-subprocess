//! One request at a time to the App Server, and the checks before a change.

use super::storage::{self, Folders};
use crate::base::failure::{Failure, Result};
use crate::chats::Target;
use crate::providers::codex_app_server::local_only;
use crate::providers::codex_app_server::rpc::{self, Message, Received, RemoteError, RequestId};
use crate::providers::codex_app_server::store::verify_sqlite_home;
use crate::system::process::{ChildInput, ChildOutput, Stop};
use serde_json::{Value, json};
use std::path::Path;
use tokio::io::BufReader;
use tokio::time::Instant;

pub(super) const DELETED: &str = "thread/deleted";
pub(super) const ARCHIVED: &str = "thread/archived";
const RECORD_LIMIT: usize = 8 * 1024 * 1024;
const OPEN: &str = "Codex did not confirm the change, so its outcome is open. Repeat the call with the same ID.";
const HELD: &str = "Codex has this chat open in another process. Nothing was changed.";
const UNKNOWN: &str = "The Codex CLI does not offer this change of a chat. Update it.";

pub(super) fn open_outcome() -> Failure {
    Failure::new("provider_error", OPEN)
}

/// Codex answers every failure with the same code, so only an exact refusal of
/// one of `chats` counts as one.
fn rejected(error: &RemoteError, chats: &[String]) -> Failure {
    let held = error.message.strip_prefix("thread ").and_then(|rest| rest.strip_suffix(" already has an active writer"));
    if error.code == -32600 && held.is_some_and(|id| chats.iter().any(|chat| chat == id)) {
        Failure::new("session_busy", HELD)
    } else if error.is_unknown_method() {
        Failure::unsupported(UNKNOWN)
    } else {
        open_outcome()
    }
}

pub(super) struct Server {
    reader: rpc::Reader<BufReader<ChildOutput>>,
    writer: rpc::Writer,
    /// The change notifications read so far: method and thread ID.
    told: Vec<(String, String)>,
    /// The changes asked for, and whether the last one was plainly refused.
    asked: usize,
    refused: bool,
}

impl Server {
    pub(super) async fn open(input: ChildInput, output: ChildOutput, target: &Target, deadline: Instant) -> Result<Self> {
        let reader = rpc::Reader::with_limit(BufReader::new(output), RECORD_LIMIT);
        let (reader, writer, initialized) =
            rpc::initialize(reader, rpc::Writer::new(input), deadline, true, |_| {})
                .await
                .map_err(|_| Failure::unsupported(UNKNOWN))?;
        target.store.verify_reported(Path::new(&initialized.codex_home))?;
        Ok(Self { reader, writer, told: Vec::new(), asked: 0, refused: false })
    }

    /// Whether the chats are certainly as they were: nothing was asked, or the
    /// one request was refused.
    pub(super) fn unchanged(&self) -> bool {
        self.asked == 0 || self.asked == 1 && self.refused
    }

    async fn receive(&mut self) -> Result<Message> {
        loop {
            let received = rpc::receive(&mut self.reader, &mut self.writer, &[]).await;
            match received.map_err(|_| open_outcome())? {
                Some(Received::Message(Message::Notification { method, params })) => {
                    if method == DELETED || method == ARCHIVED {
                        let id = params.as_ref().and_then(|params| params["threadId"].as_str());
                        self.told.push((method.clone(), id.ok_or_else(open_outcome)?.to_owned()));
                    }
                    return Ok(Message::Notification { method, params });
                }
                Some(Received::Message(message)) => return Ok(message),
                Some(Received::UnsupportedRequest { .. }) => {}
                None => return Err(open_outcome().into()),
            }
        }
    }

    /// One request and its answer; the outer error is a lost connection.
    pub(super) async fn call(&mut self, method: &str, params: Value) -> Result<std::result::Result<Value, RemoteError>> {
        let sent = match params {
            Value::Null => self.writer.request_without_params(method),
            params => self.writer.request(method, params),
        };
        let expected: RequestId = sent.map_err(|_| open_outcome())?;
        loop {
            match self.receive().await? {
                Message::Response { id, result } if id == expected => return Ok(Ok(result)),
                Message::Error { id, error } if id == expected => return Ok(Err(error)),
                Message::Response { .. } | Message::Error { .. } => return Err(open_outcome().into()),
                _ => {}
            }
        }
    }

    /// Ask for one change of `id` and wait until Codex has confirmed it with its
    /// empty answer and its notification, and has named no chat but `chats`.
    pub(super) async fn change(&mut self, method: &str, done: &str, id: &str, chats: &[String]) -> Result<()> {
        let before = self.told.len();
        (self.asked, self.refused) = (self.asked + 1, false);
        match self.call(method, json!({"threadId": id})).await? {
            Ok(answer) if answer == json!({}) => {}
            Ok(_) => return Err(open_outcome().into()),
            Err(error) => {
                let failure = rejected(&error, chats);
                self.refused = failure.code != "provider_error";
                return Err(failure.into());
            }
        }
        while !self.told[before..].iter().any(|(method, thread)| method == done && thread == id) {
            if matches!(self.receive().await?, Message::Response { .. } | Message::Error { .. }) {
                return Err(open_outcome().into());
            }
        }
        if self.told.iter().any(|(_, thread)| !chats.contains(thread)) {
            return Err(open_outcome().into());
        }
        Ok(())
    }

    /// The checks before anything is changed, and the folders they bind.
    pub(super) async fn folders<'a>(
        &mut self,
        target: &Target,
        private: &Path,
        until: (&'a Stop, Instant),
    ) -> Result<Folders<'a>> {
        let private_text = private.to_str().ok_or_else(storage::untrusted)?;
        let requirements = self.call("configRequirements/read", Value::Null).await?;
        let config = self.call("config/read", json!({"includeLayers": true, "cwd": private_text})).await?;
        let (Ok(requirements), Ok(config)) = (requirements, config) else {
            return Err(Failure::unsupported(UNKNOWN).into());
        };
        if target.local_only.is_on() {
            let listed = self.call("experimentalFeature/list", json!({"limit": 1000})).await?;
            let features = listed.map_err(|_| Failure::unsupported(UNKNOWN))?;
            local_only::closed_setup([&requirements, &config, &features], private_text)?;
        }
        let home = target.store.bound_path().ok_or_else(storage::untrusted)?;
        let sqlite = &config["config"]["sqlite_home"];
        let databases = verify_sqlite_home(&requirements, sqlite, &target.environment, private, home)?;
        Ok(Folders::check(home, databases, until)?)
    }
}
