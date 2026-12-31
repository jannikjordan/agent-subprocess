//! A Codex turn whose prompt waits until a route has checked the thread:
//! startup, model catalog, thread settings, turn binding, usage and completion.
//! The route decides what has to be confirmed first and which items it allows.

use super::adapter::{
    account_changed, account_drift, turn_failure, turn_id, turn_outcome, unexpected_response,
};
use super::rpc::{
    Message, RemoteError, RequestId, experimental_initialize_request, initialized_notification,
    request_frame,
};
use crate::account::auth::{codex_account_plan, guard::first_party_config, rpc, unverified};
use crate::base::failure::{Error, Failure};
use crate::rules::model_catalog::CodexCatalog;
use crate::run::operation::{MAX_ANSWER_BYTES, check_answer_bytes};
use crate::system::process::{Reply, Stop, check_deadline};
use crate::providers::{CodexTurnAnswer, foreign_tool, other_turn, recognized_error, turn_failed};
use crate::run::run_usage::{RunUsage, ThreadUsage, Totals};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use tokio::time::Instant;

/// What the held turn tells the run decoder.
pub(crate) enum TurnUpdate {
    Thread { id: String, model: String },
    /// The model that answers from now on. None is one the catalog does not list.
    Rerouted(Option<String>),
    Started,
    Usage(RunUsage),
    Answered(Option<String>),
    Failed(Failure),
}

/// A request the route sends while the prompt is held.
pub(crate) struct Call(pub(crate) &'static str, pub(crate) Value);

/// What was outstanding when Codex rejected a request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rejected {
    Startup,
    Thread,
    Preparing,
    Turn,
}

/// The parts of a held turn that differ between the routes.
pub(crate) trait Route {
    /// Whether the run takes images as input, so that its cleanup is theirs.
    const IMAGE_INPUT: bool;
    /// Whether the model has to list image input.
    const NEEDS_IMAGES: bool = true;
    /// The longest record Codex sends on this route.
    fn record_limit(&self) -> usize;
    /// A model without image input, or without an effort to use.
    fn refused(&self, message: String) -> Failure;
    /// Codex was not ready before the hold ended.
    fn too_late(&self) -> Failure;
    /// The configuration does not route to the subscription.
    fn unrouted(&self) -> Failure {
        unverified()
    }
    /// A model catalog that cannot be read.
    fn bad_catalog(&self) -> Failure {
        Failure::protocol("Codex returned an invalid model list.")
    }
    fn rejected(&self, request: Rejected, error: &RemoteError) -> Failure;
    /// What `config/read` is asked for.
    fn config_params(&self) -> Value {
        json!({"includeLayers":false})
    }
    /// Checks of the `config/read` reply beyond the subscription route.
    fn config(&mut self, _reply: &Value) -> Result<(), Failure> {
        Ok(())
    }
    /// The request that opens the thread.
    fn open_method(&self) -> &'static str {
        "thread/start"
    }
    /// The settings of that request beyond the common ones, and the
    /// instructions that replace Codex's own, if the route has any.
    fn thread_settings(&mut self, params: &mut Value) -> Option<Cow<'static, str>>;
    /// Settings of `turn/start` beyond the prompt.
    fn turn_settings(&self, _params: &mut Value) {}
    /// Whether the opened thread is kept the way the route asked: by default
    /// not at all.
    fn kept_as_requested(&self, thread: &Value) -> bool {
        thread["ephemeral"] == true && thread["path"].is_null()
    }
    /// The token totals the thread held before this turn. None if they are
    /// not known, so that no usage is reported.
    fn usage_baseline(&self) -> Option<Totals> {
        Some(Totals::EMPTY_THREAD)
    }
    /// The route's own check of the opened thread, before the common one.
    fn attest(&self, _opened: &Value) -> Result<(), Failure> {
        Ok(())
    }
    /// A thread that does not have the requested settings.
    fn other_settings(&self) -> Failure;
    /// The first request on the opened thread.
    fn first_step(&mut self, thread: &str) -> Call;
    /// A reply to one of the route's requests. Returns the next one, if any.
    fn reply(&mut self, result: &Value) -> Result<Option<Call>, Failure>;
    /// Everything is confirmed and the prompt can follow.
    fn ready(&self) -> bool;
    /// Every notification. `released` says whether the prompt is out.
    fn notification(
        &mut self,
        thread: &str,
        method: &str,
        params: &Value,
        released: bool,
    ) -> Result<(), Failure>;
    /// Whether a record of the released turn is dropped without reading it.
    fn unread(&self, _record: &[u8]) -> bool {
        false
    }
    /// Whether a turn only counts once the prompt was written and Codex
    /// answered the request that started it.
    const CONFIRMS_DELIVERY: bool = false;
    /// Check the reply to `initialize`.
    fn initialized(&mut self, _reply: &Value) -> Result<(), Failure> {
        Ok(())
    }
    /// A request that has to be judged before the thread opens.
    fn screen(&self) -> Option<Call> {
        None
    }
    /// Judge the reply to that request.
    fn screened(&mut self, _reply: &Value) -> Result<(), Failure> {
        Ok(())
    }
    /// What a message shows that the route must never see, whenever it comes
    /// and however else it is malformed.
    fn forbidden(&self, _message: &Message) -> Option<Failure> {
        None
    }
    /// Whether the route handles this kind of item itself.
    fn takes(&self, _kind: Option<&str>) -> bool {
        false
    }
    /// An item of the released turn that the route takes. It already belongs
    /// to the turn; `finished` says whether the turn is over.
    fn item(&mut self, _method: &str, _params: &Value, _finished: bool) -> Result<(), Failure> {
        Ok(())
    }
    /// A message that is no part of the answer.
    fn side_message(&self, _item: &Value) -> bool {
        false
    }
    /// The failure of a turn error, if it names one.
    fn turn_error(&self, error: &Value) -> Option<Failure> {
        turn_failure(error)
    }
    /// The turn completed. Refuse what is still open.
    fn completed(&mut self) -> Result<(), Failure> {
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Initialize,
    Account,
    Config,
    Screen,
    Models,
    Thread,
    Preparing,
    Released,
    Finished,
    Expired,
}

