//! `delete_chat` and `archive_chat` of Codex on one App Server that opens no
//! thread. Codex does the change; the core claims the chat and its sub-agents,
//! checks where they lie and reports success only with proof of the new state.

mod storage;

use super::rpc::{self, Message, Received, RemoteError, RequestId};
use super::store::verify_sqlite_home;
use super::{AttestationRefusal, local_only};
use crate::account::local_only::codex_start;
use crate::base::failure::{Failure, Result};
use crate::chats::{Action, Outcome, Target};
use crate::system::platform;
use crate::system::process::{self, ChildInput, ChildOutput, Spec, Stop};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use storage::Folders;
use tokio::io::BufReader;
use tokio::time::Instant;

const RECORD_LIMIT: usize = 8 * 1024 * 1024;
/// Far more sub-agents than one chat has.
const MOST_PAGES: usize = 100;
const DELETED: &str = "thread/deleted";
const ARCHIVED: &str = "thread/archived";
const OPEN: &str = "Codex did not confirm the change, so its outcome is open. Repeat the call with the same ID.";
const HELD: &str = "Codex has this chat open in another process. Nothing was changed.";
const UNKNOWN: &str = "The Codex CLI does not offer this change of a chat. Update it.";
const UNLISTED: &str = "The sub-agents of this chat cannot be listed completely, so it is not changed.";
const CHANGED: &str = "The sub-agents of this chat changed during the call. Nothing was changed.";
const HALF_ARCHIVED: &str = "This chat is archived and not every sub-agent of it is: Codex archives them only together with their chat.";

/// Start the App Server `argv` in the private folder and make the change.
pub(crate) async fn change(
    action: Action,
    target: &mut Target,
    (argv, private): (Vec<OsString>, &Path),
    (stop, deadline): (&Stop, Instant),
) -> Result<Outcome> {
    let spec = Spec { argv, cwd: private.to_owned(), env: target.environment.clone(), label: "chat-change" };
    let gate = codex_start(target.local_only);
    let private = private.to_owned();
    process::with_auth_child((spec, gate), stop, deadline, |input, output| async move {
        let exchange = async {
            let mut server = Server::open(input, output, target, deadline).await?;
            let folders = server.folders(target, &private).await?;
            let session = Session { server, folders, target, stop, deadline };
            match action {
                Action::Delete => session.delete().await,
                Action::Archive => session.archive().await,
            }
        };
        process::before_stop(exchange, stop, deadline).await?
    })
    .await
}

fn open_outcome() -> Failure {
    Failure::new("provider_error", OPEN)
}

/// Codex answers every failure with the same code, so only its message counts.
fn rejected(error: &RemoteError) -> Failure {
    if error.message.contains("already has an active writer") {
        Failure::new("session_busy", HELD)
    } else if error.is_unknown_method() {
        Failure::unsupported(UNKNOWN)
    } else {
        open_outcome()
    }
}

struct Server {
    reader: rpc::Reader<BufReader<ChildOutput>>,
    writer: rpc::Writer,
    /// The change notifications read so far: method and thread ID.
    told: Vec<(String, String)>,
}

