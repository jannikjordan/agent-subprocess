//! Admission for a held Codex turn. The images go into an isolated thread
//! first, without a turn. The prompt follows only after Codex reported that it
//! recorded every image for the model.

use super::adapter::{
    account_changed, account_drift, remote_failure, turn_failure, turn_id, turn_outcome,
    unexpected_response,
};
use super::rpc::{
    Message, RemoteError, RequestId, experimental_initialize_request, initialized_notification,
    request_frame,
};
use crate::auth::{codex_account_plan, guard::first_party_config, rpc, unverified};
use crate::failure::{Error, Failure};
use crate::image_input::{Image, refused, validator::Media};
use crate::model_catalog::CodexCatalog;
use crate::operation::{MAX_ANSWER_BYTES, check_answer_bytes};
use crate::process::{Reply, Stop, check_deadline};
use crate::providers::session_events::PromptIds;
use crate::providers::{
    CODEX_HOOKS_DISABLED, CODEX_SUBAGENTS_DISABLED, CodexTurnAnswer, Launch, codex_app_server_stdio, codex_config_settings,
    codex_private_settings, config_args, recognized_error,
};
use crate::run_usage::{RunUsage, ThreadUsage, Totals};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::AtomicBool};
use tokio::time::Instant;

/// Codex reports the recorded images in one record.
pub(crate) const RECORD_LIMIT: usize = crate::session::transport::MAX_LINE_BYTES;
/// An isolated thread needs instructions of its own.
const INSTRUCTIONS: &str = "Answer the user's request. No tools are available.";
/// App Server loads the user's configuration, which `codex exec` can ignore.
/// These values keep Codex's own defaults over a user value that breaks an
/// image run. A Codex that does not know one of them ignores it.
const IMAGE_PINS: [&str; 3] = [
    // `false` turns small stills into records of many megabytes.
    "features.unified_image_budget=true",
    // A low limit compacts, and can lose, the images before the prompt. Codex
    // caps this value at its own limit for the model.
    "model_auto_compact_token_limit=1000000000",
    // A compaction after the answer would fail the run.
    "model_post_turn_compact_threshold_percent=0",
];

/// The App Server launch in the private folder `cwd`. The isolated thread
/// allows no hooks but managed ones, and those fail with the hooks pin.
pub(crate) fn launch(cwd: &str) -> Launch {
    let mut extra = codex_private_settings(cwd).to_vec();
    extra.extend(IMAGE_PINS.map(str::to_owned));
    extra.extend(CODEX_SUBAGENTS_DISABLED.map(str::to_owned));
    let settings = codex_config_settings(cwd, &extra).filter(|setting| setting != CODEX_HOOKS_DISABLED);
    codex_app_server_stdio(config_args(settings))
}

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Initialize,
    Account,
    Config,
    Models,
    Thread,
    AwaitImages,
    Released,
    Finished,
    Expired,
}

pub(crate) struct HeldTurn {
    /// The plan of the subscription check before this launch.
    plan: String,
    model: Option<String>,
    effort: Option<String>,
    prompt: String,
    /// The base64 payloads, in the order Codex has to keep them.
    payloads: Vec<String>,
    /// The images as one user message.
    message: Value,
    catalog: CodexCatalog,
    stage: Stage,
    /// The ID of the last request, while its reply is outstanding.
    pending: Option<i64>,
    last_id: i64,
    injected: bool,
    injection_confirmed: bool,
    images_kept: bool,
    thread: String,
    turn: Option<String>,
    answer: Option<CodexTurnAnswer>,
    answer_bytes: usize,
    usage: ThreadUsage,
    /// A final turn error, which explains the outcome that follows it.
    turn_error: Option<Failure>,
}

fn not_kept() -> Failure {
    refused("Codex did not keep every image. The prompt was not sent.")
}

fn turn_failed() -> Failure {
    Failure::new("provider_error", "Codex reported a failed turn.")
}

/// The payload of an inline image. Codex can still replace a referenced file.
fn inline_payload(part: &Value) -> Option<&str> {
    let (header, payload) = part["image_url"].as_str()?.split_once(',')?;
    (part["type"] == "input_image"
        && part["file_id"].is_null()
        && header.starts_with("data:image/")
        && !payload.is_empty())
    .then_some(payload)
}