pub(crate) struct HeldTurn<R> {
    pub(crate) route: R,
    /// The plan of the subscription check before this launch.
    plan: String,
    model: Option<String>,
    /// The short name the catalog of this turn resolves into `model`.
    family: Option<String>,
    effort: Option<String>,
    prompt: String,
    catalog: CodexCatalog,
    stage: Stage,
    /// The ID of the last request, while its reply is outstanding.
    pending: Option<i64>,
    last_id: i64,
    thread: String,
    turn: Option<String>,
    /// Set by the writer once the prompt is out.
    delivered: Arc<AtomicBool>,
    answer: Option<CodexTurnAnswer>,
    answer_bytes: usize,
    /// A hash of every completed side message.
    side_notes: HashMap<String, u64>,
    hasher: RandomState,
    /// None until the prompt is out, and if the baseline is not known.
    usage: Option<ThreadUsage>,
    /// A final turn error, which explains the outcome that follows it.
    turn_error: Option<Failure>,
}

impl<R: Route> HeldTurn<R> {
    pub(crate) fn new(
        plan: String,
        (model, effort): (Option<&str>, Option<&str>),
        prompt: &str,
        route: R,
    ) -> Self {
        Self {
            route,
            plan,
            model: model.map(str::to_owned),
            family: None,
            effort: effort.map(str::to_owned),
            prompt: prompt.to_owned(),
            catalog: CodexCatalog::default(),
            stage: Stage::Initialize,
            pending: Some(1),
            last_id: 1,
            thread: String::new(),
            turn: None,
            delivered: Arc::default(),
            answer: None,
            answer_bytes: 0,
            side_notes: HashMap::new(),
            hasher: RandomState::new(),
            usage: None,
            turn_error: None,
        }
    }

    /// Take the model from the catalog by its family.
    pub(crate) fn naming(mut self, family: Option<&str>) -> Self {
        self.family = family.map(str::to_owned);
        self
    }

    /// The ID a short name stood for, once the catalog has been read.
    pub(crate) fn resolved_model(&self) -> Option<&str> {
        self.family.as_ref().and(self.model.as_deref())
    }

    pub(crate) fn start() -> Vec<u8> {
        rpc(&[experimental_initialize_request(1)])
    }

    pub(crate) fn released(&self) -> bool {
        matches!(self.stage, Stage::Released | Stage::Finished)
    }

    /// The refusal that explains a stop, if the turn was not released in time.
    pub(crate) fn expiry_behind(&self, code: &str) -> Option<Failure> {
        (self.stage == Stage::Expired && code == "cancelled").then(|| self.route.too_late())
    }

    /// Give up on a turn that is still held. Returns whether the CLI has to stop.
    pub(crate) fn expire(&mut self) -> bool {
        if !self.released() {
            self.stage = Stage::Expired;
        }
        !self.released()
    }

