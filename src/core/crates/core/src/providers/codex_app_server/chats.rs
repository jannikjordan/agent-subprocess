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
use server::{ARCHIVED, DELETED, HALF_ARCHIVED, Server, open_outcome};
use std::path::{Path, PathBuf};
use storage::Folders;
use tokio::time::Instant;

/// Far more sub-agents than one chat has.
const MOST_PAGES: usize = 100;
const UNLISTED: &str = "The sub-agents of this chat cannot be listed completely, so it is not changed.";
const CHANGED: &str = "The sub-agents of this chat changed during the call. Call it again.";
const MEMBERS_LEFT: &str = "Sub-agents of this chat are still stored, so it is not completely deleted.";
const MEMBERS_REMEDY: &str = "Call delete_chat with each ID in remaining.";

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
        let is = |folder: &Path| platform::canonical_lenient(&thread.cwd) == platform::canonical_lenient(folder);
        let own = self.target.recorded.unwrap_or_else(|| {
            is(&self.target.workspace) || self.target.private.iter().any(|folder| is(folder))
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

    /// Claim the sub-agents among `chats`, in ID order and without waiting.
    async fn claim(&mut self, chats: &BTreeSet<String>) -> Result<()> {
        let (store, named) = (self.target.store.clone(), self.target.id.clone());
        for id in chats.iter().filter(|id| **id != named) {
            let claim = store.claim(id, false, self.stop, self.deadline).await?;
            self.target.hold(claim)?;
        }
        Ok(())
    }

    /// The chats of `chats` that Codex shows.
    async fn stored(&mut self, chats: &[String]) -> Result<BTreeMap<String, Thread>> {
        let mut stored = BTreeMap::new();
        for id in chats {
            self.folders.due()?;
            if let Some(thread) = self.read(id).await? {
                stored.insert(id.clone(), thread);
            }
        }
        Ok(stored)
    }

    /// Every chat of `stored` hangs below the named one through stored chats.
    fn below(&self, stored: &BTreeMap<String, Thread>) -> Result<()> {
        for id in stored.keys() {
            let mut above = id;
            for _ in 1..stored.len() {
                if *above == self.target.id {
                    break;
                }
                let parent = stored.get(above).and_then(|thread| thread.parent.as_ref());
                above = parent.filter(|parent| stored.contains_key(*parent)).ok_or_else(|| detached(id))?;
            }
            if *above != self.target.id {
                return Err(detached(id).into());
            }
        }
        Ok(())
    }

    /// The chat folders, the databases and the account folder are still the
    /// bound ones.
    fn bound(&mut self) -> std::result::Result<(), Failure> {
        self.folders.recheck()?;
        self.target.store.verify_launch_path()
    }

    /// Where the file of each stored chat lies, after checking the bound
    /// folders: in the archive, among the active ones, or `None`.
    fn filed(&mut self, stored: &BTreeMap<String, Thread>) -> Result<BTreeMap<String, Option<bool>>> {
        self.bound()?;
        let mut filed = BTreeMap::new();
        for (id, thread) in stored {
            self.folders.due()?;
            filed.insert(id.clone(), self.folders.archived(&thread.path, id)?);
        }
        // A test holds the core here, as if the check took past the deadline.
        #[cfg(debug_assertions)]
        crate::base::hooks::exit_gate("chat-checked");
        Ok(filed)
    }

    /// The one check right before a change: the sub-agents are still the ones
    /// claimed, each hangs below the named chat, which is of this folder, and
    /// last the files are where they may be.
    async fn inspect(&mut self, chats: &[String], listed: &BTreeSet<String>) -> Result<BTreeMap<String, Option<bool>>> {
        if self.sub_agents().await? != *listed {
            return Err(Failure::new("session_busy", CHANGED).into());
        }
        let stored = self.stored(chats).await?;
        // What Codex lists but cannot show was never checked.
        let named = stored.get(&self.target.id).filter(|_| listed.iter().all(|id| stored.contains_key(id)));
        let named = named.ok_or_else(|| Failure::new("session_busy", CHANGED))?;
        self.own_workspace(named)?;
        self.below(&stored)?;
        self.filed(&stored)
    }

    async fn delete(mut self) -> Result<Outcome> {
        let id = self.target.id.clone();
        let stored = match self.read(&id).await? {
            Some(thread) => {
                self.own_workspace(&thread)?;
                true
            }
            None if self.target.recorded_chats().is_none() => {
                // Absent before anything was asked: the same proof as after it.
                let listed = self.sub_agents().await?;
                self.bound()?;
                let left = self.folders.matching(std::slice::from_ref(&id), false)?;
                let gone = listed.is_empty() && left.is_empty();
                return if gone { Ok(Outcome::NotFound) } else { Err(open_outcome().into()) };
            }
            None => false,
        };
        let listed = self.sub_agents().await?;
        let chats: BTreeSet<String> = match self.target.recorded_chats() {
            // A repeat works on what was recorded and on nothing new.
            Some(recorded) if listed.iter().all(|id| recorded.contains(id)) => recorded.iter().cloned().collect(),
            Some(_) => return Err(Failure::new("session_busy", CHANGED).into()),
            None => listed.iter().cloned().chain([id.clone()]).collect(),
        };
        self.claim(&chats).await?;
        let chats: Vec<String> = chats.into_iter().collect();
        self.target.remaining.clone_from(&chats);
        let fresh = self.target.recorded_chats().is_none();
        self.target.record(&chats, None, || self.folders.due())?;
        // A repeat for a chat that is gone asks for nothing.
        let asked = if stored { self.request_delete(&chats, &listed).await } else { Ok(()) };
        // Read first: what Codex says until here still counts.
        let left = self.not_gone(&chats).await;
        let done = asked.and_then(|()| match left.is_empty() && !self.server.contradicted() {
            true => Ok(()),
            false if left.is_empty() || left.contains(&id) => Err(open_outcome().into()),
            false => Err(Failure::new("provider_error", MEMBERS_LEFT).with_remedy(MEMBERS_REMEDY).into()),
        });
        let Err(error) = done else {
            return Ok(Outcome::Deleted);
        };
        if fresh && self.server.unchanged() {
            self.target.withdraw()?;
        }
        self.target.remaining = left;
        Err(if self.server.contradicted() { open_outcome().into() } else { error })
    }

    /// The one request of a delete: Codex takes the sub-agents with the chat.
    async fn request_delete(&mut self, chats: &[String], listed: &BTreeSet<String>) -> Result<()> {
        self.inspect(chats, listed).await?;
        self.folders.due()?;
        self.server.change("thread/delete", DELETED, &self.target.id, chats).await
    }

    /// The chats of `chats` that Codex or a file name still shows, and every one
    /// about which neither answers. Codex is asked first, the files last.
    async fn not_gone(&mut self, chats: &[String]) -> Vec<String> {
        let mut shown = BTreeSet::new();
        for id in chats {
            if !matches!(self.read(id).await, Ok(None)) {
                shown.insert(id);
            }
        }
        let files = self.bound().and_then(|()| self.folders.matching(chats, false));
        let Ok(files) = files else {
            return chats.to_vec();
        };
        chats.iter().filter(|id| shown.contains(id) || files.contains(id)).cloned().collect()
    }

    /// The chats of `chats`, all of them stored, that are not in the archive.
    fn active(chats: &[String], filed: BTreeMap<String, Option<bool>>) -> Result<Vec<String>> {
        if filed.len() != chats.len() || filed.values().any(Option::is_none) {
            return Err(open_outcome().into());
        }
        Ok(filed.into_iter().filter(|(_, archived)| *archived != Some(true)).map(|(id, _)| id).collect())
    }

    /// `active` again, as the proof after the request.
    async fn not_archived(&mut self, chats: &[String]) -> Result<Vec<String>> {
        let stored = self.stored(chats).await?;
        let filed = self.filed(&stored)?;
        Self::active(chats, filed)
    }

    async fn archive(mut self) -> Result<Outcome> {
        let id = self.target.id.clone();
        let Some(thread) = self.read(&id).await? else {
            return Err(crate::chats::no_session().into());
        };
        self.own_workspace(&thread)?;
        let listed = self.sub_agents().await?;
        self.claim(&listed).await?;
        let chats: Vec<String> = listed.iter().cloned().chain([id.clone()]).collect::<BTreeSet<_>>().into_iter().collect();
        let filed = self.inspect(&chats, &listed).await?;
        let active = Self::active(&chats, filed)?;
        if active.is_empty() {
            self.archive_proved(&chats)?;
            return Ok(Outcome::AlreadyArchived);
        }
        let half = !active.contains(&id);
        self.folders.due()?;
        match self.server.change("thread/archive", ARCHIVED, &id, &chats).await {
            Ok(()) => {
                self.target.remaining = self.not_archived(&chats).await?;
                if !self.target.remaining.is_empty() || self.server.contradicted() {
                    return Err(open_outcome().into());
                }
                self.archive_proved(&chats)?;
                Ok(Outcome::Archived)
            }
            Err(error) => {
                // Named only where it can still be read.
                self.target.remaining = self.not_archived(&chats).await.unwrap_or_default();
                let error = error.into_failure();
                // Codex says "no rollout" for an unknown chat too; only here does it mean this.
                let told = error.message == HALF_ARCHIVED && !half || self.server.contradicted();
                Err(if told { open_outcome() } else { error }.into())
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
    let text = format!("The chat {id} is among the sub-agents of this chat and Codex does not show it below this one. It was not touched; call delete_chat with its ID.");
    Failure::new("session_busy", text)
}