impl HeldTurn {
    pub(crate) fn new(
        plan: String,
        (model, effort): (Option<&str>, Option<&str>),
        prompt: &str,
        images: &[Image],
        media: &[Media],
    ) -> Self {
        let parts: Vec<_> = images.iter().zip(media).map(|(image, media)| json!({
            "type":"input_image", "image_url":format!("data:{};base64,{}", media.mime(), image.data),
        })).collect();
        let id = format!("msg_{}", PromptIds::default().next());
        Self {
            plan,
            model: model.map(str::to_owned),
            effort: effort.map(str::to_owned),
            prompt: prompt.to_owned(),
            payloads: images.iter().map(|image| image.data.clone()).collect(),
            message: json!({"type":"message", "role":"user", "id":id, "content":parts}),
            catalog: CodexCatalog::default(),
            stage: Stage::Initialize,
            pending: Some(1),
            last_id: 1,
            injected: false,
            injection_confirmed: false,
            images_kept: false,
            thread: String::new(),
            turn: None,
            answer: None,
            answer_bytes: 0,
            usage: ThreadUsage::new(Totals::EMPTY_THREAD),
            turn_error: None,
        }
    }

    pub(crate) fn start() -> Vec<u8> {
        rpc(&[experimental_initialize_request(1)])
    }

    pub(crate) fn released(&self) -> bool {
        matches!(self.stage, Stage::Released | Stage::Finished)
    }

    fn too_late(&self) -> Failure {
        refused(if self.injected {
            "Codex did not confirm the images in time. The prompt was not sent."
        } else {
            "Codex was not ready in time. The images and the prompt were not sent."
        })
    }