    pub(crate) fn record(
        &mut self,
        record: &[u8],
        stop: &Stop,
        deadline: Instant,
        mut admit: impl FnMut() -> Result<(), Failure> + Send + 'static,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<Reply, Failure> {
        if stop.is_set() {
            return Err(Failure::cancelled());
        }
        check_deadline(deadline)?;
        if self.stage == Stage::Expired {
            return Err(self.route.too_late());
        }
        if self.released() && self.route.unread(record) {
            return Ok(Reply::Nothing);
        }
        let message = Message::decode(record).ok_or_else(unexpected_response)?;
        if let Some(failure) = self.route.forbidden(&message) {
            return Err(failure);
        }
        account_drift(&self.plan, &message)?;
        let reply = match message {
            Message::Notification { method, params } => {
                let params = params.unwrap_or_default();
                if method == "model/rerouted" && params["threadId"] == self.thread {
                    self.reroute(&params, publish)?;
                    return Ok(Reply::Nothing);
                }
                self.route.notification(&self.thread, &method, &params, self.released())?;
                if self.released() {
                    return self.turn_notification(&method, &params, publish);
                }
                Reply::Nothing
            }
            Message::Response { id, result } if self.answers(&id) => {
                self.pending = None;
                self.reply(&result, &mut publish)?
            }
            Message::Error { id, error } if self.answers(&id) => {
                let request = match self.stage {
                    Stage::Thread => Rejected::Thread,
                    Stage::Preparing => Rejected::Preparing,
                    Stage::Released | Stage::Finished => Rejected::Turn,
                    _ => Rejected::Startup,
                };
                // A short name fails as with an unreadable list, unless the account is why.
                if self.stage == Stage::Models && self.family.is_some() {
                    let signed_out = recognized_error(&error.message)
                        .filter(|failure| failure.code == "auth_required");
                    return Err(signed_out.unwrap_or_else(crate::rules::model_catalog::unavailable));
                }
                return Err(self.route.rejected(request, &error));
            }
            // A restricted run answers no request of the server.
            _ => return Err(unexpected_response()),
        };
        if self.stage == Stage::Preparing && self.route.ready() {
            admit()?;
            check_deadline(deadline)?;
            return Ok(self.release(admit));
        }
        Ok(reply)
    }

    /// Send the prompt, behind the gate that admits it once more.
    fn release(&mut self, admit: impl FnMut() -> Result<(), Failure> + Send + 'static) -> Reply {
        self.stage = Stage::Released;
        self.usage = self.route.usage_baseline().map(ThreadUsage::new);
        let mut params = json!({
            "threadId":self.thread, "input":[{"type":"text", "text":self.prompt}],
        });
        self.route.turn_settings(&mut params);
        let turn = self.request("turn/start", params);
        Reply::SendGuarded(rpc(&[turn]), Box::new(admit), Arc::clone(&self.delivered))
    }

    fn answers(&self, id: &RequestId) -> bool {
        self.pending.is_some_and(|pending| *id == RequestId::Number(pending))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.last_id += 1;
        self.pending = Some(self.last_id);
        request_frame(self.last_id, method, params)
    }

    /// Send the next request of the startup.
    fn advance(&mut self, stage: Stage, method: &str, params: Value) -> Reply {
        self.stage = stage;
        Reply::Send(rpc(&[self.request(method, params)]))
    }