impl Server {
    async fn open(input: ChildInput, output: ChildOutput, target: &Target, deadline: Instant) -> Result<Self> {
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
    async fn call(&mut self, method: &str, params: Value) -> Result<std::result::Result<Value, RemoteError>> {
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

    async fn wait_for(&mut self, method: &str, id: &str) -> Result<()> {
        while !self.told.iter().any(|(told, thread)| told == method && thread == id) {
            self.receive().await?;
        }
        Ok(())
    }

    /// The checks before anything is changed, and the folders they bind.
    async fn folders(&mut self, target: &Target, private: &Path) -> Result<Folders> {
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

struct Thread {
    path: PathBuf,
    cwd: PathBuf,
}

struct Session<'a> {
    server: Server,
    folders: Folders,
    target: &'a mut Target,
    stop: &'a Stop,
    deadline: Instant,
}

impl Session<'_> {
    /// The stored chat, or `None` where Codex says it has no such thread.
    async fn read(&mut self, id: &str) -> Result<Option<Thread>> {
        match self.server.call("thread/read", json!({"threadId": id})).await? {
            Ok(reply) => {
                let thread = &reply["thread"];
                let (path, cwd) = (thread["path"].as_str(), thread["cwd"].as_str());
                let (true, Some(path), Some(cwd)) = (thread["id"] == id, path, cwd) else {
                    return Err(open_outcome().into());
                };
                Ok(Some(Thread { path: path.into(), cwd: cwd.into() }))
            }
            Err(error) if error.code == -32600 && error.message == format!("thread not loaded: {id}") => Ok(None),
            Err(_) => Err(open_outcome().into()),
        }
    }

    /// Whether `thread` of the chat the call names lies in the call's folder. A
    /// chat with an entry of "local calls only" works in a private folder, so
    /// its entry says which folder is its own.
    fn own_workspace(&self, thread: &Thread) -> Result<()> {
        let own = self.target.recorded.unwrap_or_else(|| {
            platform::canonical_lenient(&thread.cwd) == platform::canonical_lenient(&self.target.workspace)
        });
        if own { Ok(()) } else { Err(AttestationRefusal::ThreadCwd.failure().into()) }
    }

    /// Every sub-agent Codex knows of the chat, active and archived.
    async fn sub_agents(&mut self) -> Result<BTreeSet<String>> {
        let unlisted = || Failure::unsupported(UNLISTED);
        let mut found = BTreeSet::new();
        for archived in [false, true] {
            let mut params = json!({"ancestorThreadId": self.target.id, "archived": archived, "limit": 100});
            for page in 0.. {
                let reply = self.server.call("thread/list", params.clone()).await?.map_err(|_| unlisted())?;
                for row in reply["data"].as_array().ok_or_else(unlisted)? {
                    let id = row["id"].as_str().filter(|id| crate::providers::is_session_id(id));
                    found.insert(id.ok_or_else(unlisted)?.to_owned());
                }
                match reply["nextCursor"].as_str() {
                    None => break,
                    Some(cursor) if page < MOST_PAGES => params["cursor"] = json!(cursor),
                    Some(_) => return Err(unlisted().into()),
                }
            }
        }
        found.remove(&self.target.id);
        Ok(found)
    }

    /// Claim the sub-agents of `chats`, in ID order and without waiting, and
    /// see that the list is still the same under the claims.
    async fn claim(&mut self, chats: &BTreeSet<String>, listed: &BTreeSet<String>) -> Result<()> {
        let store = self.target.store.taking_marked();
        for id in chats.iter().filter(|id| **id != self.target.id) {
            let claim = store.claim(id, false, self.stop, self.deadline).await?;
            // Refuses a chat that another unfinished delete holds.
            store.marker(&claim, &self.target.id, &self.target.workspace)?;
            self.target.held.push(claim);
        }
        if self.sub_agents().await? != *listed {
            return Err(Failure::new("session_busy", CHANGED).into());
        }
        Ok(())
    }

    /// The chats of the delete, claimed and each found in the bound folders.
    async fn delete_set(&mut self) -> Result<Vec<String>> {
        let listed = self.sub_agents().await?;
        let chats: BTreeSet<String> = match &self.target.marker {
            // A repeat works on what was recorded and on nothing new.
            Some(marker) if listed.iter().all(|id| marker.chats.contains(id)) => {
                marker.chats.iter().cloned().collect()
            }
            Some(_) => return Err(Failure::new("session_busy", CHANGED).into()),
            None => listed.iter().cloned().chain([self.target.id.clone()]).collect(),
        };
        self.claim(&chats, &listed).await?;
        for id in &chats {
            if let Some(thread) = self.read(id).await? {
                self.folders.archived(&thread.path)?;
            }
        }
        Ok(chats.into_iter().collect())
    }

    async fn delete(mut self) -> Result<Outcome> {
        let id = self.target.id.clone();
        match self.read(&id).await? {
            Some(thread) => self.own_workspace(&thread)?,
            None if self.target.marker.is_none() => {
                // Absent before anything was asked: the same proof as after it.
                let left = self.folders.matching(std::slice::from_ref(&id))?;
                return if left.is_empty() { Ok(Outcome::NotFound) } else { Err(open_outcome().into()) };
            }
            None => {}
        }
        let chats = self.delete_set().await?;
        let fresh = self.target.marker.is_none();
        let marker = self.target.store.marker_of(&id, &self.target.workspace, &chats)?;
        self.target.remaining = chats.clone();
        for claim in &self.target.held {
            self.target.store.write_marker(claim, &marker)?;
        }
        self.target.marker = Some(marker);
        let deleted = self.delete_and_prove(&chats).await;
        match deleted {
            Ok(()) => Ok(Outcome::Deleted),
            Err(error) => {
                // A refusal of the first request changed nothing.
                if fresh && matches!(error.code(), Some("session_busy" | "unsupported_setting")) {
                    for claim in self.target.held.iter().rev() {
                        self.target.store.remove_marker(claim)?;
                    }
                }
                self.target.remaining = self.folders.matching(&chats).unwrap_or(chats);
                Err(error)
            }
        }
    }

    /// Delete what is still there, the named chat first since that covers its
    /// sub-agents, and prove that none of `chats` is stored any more.
    async fn delete_and_prove(&mut self, chats: &[String]) -> Result<()> {
        let root = self.target.id.clone();
        for id in std::iter::once(&root).chain(chats.iter().filter(|id| **id != root)) {
            if self.read(id).await?.is_none() {
                continue;
            }
            let params = json!({"threadId": id});
            let answer = self.server.call("thread/delete", params).await?.map_err(|error| rejected(&error))?;
            if !answer.is_object() {
                return Err(open_outcome().into());
            }
            self.server.wait_for(DELETED, id).await?;
        }
        for id in chats {
            if self.read(id).await?.is_some() {
                return Err(open_outcome().into());
            }
        }
        let foreign = self.server.told.iter().any(|(method, id)| method == DELETED && !chats.contains(id));
        if foreign || !self.folders.matching(chats)?.is_empty() {
            return Err(open_outcome().into());
        }
        Ok(())
    }

    /// The chats of `chats` that are not in the archive.
    async fn not_archived(&mut self, chats: &[String]) -> Result<Vec<String>> {
        let mut active = Vec::new();
        for id in chats {
            let thread = self.read(id).await?.ok_or_else(open_outcome)?;
            if !self.folders.archived(&thread.path)? {
                active.push(id.clone());
            }
        }
        Ok(active)
    }

    async fn archive(mut self) -> Result<Outcome> {
        let id = self.target.id.clone();
        let Some(thread) = self.read(&id).await? else {
            return Err(Failure::new("session_not_found", "The CLI found no session with this ID.").into());
        };
        self.own_workspace(&thread)?;
        let listed = self.sub_agents().await?;
        let chats: BTreeSet<String> = listed.iter().cloned().chain([id.clone()]).collect();
        self.claim(&listed, &listed).await?;
        let chats: Vec<String> = chats.into_iter().collect();
        let active = self.not_archived(&chats).await?;
        if active.is_empty() {
            return Ok(Outcome::AlreadyArchived);
        }
        let half = !active.contains(&id);
        self.target.remaining = active;
        let answer = self.server.call("thread/archive", json!({"threadId": id})).await?;
        if answer.is_ok() {
            self.server.wait_for(ARCHIVED, &id).await?;
        }
        self.target.remaining = self.not_archived(&chats).await?;
        match answer {
            Ok(answer) if answer.is_object() && self.target.remaining.is_empty() => Ok(Outcome::Archived),
            Err(_) if half => Err(Failure::new("provider_error", HALF_ARCHIVED).into()),
            Err(error) => Err(rejected(&error).into()),
            Ok(_) => Err(open_outcome().into()),
        }
    }
}
