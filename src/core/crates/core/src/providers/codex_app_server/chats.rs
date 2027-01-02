//! `delete_chat` and `archive_chat` of Codex on one App Server that opens no
//! thread. Codex does the change; the core claims the chat and its sub-agents,
//! checks where they lie and reports success only with proof of the new state.

mod server;
mod storage;

use super::AttestationRefusal;
use crate::account::local_only::codex_start;
use crate::base::failure::{Failure, Result};
use crate::chats::{Action, Outcome, Target};
use crate::providers::is_session_id;
use crate::system::platform;
use crate::system::process::{self, Spec, Stop};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use server::{ARCHIVED, DELETED, Server, open_outcome};
use std::path::{Path, PathBuf};
use storage::Folders;
use tokio::time::Instant;

/// Far more sub-agents than one chat has.
const MOST_PAGES: usize = 100;
const UNLISTED: &str = "The sub-agents of this chat cannot be listed completely, so it is not changed.";
const CHANGED: &str = "The sub-agents of this chat changed during the call. Call it again.";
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
    target.store.verify_launch_path()?;
    process::with_auth_child((spec, gate), stop, deadline, |input, output| async move {
        let exchange = async {
            let mut server = Server::open(input, output, target, deadline).await?;
            let folders = server.folders(target, &private, (stop, deadline)).await?;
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

struct Thread {
    path: PathBuf,
    cwd: PathBuf,
    parent: Option<String>,
}

struct Session<'a> {
    server: Server,
    folders: Folders<'a>,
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
                let parent = &thread["parentThreadId"];
                let shaped = parent.is_null() || parent.is_string();
                let (true, true, Some(path), Some(cwd)) = (thread["id"] == id, shaped, path, cwd) else {
                    return Err(open_outcome().into());
                };
                let parent = parent.as_str().map(str::to_owned);
                Ok(Some(Thread { path: path.into(), cwd: cwd.into(), parent }))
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
                    let id = row["id"].as_str().filter(|id| is_session_id(id));
                    found.insert(id.ok_or_else(unlisted)?.to_owned());
                }
                match reply.get("nextCursor") {
                    Some(Value::Null) => break,
                    Some(Value::String(cursor)) if page < MOST_PAGES => params["cursor"] = json!(cursor),
                    _ => return Err(unlisted().into()),
                }
            }
        }
        found.remove(&self.target.id);
        Ok(found)
    }

    /// Claim the sub-agents among `chats`, in ID order and without waiting, and
    /// see that the list is still the same under the claims.
    async fn claim(&mut self, chats: &BTreeSet<String>, listed: &BTreeSet<String>) -> Result<()> {
        let (store, root) = (self.target.store.clone(), self.target.id.clone());
        for id in chats.iter().filter(|id| **id != root) {
            let claim = store.claim(id, false, self.stop, self.deadline).await?;
            self.target.hold(claim)?;
        }
        if self.sub_agents().await? != *listed {
            return Err(Failure::new("session_busy", CHANGED).into());
        }
        Ok(())
    }

    /// Check the bound folders and every stored chat of `chats`, as right before
    /// a change: its file, and that it still hangs under the named chat. Returns
    /// the ones Codex shows and where the file of each lies.
    async fn inspect(&mut self, chats: &[String]) -> Result<BTreeMap<String, Option<bool>>> {
        self.folders.recheck()?;
        self.target.store.verify_launch_path()?;
        let (mut stored, mut parents) = (BTreeMap::new(), BTreeMap::new());
        for id in chats {
            self.folders.due()?;
            let Some(thread) = self.read(id).await? else { continue };
            stored.insert(id.clone(), self.folders.archived(&thread.path, id)?);
            if *id != self.target.id {
                let parent = thread.parent.filter(|parent| chats.contains(parent));
                parents.insert(id.clone(), parent.ok_or_else(|| detached(id))?);
            }
        }
        // A parent that is gone was a member; a circle never reaches the chat.
        for id in parents.keys() {
            let mut above = id;
            for _ in 0..=parents.len() {
                let Some(parent) = parents.get(above) else { break };
                above = parent;
            }
            if parents.contains_key(above) {
                return Err(detached(id).into());
            }
        }
        self.folders.due()?;
        Ok(stored)
    }

    /// The chats of the delete: the listed ones, and for a repeat the recorded.
    async fn delete_set(&mut self) -> Result<Vec<String>> {
        let listed = self.sub_agents().await?;
        let chats: BTreeSet<String> = match self.target.recorded_chats() {
            // A repeat works on what was recorded and on nothing new.
            Some(recorded) if listed.iter().all(|id| recorded.contains(id)) => recorded.iter().cloned().collect(),
            Some(_) => return Err(Failure::new("session_busy", CHANGED).into()),
            None => listed.iter().cloned().chain([self.target.id.clone()]).collect(),
        };
        self.claim(&chats, &listed).await?;
        let chats: Vec<String> = chats.into_iter().collect();
        self.inspect(&chats).await?;
        Ok(chats)
    }

    async fn delete(mut self) -> Result<Outcome> {
        let id = self.target.id.clone();
        match self.read(&id).await? {
            Some(thread) => self.own_workspace(&thread)?,
            None if self.target.recorded_chats().is_none() => {
                // Absent before anything was asked: the same proof as after it.
                let listed = self.sub_agents().await?;
                let left = self.folders.matching(std::slice::from_ref(&id), false)?;
                let gone = listed.is_empty() && left.is_empty();
                return if gone { Ok(Outcome::NotFound) } else { Err(open_outcome().into()) };
            }
            None => {}
        }
        let chats = self.delete_set().await?;
        self.target.remaining = chats.clone();
        let fresh = self.target.recorded_chats().is_none();
        self.target.record(&chats)?;
        match self.delete_and_prove(&chats).await {
            Ok(()) => Ok(Outcome::Deleted),
            Err(error) => {
                if fresh && self.server.unchanged() {
                    self.target.withdraw()?;
                }
                self.target.remaining = self.not_gone(&chats).await;
                Err(error)
            }
        }
    }

    /// Delete what is still there, the named chat first since that covers its
    /// sub-agents, and prove that none of `chats` is stored any more.
    async fn delete_and_prove(&mut self, chats: &[String]) -> Result<()> {
        let root = self.target.id.clone();
        for id in std::iter::once(&root).chain(chats.iter().filter(|id| **id != root)) {
            if !self.inspect(chats).await?.contains_key(id) {
                continue;
            }
            self.server.change("thread/delete", DELETED, id, chats).await?;
        }
        if self.not_gone(chats).await.is_empty() { Ok(()) } else { Err(open_outcome().into()) }
    }

    /// The chats of `chats` that Codex or a file name still shows, and every one
    /// about which neither answers.
    async fn not_gone(&mut self, chats: &[String]) -> Vec<String> {
        let Ok(files) = self.folders.matching(chats, false) else {
            return chats.to_vec();
        };
        let mut left = Vec::new();
        for id in chats {
            if files.contains(id) || !matches!(self.read(id).await, Ok(None)) {
                left.push(id.clone());
            }
        }
        left
    }

    /// The chats of `chats`, all of them stored, that are not in the archive.
    async fn not_archived(&mut self, chats: &[String]) -> Result<Vec<String>> {
        let stored = self.inspect(chats).await?;
        if stored.len() != chats.len() || stored.values().any(Option::is_none) {
            return Err(open_outcome().into());
        }
        Ok(stored.into_iter().filter(|(_, archived)| *archived != Some(true)).map(|(id, _)| id).collect())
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
            self.archive_proved(&chats)?;
            return Ok(Outcome::AlreadyArchived);
        }
        let half = !active.contains(&id);
        match self.server.change("thread/archive", ARCHIVED, &id, &chats).await {
            Ok(()) => {
                self.target.remaining = self.not_archived(&chats).await?;
                if !self.target.remaining.is_empty() {
                    return Err(open_outcome().into());
                }
                self.archive_proved(&chats)?;
                Ok(Outcome::Archived)
            }
            Err(error) => {
                // Named only where it can still be read.
                self.target.remaining = self.not_archived(&chats).await.unwrap_or_default();
                match error.code() {
                    Some("provider_error") if half => Err(Failure::new("provider_error", HALF_ARCHIVED).into()),
                    _ => Err(error),
                }
            }
        }
    }

    /// No file of `chats` is left among the active ones.
    fn archive_proved(&self, chats: &[String]) -> Result<()> {
        let active = self.folders.matching(chats, true)?;
        if active.is_empty() { Ok(()) } else { Err(open_outcome().into()) }
    }
}

fn detached(id: &str) -> Failure {
    let text = format!("The chat {id} is among the sub-agents of this chat and Codex shows it under another one. It was not touched.");
    Failure::new("session_busy", text)
}