    fn reply(
        &mut self,
        result: &Value,
        publish: &mut impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<Reply, Failure> {
        match self.stage {
            Stage::Initialize => {
                self.route.initialized(result)?;
                self.stage = Stage::Account;
                let account = self.request("account/read", json!({"refreshToken":false}));
                Ok(Reply::Send(rpc(&[initialized_notification(), account])))
            }
            Stage::Account => {
                let account = result.as_object().ok_or_else(unverified)?;
                if codex_account_plan(account)? != self.plan {
                    return Err(account_changed());
                }
                let params = self.route.config_params();
                Ok(self.advance(Stage::Config, "config/read", params))
            }
            Stage::Config if first_party_config(result) => {
                self.route.config(result)?;
                Ok(match self.route.screen() {
                    Some(Call(method, params)) => self.advance(Stage::Screen, method, params),
                    None => self.list_models(),
                })
            }
            Stage::Config => Err(self.route.unrouted()),
            Stage::Screen => {
                self.route.screened(result)?;
                Ok(self.list_models())
            }
            Stage::Models => {
                // A short name fails as on the other routes; a named ID as before.
                let next = self.catalog.page(result).map_err(|_| match &self.family {
                    Some(_) => crate::rules::model_catalog::unavailable(),
                    None => self.route.bad_catalog(),
                })?;
                if next.is_some() {
                    let params = CodexCatalog::params(next.as_deref(), true);
                    return Ok(self.advance(Stage::Models, "model/list", params));
                }
                self.start_thread()
            }
            Stage::Thread => {
                let model = self.attest(result)?;
                publish(TurnUpdate::Thread { id: self.thread.clone(), model })?;
                let Call(method, params) = self.route.first_step(&self.thread);
                Ok(self.advance(Stage::Preparing, method, params))
            }
            Stage::Preparing => Ok(match self.route.reply(result)? {
                Some(Call(method, params)) => self.advance(Stage::Preparing, method, params),
                None => Reply::Nothing,
            }),
            Stage::Released | Stage::Finished => {
                self.bind(result)?;
                Ok(Reply::Nothing)
            }
            Stage::Expired => Err(self.route.too_late()),
        }
    }

    fn list_models(&mut self) -> Reply {
        self.advance(Stage::Models, "model/list", CodexCatalog::params(None, true))
    }

    /// Codex drops images for a model without image input after it reported
    /// them as kept, so the catalog decides before anything is sent.
    fn start_thread(&mut self) -> Result<Reply, Failure> {
        if let Some(family) = &self.family {
            self.model = Some(self.catalog.resolve(family, self.effort.as_deref())?);
        }
        let row = self.catalog.input(self.model.as_deref())
            .filter(|row| !R::NEEDS_IMAGES || row.images);
        let Some(row) = row else {
            let wanted = if R::NEEDS_IMAGES { "image input for " } else { "" };
            return Err(self.route.refused(match &self.model {
                Some(model) => format!("Codex does not list {wanted}the model {model}."),
                None => format!("Codex does not list {wanted}its default model. Choose a model."),
            }));
        };
        let Some(effort) = self.effort.clone().or_else(|| row.default_effort.clone()) else {
            return Err(self.route.refused(match &self.model {
                Some(model) => format!("Codex does not list a default effort for the model {model}. Choose an effort."),
                None => "Codex does not list a default effort for its default model. Choose an effort.".to_owned(),
            }));
        };
        let model = row.model.clone();
        let mut params = json!({
            "ephemeral":true, "environments":[], "sandbox":"read-only", "approvalPolicy":"never",
            "modelProvider":"openai", "model":model, "config":{"model_reasoning_effort":effort},
        });
        if let Some(instructions) = self.route.thread_settings(&mut params) {
            params["baseInstructions"] = json!(instructions);
            params["developerInstructions"] = json!(instructions);
        }
        self.model = Some(model);
        self.effort = Some(effort);
        let method = self.route.open_method();
        Ok(self.advance(Stage::Thread, method, params))
    }

    /// Bind the thread if it has the requested isolation, and return its model.
    fn attest(&mut self, opened: &Value) -> Result<String, Failure> {
        self.route.attest(opened)?;
        let thread = &opened["thread"];
        let id = thread["id"].as_str().filter(|id| !id.is_empty());
        let as_requested = self.route.kept_as_requested(thread)
            && opened["modelProvider"] == "openai"
            && opened["model"].as_str() == self.model.as_deref()
            && opened["reasoningEffort"].as_str() == self.effort.as_deref()
            && opened["approvalPolicy"] == "never"
            && opened["sandbox"]["type"] == "readOnly";
        let (Some(id), Some(model), true) = (id, &self.model, as_requested) else {
            return Err(self.route.other_settings());
        };
        self.thread = id.to_owned();
        Ok(model.clone())
    }

    /// Codex can hand a thread to another model, which also has to take images.
    fn reroute(
        &mut self,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let row = params["toModel"].as_str().and_then(|model| self.catalog.input(Some(model)));
        publish(TurnUpdate::Rerouted(row.map(|row| row.model.clone())))?;
        if !row.is_some_and(|row| !R::NEEDS_IMAGES || row.images) {
            return Err(Failure::protocol(if R::NEEDS_IMAGES {
                "Codex switched to a model that is not listed with image input."
            } else {
                "Codex switched to a model that is not listed."
            }));
        }
        Ok(())
    }

    /// Bind the only turn of the thread, named by the reply or by its start.
    fn bind(&mut self, value: &Value) -> Result<(), Failure> {
        let id = turn_id(value).map_err(Error::into_failure)?;
        match &self.turn {
            Some(turn) if turn == id => {}
            Some(_) => return Err(other_turn()),
            None => {
                self.answer = Some(CodexTurnAnswer::new(&self.thread, id)?);
                self.turn = Some(id.to_owned());
            }
        }
        Ok(())
    }

    fn turn_notification(
        &mut self,
        method: &str,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<Reply, Failure> {
        let in_turn = params["threadId"] == self.thread
            && self.turn.as_ref().is_some_and(|turn| params["turnId"] == *turn);
        match method {
            "turn/started" => {
                if params["threadId"] != self.thread {
                    return Err(other_turn());
                }
                self.bind(params)?;
                publish(TurnUpdate::Started)?;
            }
            "item/started" | "item/completed" => self.item(method, params)?,
            "thread/tokenUsage/updated" if in_turn => {
                let totals = Totals::app_server(params);
                if let Some(usage) = self.usage.as_mut().and_then(|usage| usage.observe(totals)) {
                    publish(TurnUpdate::Usage(usage.current))?;
                }
            }
            "error" if in_turn && params["willRetry"] == false => {
                let failure = self.route.turn_error(&params["error"]).unwrap_or_else(turn_failed);
                self.turn_error.get_or_insert(failure);
            }
            "turn/completed" => return self.complete(params, publish),
            _ => {}
        }
        Ok(Reply::Nothing)
    }

    /// Codex still reports a compacted turn as completed, so the item decides.
    /// Every item belongs to this turn before anything else looks at it.
    fn item(&mut self, method: &str, params: &Value) -> Result<(), Failure> {
        let kind = params["item"]["type"].as_str();
        let taken = self.route.takes(kind);
        if !taken {
            match kind {
                Some("userMessage" | "reasoning" | "agentMessage" | "hookPrompt") => {}
                Some("contextCompaction") => {
                    return Err(Failure::protocol(
                        "Codex compacted the conversation, which can drop the images.",
                    ));
                }
                _ => {
                    return Err(foreign_tool());
                }
            }
        }
        let finished = self.stage == Stage::Finished;
        let answer = self.answer.as_mut().ok_or_else(unexpected_response)?;
        // A side message is bound like any item, but not as answer text.
        let side = self.route.side_message(&params["item"]);
        let replay = if side {
            let mut note = params.clone();
            note["item"]["type"] = json!("sideMessage");
            answer.observe(method, &note, finished)?
        } else {
            answer.observe(method, params, finished)?
        };
        if taken {
            return self.route.item(method, params, finished);
        }
        if side {
            return self.side_note(method, params, finished);
        }
        if kind == Some("agentMessage") && !replay {
            let bytes = params["item"]["text"].as_str().map_or(0, str::len);
            check_answer_bytes(bytes, MAX_ANSWER_BYTES - self.answer_bytes)?;
            self.answer_bytes += bytes;
        }
        if kind == Some("hookPrompt")
            && let Some(turn) = &self.turn
        {
            // A managed stop hook continues the turn, so its last answer counts.
            self.answer = Some(CodexTurnAnswer::new(&self.thread, turn)?);
        }
        Ok(())
    }

    /// The answer ledger does not tell a repeated side message from a new one,
    /// so after the turn only an identical completion is accepted.
    fn side_note(&mut self, method: &str, params: &Value, finished: bool) -> Result<(), Failure> {
        let id = params["item"]["id"].as_str().filter(|id| !id.is_empty())
            .ok_or_else(|| Failure::protocol("Codex sent a message without an ID."))?;
        let seen = self.hasher.hash_one(params["item"].to_string());
        let completed = method == "item/completed";
        if finished && !(completed && self.side_notes.get(id) == Some(&seen)) {
            return Err(Failure::protocol("Codex sent a message after the turn ended."));
        }
        if completed {
            self.side_notes.insert(id.to_owned(), seen);
        }
        Ok(())
    }

    fn complete(
        &mut self,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<Reply, Failure> {
        if self.stage == Stage::Finished || params["threadId"] != self.thread {
            return Err(unexpected_response());
        }
        self.bind(params)?;
        let confirmed = self.pending.is_none() && self.delivered.load(Ordering::Acquire);
        if R::CONFIRMS_DELIVERY && !confirmed {
            return Err(unexpected_response());
        }
        let error = &params["turn"]["error"];
        let outcome = turn_outcome(params).map_err(Error::into_failure)?;
        let known = self.turn_error.take();
        self.stage = Stage::Finished;
        if outcome != "completed" || known.is_some() || !error.is_null() {
            let failure = self.route.turn_error(error).or(known).unwrap_or_else(turn_failed);
            publish(TurnUpdate::Failed(failure))?;
            return Ok(Reply::Close);
        }
        self.route.completed()?;
        let answer = self.answer.as_ref().ok_or_else(unexpected_response)?;
        let text = answer.final_text()?.map(str::to_owned);
        if let Some(usage) = self.usage.as_mut().and_then(ThreadUsage::complete) {
            publish(TurnUpdate::Usage(usage.current))?;
        }
        publish(TurnUpdate::Answered(text))?;
        Ok(Reply::Close)
    }
}