    /// The refusal that explains a stop, if the images were not kept in time.
    pub(crate) fn expiry_behind(&self, code: &str) -> Option<Failure> {
        (self.stage == Stage::Expired && code == "cancelled").then(|| self.too_late())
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
            return Err(self.too_late());
        }
        let message = Message::decode(record).ok_or_else(unexpected_response)?;
        account_drift(&self.plan, &message)?;
        let reply = match message {
            Message::Notification { method, params } => {
                let params = params.unwrap_or_default();
                if method == "model/rerouted" && params["threadId"] == self.thread {
                    self.reroute(&params, publish)?;
                    return Ok(Reply::Nothing);
                }
                if self.released() {
                    return self.turn_notification(&method, &params, publish);
                }
                self.held_notification(&method, &params)?;
                Reply::Nothing
            }
            Message::Response { id, result } if self.answers(&id) => {
                self.pending = None;
                self.reply(&result, &mut publish)?
            }
            Message::Error { id, error } if self.answers(&id) => return Err(self.rejected(&error)),
            // A restricted run answers no request of the server.
            _ => return Err(unexpected_response()),
        };
        if self.stage == Stage::AwaitImages && self.injection_confirmed && self.images_kept {
            admit()?;
            check_deadline(deadline)?;
            self.stage = Stage::Released;
            let turn = self.request("turn/start", json!({
                "threadId":self.thread, "input":[{"type":"text", "text":self.prompt}],
            }));
            return Ok(Reply::SendGuarded(rpc(&[turn]), Box::new(admit), Arc::new(AtomicBool::new(false))));
        }
        Ok(reply)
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
                self.stage = Stage::Account;
                let account = self.request("account/read", json!({"refreshToken":false}));
                Ok(Reply::Send(rpc(&[initialized_notification(), account])))
            }
            Stage::Account => {
                let account = result.as_object().ok_or_else(unverified)?;
                if codex_account_plan(account)? != self.plan {
                    return Err(account_changed());
                }
                Ok(self.advance(Stage::Config, "config/read", json!({"includeLayers":false})))
            }
            Stage::Config if first_party_config(result) => {
                Ok(self.advance(Stage::Models, "model/list", CodexCatalog::params(None, true)))
            }
            Stage::Config => Err(unverified()),
            Stage::Models => {
                let next = self.catalog.page(result)
                    .map_err(|_| Failure::protocol("Codex returned an invalid model list."))?;
                if next.is_some() {
                    let params = CodexCatalog::params(next.as_deref(), true);
                    return Ok(self.advance(Stage::Models, "model/list", params));
                }
                self.start_thread()
            }
            Stage::Thread => {
                let model = self.attest(result)?;
                publish(TurnUpdate::Thread { id: self.thread.clone(), model })?;
                self.injected = true;
                let params = json!({"threadId":self.thread, "items":[self.message]});
                Ok(self.advance(Stage::AwaitImages, "thread/inject_items", params))
            }
            Stage::AwaitImages => {
                self.injection_confirmed = true;
                Ok(Reply::Nothing)
            }
            Stage::Released | Stage::Finished => {
                self.bind(result)?;
                Ok(Reply::Nothing)
            }
            Stage::Expired => Err(self.too_late()),
        }
    }

    /// Codex drops images for a model without image input after it reported
    /// them as kept, so the catalog decides before anything is sent.
    fn start_thread(&mut self) -> Result<Reply, Failure> {
        let Some(row) = self.catalog.input(self.model.as_deref()).filter(|row| row.images) else {
            return Err(refused(match &self.model {
                Some(model) => format!("Codex does not list image input for the model {model}."),
                None => "Codex does not list image input for its default model. Choose a model.".to_owned(),
            }));
        };
        let Some(effort) = self.effort.clone().or_else(|| row.default_effort.clone()) else {
            return Err(refused(match &self.model {
                Some(model) => format!("Codex does not list a default effort for the model {model}. Choose an effort."),
                None => "Codex does not list a default effort for its default model. Choose an effort.".to_owned(),
            }));
        };
        let model = row.model.clone();
        let params = json!({
            "ephemeral":true, "isolatedDynamicTools":true, "environments":[],
            "experimentalRawEvents":true, "sandbox":"read-only", "approvalPolicy":"never",
            "modelProvider":"openai", "model":model, "config":{"model_reasoning_effort":effort},
            "serviceTier":null, "baseInstructions":INSTRUCTIONS, "developerInstructions":INSTRUCTIONS,
        });
        self.model = Some(model);
        self.effort = Some(effort);
        Ok(self.advance(Stage::Thread, "thread/start", params))
    }

    /// Bind the thread if it has the requested isolation, and return its model.
    fn attest(&mut self, opened: &Value) -> Result<String, Failure> {
        if opened["isolatedDynamicTools"] != true {
            return Err(refused("This Codex version cannot confirm images. Update Codex."));
        }
        let thread = &opened["thread"];
        let id = thread["id"].as_str().filter(|id| !id.is_empty());
        let as_requested = thread["ephemeral"] == true
            && thread["path"].is_null()
            && opened["modelProvider"] == "openai"
            && opened["model"].as_str() == self.model.as_deref()
            && opened["reasoningEffort"].as_str() == self.effort.as_deref()
            && opened["approvalPolicy"] == "never"
            && opened["sandbox"]["type"] == "readOnly";
        let (Some(id), Some(model), true) = (id, &self.model, as_requested) else {
            return Err(Failure::protocol("Codex opened the image session with other settings."));
        };
        self.thread = id.to_owned();
        Ok(model.clone())
    }

    fn rejected(&self, error: &RemoteError) -> Failure {
        match self.stage {
            Stage::Thread => recognized_error(&error.message).unwrap_or_else(|| {
                refused("Codex refused the isolated session. Check the Codex configuration.")
            }),
            Stage::AwaitImages => recognized_error(&error.message)
                .filter(|failure| matches!(failure.code, "auth_required" | "quota_exceeded"))
                .unwrap_or_else(not_kept),
            _ => remote_failure(error, None),
        }
    }

    /// Codex can hand a thread to another model, which also has to take images.
    fn reroute(
        &mut self,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let row = params["toModel"].as_str().and_then(|model| self.catalog.input(Some(model)));
        publish(TurnUpdate::Rerouted(row.map(|row| row.model.clone())))?;
        if !row.is_some_and(|row| row.images) {
            return Err(Failure::protocol(
                "Codex switched to a model that is not listed with image input.",
            ));
        }
        Ok(())
    }

    /// Raw items also carry instructions, so only the images are looked at.
    fn held_notification(&mut self, method: &str, params: &Value) -> Result<(), Failure> {
        match method {
            "turn/started" => {
                return Err(refused("Codex started a turn before it confirmed the images."));
            }
            "item/started" | "item/completed" if params["item"]["type"] == "contextCompaction" => {
                return Err(not_kept());
            }
            "rawResponseItem/completed" => {}
            _ => return Ok(()),
        }
        let item = &params["item"];
        let ours = params["threadId"] == self.thread
            && item["type"] == "message"
            && item["role"] == "user"
            && item["id"] == self.message["id"];
        if !ours {
            return Ok(());
        }
        if self.images_kept || !self.keeps_images(&item["content"]) {
            return Err(not_kept());
        }
        self.images_kept = true;
        Ok(())
    }

    /// Codex replaces an image it cannot use with text in its place, and can
    /// return another encoding. Only the bytes of another image show a swap.
    fn keeps_images(&self, content: &Value) -> bool {
        content.as_array().is_some_and(|parts| {
            parts.len() == self.payloads.len()
                && parts.iter().zip(&self.payloads).all(|(part, sent)| {
                    inline_payload(part).is_some_and(|kept| {
                        kept == sent || !self.payloads.iter().any(|other| kept == other)
                    })
                })
        })
    }

    /// Bind the only turn of the thread, named by the reply or by its start.
    fn bind(&mut self, value: &Value) -> Result<(), Failure> {
        let id = turn_id(value).map_err(Error::into_failure)?;
        match &self.turn {
            Some(turn) if turn == id => {}
            Some(_) => return Err(Failure::protocol("Codex started another turn.")),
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
                self.bind(params)?;
                publish(TurnUpdate::Started)?;
            }
            "item/started" | "item/completed" => self.item(method, params)?,
            "thread/tokenUsage/updated" if in_turn => {
                if let Some(usage) = self.usage.observe(Totals::app_server(params)) {
                    publish(TurnUpdate::Usage(usage.current))?;
                }
            }
            "error" if in_turn && params["willRetry"] == false => {
                self.turn_error.get_or_insert_with(|| turn_failure(&params["error"]).unwrap_or_else(turn_failed));
            }
            "turn/completed" => return self.complete(params, publish),
            _ => {}
        }
        Ok(Reply::Nothing)
    }

    /// Codex still reports a compacted turn as completed, so the item decides.
    fn item(&mut self, method: &str, params: &Value) -> Result<(), Failure> {
        let kind = params["item"]["type"].as_str();
        match kind {
            Some("userMessage" | "reasoning" | "agentMessage" | "hookPrompt") => {}
            Some("contextCompaction") => {
                return Err(Failure::protocol(
                    "Codex compacted the conversation, which can drop the images.",
                ));
            }
            _ => {
                return Err(Failure::new(
                    "permission_denied",
                    "Codex used a tool outside the requested profile.",
                ));
            }
        }
        let answer = self.answer.as_mut().ok_or_else(unexpected_response)?;
        let replay = answer.observe(method, params, self.stage == Stage::Finished)?;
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

    fn complete(
        &mut self,
        params: &Value,
        mut publish: impl FnMut(TurnUpdate) -> Result<(), Failure>,
    ) -> Result<Reply, Failure> {
        if self.stage == Stage::Finished || params["threadId"] != self.thread {
            return Err(unexpected_response());
        }
        self.bind(params)?;
        let error = &params["turn"]["error"];
        let outcome = turn_outcome(params).map_err(Error::into_failure)?;
        let known = self.turn_error.take();
        self.stage = Stage::Finished;
        if outcome != "completed" || known.is_some() || !error.is_null() {
            publish(TurnUpdate::Failed(turn_failure(error).or(known).unwrap_or_else(turn_failed)))?;
            return Ok(Reply::Close);
        }
        let answer = self.answer.as_ref().ok_or_else(unexpected_response)?;
        let text = answer.final_text()?.map(str::to_owned);
        if let Some(usage) = self.usage.complete() {
            publish(TurnUpdate::Usage(usage.current))?;
        }
        publish(TurnUpdate::Answered(text))?;
        Ok(Reply::Close)
    }
}
