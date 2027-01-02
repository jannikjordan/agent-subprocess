//! One request at a time to the App Server, and the checks before a change.

use super::storage::{self, Folders};
use crate::base::failure::{Failure, Result};
use crate::chats::Target;
use crate::providers::codex_app_server::local_only;
use crate::providers::codex_app_server::rpc::{self, Message, Received, RemoteError, RequestId};
use crate::providers::codex_app_server::store::verify_sqlite_home;
use crate::system::process::{ChildInput, ChildOutput};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::io::BufReader;
use tokio::time::Instant;

const RECORD_LIMIT: usize = 8 * 1024 * 1024;
const OPEN: &str = "Codex did not confirm the change, so its outcome is open. Repeat the call with the same ID.";
const HELD: &str = "Codex has this chat open in another process. Nothing was changed.";
const UNKNOWN: &str = "The Codex CLI does not offer this change of a chat. Update it.";

pub(super) fn open_outcome() -> Failure {
    Failure::new("provider_error", OPEN)
}

/// Codex answers every failure with the same code, so only its message counts.
pub(super) fn rejected(error: &RemoteError) -> Failure {
    if error.message.contains("already has an active writer") {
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
    pub(super) told: Vec<(String, String)>,
}

impl Server {
    pub(super) async fn open(input: ChildInput, output: ChildOutput, target: &Target, deadline: Instant) -> Result<Self> {
        let reader = rpc::Reader::with_limit(BufReader::new(output), RECORD_LIMIT);
        let (reader, writer, initialized) =
            rpc::initialize(reader, rpc::Writer::new(input), deadline, true, |_| {})
                .await
                .map_err(|_| Failure::unsupported(UNKNOWN))?;
        target.store.verify_reported(Path::new(&initialized.codex_home))?;
        Ok(Self { reader, writer, told: Vec::new() })
    }

    async fn receive(&mut self) -> Result<Message> {
        loop {
            let received = rpc::receive(&mut self.reader, &mut self.writer, &[]).await;
            match received.map_err(|_| open_outcome())? {
                Some(Received::Message(Message::Notification { method, params })) => {
                    let id = params.as_ref().and_then(|params| params["threadId"].as_str());
                    if let Some(id) = id {
                        self.told.push((method.clone(), id.to_owned()));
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

    pub(super) async fn wait_for(&mut self, method: &str, id: &str) -> Result<()> {
        while !self.told.iter().any(|(told, thread)| told == method && thread == id) {
            self.receive().await?;
        }
        Ok(())
    }

    /// The checks before anything is changed, and the folders they bind.
    pub(super) async fn folders(&mut self, target: &Target, private: &Path) -> Result<Folders> {
        let private_text = private.to_str().ok_or_else(storage::untrusted)?;
        let requirements = self.call("configRequirements/read", Value::Null).await?;
        let config = self.call("config/read", json!({"includeLayers": true, "cwd": private_text})).await?;
        let (Ok(requirements), Ok(config)) = (requirements, config) else {
            return Err(Failure::unsupported(UNKNOWN).into());
        };
        if target.local_only.is_on() {
            local_only::closed_setup(&requirements, &config, private_text)?;
        }
        let home = target.store.bound_path().ok_or_else(storage::untrusted)?;
        let sqlite = &config["config"]["sqlite_home"];
        verify_sqlite_home(&requirements, sqlite, &target.environment, private, home)?;
        let databases = sqlite.as_str().map(PathBuf::from);
        Ok(Folders::check(home, databases.as_deref())?)
    }
}
