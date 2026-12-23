//! Admission for a held Claude turn. The images go to the CLI first, in a
//! message that starts no inference. The prompt follows only after the CLI
//! replayed every image unchanged and closed that message without a model turn.

use crate::auth::guard::strict_record;
use crate::failure::Failure;
use crate::image_input::{Image, not_accepted, unsupported, validator::Media};
use crate::process::{MAX_RECORD, Reply, Stop, StopHandle, check_deadline};
use crate::providers::{Launch, Permission, Session, claude_launch, recognized_error};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::time::Instant;

/// Room for the fields the CLI adds around a replayed message.
const ENVELOPE_BYTES: usize = 65_536;
/// Time from launch until the CLI has to accept the images or report its usage.
const ACCEPTANCE_LIMIT: Duration = Duration::from_secs(30);
/// A compacted history can lose the images between acceptance and inference.
pub(crate) const NO_COMPACTION: (&str, &str) = ("DISABLE_COMPACT", "1");
#[cfg(test)]
const HELD_ID: &str = "00000000-0000-4000-8000-000000000001";
#[cfg(test)]
const TRIGGER_ID: &str = "00000000-0000-4000-8000-000000000002";

#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_ACCEPTANCE_LIMIT: Duration; }

/// The restricted launch that also replays accepted user messages.
pub(crate) fn launch(model: Option<&str>, effort: Option<&str>) -> Launch {
    let mut launch = claude_launch(
        Permission::PromptOnly,
        model,
        effort,
        "stream-json",
        Session::Ephemeral,
    );
    launch.args.push("--replay-user-messages".to_owned());
    launch
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Initialize,
    AwaitInit,
    AwaitReplay,
    AwaitHeldResult,
    /// Claude reported a failure of its own. Only its result is still read.
    Refused,
    /// The run decoder has Claude's failure, which is the outcome.
    Failed,
    Released,
    Finished,
    Expired,
}

pub(crate) struct HeldTurn {
    expected_model: &'static str,
    held_id: String,
    trigger_id: String,
    /// The image blocks, in the order the CLI has to replay them.
    blocks: Vec<Value>,
    trigger: Value,
    /// The session of the held message, which every later record must name.
    session: Value,
    stage: Stage,
    /// The turn after the release has reported its `init`.
    initialized: bool,
    trigger_replayed: bool,
    record_limit: usize,
    delivered: Arc<AtomicBool>,
}

pub(super) fn line(value: &Value) -> Vec<u8> {
    let mut line = value.to_string().into_bytes();
    line.push(b'\n');
    line
}

pub(super) fn user(id: &str, query: bool, content: &Value) -> Value {
    json!({
        "type":"user", "uuid":id, "shouldQuery":query, "client_composed":true,
        "message":{"role":"user","content":content}, "parent_tool_use_id": null,
    })
}

fn is_compaction(value: &Value) -> bool {
    value["type"] == "system"
        && (value["status"] == "compacting"
            || matches!(value["subtype"].as_str(), Some("compact_boundary" | "microcompact_boundary")))
}

/// Claude reports a rejected sign-in or request as a message with an error, a
/// failed result, or both.
fn is_native_failure(value: &Value) -> bool {
    match value["type"].as_str() {
        Some("assistant") => !value["error"].is_null(),
        Some("result") => value["is_error"] == true,
        _ => false,
    }
}

/// A record may omit the message it belongs to, but may not name another one.
fn names_other(value: &Value, id: &str) -> bool {
    let named = &value["user_message_uuid"];
    !named.is_null() && named != id
}

fn too_late() -> Failure {
    Failure::new(
        "unsupported_input",
        "Claude did not accept the images in time. The prompt was not sent.",
    )
}

fn unordered() -> Failure {
    Failure::protocol("Claude did not keep the accepted images and the prompt in one turn.")
}

impl HeldTurn {
    pub(crate) fn new(
        expected_model: &'static str,
        prompt: &str,
        images: &[Image],
        media: &[Media],
    ) -> Self {
        let mut ids = super::codec::PromptIds::default();
        Self::with_ids(expected_model, prompt, images, media, ids.next(), ids.next())
    }

    fn with_ids(
        expected_model: &'static str,
        prompt: &str,
        images: &[Image],
        media: &[Media],
        held_id: String,
        trigger_id: String,
    ) -> Self {
        let blocks: Vec<_> = images.iter().zip(media).map(|(image, media)| json!({
            "type":"image", "source":{"type":"base64", "media_type":media.mime(), "data":image.data},
        })).collect();
        let trigger = user(&trigger_id, true, &json!([{"type":"text","text":prompt}]));
        let largest = MAX_RECORD
            .max(blocks.iter().map(|block| block.to_string().len() + 1).sum())
            .max(trigger.to_string().len());
        Self {
            expected_model,
            held_id,
            trigger_id,
            blocks,
            trigger,
            session: Value::Null,
            stage: Stage::Initialize,
            initialized: false,
            trigger_replayed: false,
            record_limit: largest + ENVELOPE_BYTES,
            delivered: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn start() -> Vec<u8> {
        line(&super::codec::control("image-initialize", "initialize"))
    }

    /// The CLI replays both messages, so a record can be as long as either.
    pub(crate) fn record_limit(&self) -> usize {
        self.record_limit
    }

    pub(crate) fn released(&self) -> bool {
        matches!(self.stage, Stage::Released | Stage::Finished)
    }

    /// The refusal that explains a stop, if the images were not accepted in
    /// time. The limit can also pass while an ended CLI is cleaned up, so every
    /// other outcome keeps its own failure.
    pub(crate) fn expiry_behind(&self, code: &str) -> Option<Failure> {
        (self.stage == Stage::Expired && code == "cancelled").then(too_late)
    }

    /// The run decoder has the failure that kept the prompt back.
    pub(crate) fn failed(&self) -> bool {
        self.stage == Stage::Failed
    }

    /// Give up on a turn that is still held. Returns whether the CLI has to
    /// stop. A decoded failure stays the outcome.
    pub(crate) fn expire(&mut self) -> bool {
        if !self.released() && !self.failed() {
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
        mut provider_record: impl FnMut(&[u8]) -> Result<Reply, Failure>,
    ) -> Result<Reply, Failure> {
        if stop.is_set() {
            return Err(Failure::cancelled());
        }
        check_deadline(deadline)?;
        if self.released() {
            return self.released_record(record, provider_record);
        }
        match self.stage {
            Stage::Expired => return Err(too_late()),
            Stage::Failed => return Ok(Reply::Nothing),
            _ => (),
        }
        let value = strict_record(record, self.record_limit).map_err(|_| unsupported())?;
        if is_compaction(&value) {
            return Err(unsupported());
        }
        if !super::codec::is_activity(&value) {
            return Ok(Reply::Nothing);
        }
        if self.stage == Stage::Refused || is_native_failure(&value) {
            self.stage = Stage::Refused;
            if value["type"] != "result" {
                return Ok(Reply::Nothing);
            }
            // The run decoder classifies the failure. The prompt stays here.
            provider_record(record)?;
            self.stage = Stage::Failed;
            return Ok(Reply::Close);
        }
        match self.stage {
            Stage::Initialize => {
                self.check_ready(&value)?;
                self.stage = Stage::AwaitInit;
                Ok(Reply::Send(line(&user(&self.held_id, false, &json!(self.blocks)))))
            }
            Stage::AwaitInit => {
                self.check_init(&value)?;
                self.session = value["session_id"].clone();
                self.stage = Stage::AwaitReplay;
                Ok(Reply::Nothing)
            }
            Stage::AwaitReplay => {
                self.check_replay(&value)?;
                self.stage = Stage::AwaitHeldResult;
                Ok(Reply::Nothing)
            }
            Stage::AwaitHeldResult => {
                self.check_held_result(&value)?;
                admit()?;
                check_deadline(deadline)?;
                self.stage = Stage::Released;
                Ok(Reply::SendGuarded(
                    line(&self.trigger),
                    Box::new(admit),
                    Arc::clone(&self.delivered),
                ))
            }
            Stage::Refused | Stage::Failed | Stage::Released | Stage::Finished | Stage::Expired => {
                unreachable!("checked above")
            }
        }
    }

    /// The model the alias stands for is known before any content is sent.
    fn check_ready(&self, value: &Value) -> Result<(), Failure> {
        let response = &value["response"];
        if value["type"] == "control_response" && response["subtype"] == "error" {
            return Err(response["error"].as_str().and_then(recognized_error).unwrap_or_else(|| {
                Failure::new("provider_error", "Claude refused to start. The images and the prompt were not sent.")
            }));
        }
        let resolved: Vec<_> = response["response"]["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|model| model["value"] == "haiku")
            .map(|model| &model["resolvedModel"])
            .collect();
        let ready = value["type"] == "control_response"
            && response["request_id"] == "image-initialize"
            && response["subtype"] == "success"
            && matches!(resolved[..], [model] if model == self.expected_model);
        ready.then_some(()).ok_or_else(unsupported)
    }

    fn check_init(&self, value: &Value) -> Result<(), Failure> {
        let accepted = value["type"] == "system"
            && value["subtype"] == "init"
            && value["session_id"].as_str().is_some_and(|id| !id.is_empty())
            && value["model"] == self.expected_model
            && value["tools"] == json!([])
            && value["mcp_servers"] == json!([])
            && value["apiKeySource"] == "none";
        accepted.then_some(()).ok_or_else(unsupported)
    }

    fn is_replay(&self, value: &Value, id: &str) -> bool {
        value["type"] == "user"
            && value["isReplay"] == true
            && value["uuid"] == id
            && value["session_id"] == self.session
            && value["parent_tool_use_id"].is_null()
            && value["message"]["role"] == "user"
    }

    /// The replay shows the content after the CLI's own conversion. An image
    /// it could not read comes back as text, a resized one with other bytes.
    fn check_replay(&self, value: &Value) -> Result<(), Failure> {
        if !self.is_replay(value, &self.held_id) {
            return Err(unsupported());
        }
        let unchanged = value["message"]["content"].as_array().is_some_and(|content| {
            content.len() == self.blocks.len()
                && content.iter().zip(&self.blocks).all(|(replayed, sent)| {
                    replayed["type"] == sent["type"] && replayed["source"] == sent["source"]
                })
        });
        unchanged.then_some(()).ok_or_else(not_accepted)
    }

    /// Zero turns and zero tokens show that the held message ran no model.
    fn check_held_result(&self, value: &Value) -> Result<(), Failure> {
        let idle = value["type"] == "result"
            && value["subtype"] == "success"
            && value["is_error"] == false
            && value["session_id"] == self.session
            && !names_other(value, &self.held_id)
            && value["num_turns"] == 0
            && [
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
                "output_tokens",
            ]
            .iter()
            .all(|count| value["usage"][count] == 0);
        idle.then_some(()).ok_or_else(unsupported)
    }

    fn released_record(
        &mut self,
        record: &[u8],
        mut provider_record: impl FnMut(&[u8]) -> Result<Reply, Failure>,
    ) -> Result<Reply, Failure> {
        let value: Value = serde_json::from_slice(record).map_err(|_| unordered())?;
        if is_compaction(&value) {
            return Err(Failure::protocol(
                "Claude compacted the conversation, which can drop the images.",
            ));
        }
        let running = self.stage == Stage::Released && self.delivered.load(Ordering::Acquire);
        if !super::codec::is_activity(&value) {
            return if running { provider_record(record) } else { Ok(Reply::Nothing) };
        }
        // Nothing may run before the prompt is written or after its result.
        if !running
            || value["type"] == "control_response"
            || value["session_id"] != self.session
        {
            return Err(unordered());
        }
        if value["isReplay"] == true {
            if self.trigger_replayed
                || !self.is_replay(&value, &self.trigger_id)
                || value["message"]["content"] != self.trigger["message"]["content"]
            {
                return Err(unordered());
            }
            self.trigger_replayed = true;
            return Ok(Reply::Nothing);
        }
        if value["subtype"] == "init" {
            self.check_init(&value).map_err(|_| unordered())?;
            self.initialized = true;
        }
        if value["type"] != "result" {
            return provider_record(record);
        }
        let ran = self.initialized
            && self.trigger_replayed
            && value["num_turns"].as_u64().is_some_and(|turns| turns > 0);
        if names_other(&value, &self.trigger_id) || value["is_error"] == false && !ran {
            return Err(unordered());
        }
        provider_record(record)?;
        // The result is terminal for this isolated, one-turn process.
        self.stage = Stage::Finished;
        Ok(Reply::Close)
    }
}

/// Run a held turn under its own stop signal, so that a CLI that never gets to
/// the prompt is stopped before the run deadline. `expire` gives up on a turn
/// that is still held and returns whether it was.
pub(crate) async fn within_acceptance<T>(
    run: impl Future<Output = T>,
    expire: impl Fn() -> bool,
    hold: StopHandle,
    stop: &Stop,
) -> T {
    #[cfg(test)]
    let limit = TEST_ACCEPTANCE_LIMIT.try_with(|limit| *limit).unwrap_or(ACCEPTANCE_LIMIT);
    #[cfg(not(test))]
    let limit = ACCEPTANCE_LIMIT;
    let watch = async {
        let mut requested = tokio::time::timeout(limit, stop.wait()).await.is_ok();
        if !requested {
            requested = expire();
        }
        if !requested {
            stop.wait().await;
        }
        hold.request(stop.reason().unwrap_or(crate::process::StopReason::Cancel));
        std::future::pending::<std::convert::Infallible>().await
    };
    tokio::select! {
        biased;
        result = run => result,
        never = watch => match never {},
    }
}

/// Records as Claude Code reports a held turn and the turn it joins.
#[cfg(test)]
pub(crate) mod native {
    use serde_json::{Value, json};

    pub(crate) const MODEL: &str = "claude-haiku-synthetic";
    pub(crate) const SESSION: &str = "00000000-0000-4000-8000-0000000000aa";

    pub(crate) fn ready(model: &str) -> Value {
        json!({"type":"control_response","response":{"request_id":"image-initialize","subtype":"success",
            "response":{"models":[{"value":"default","resolvedModel":"claude-other"},
                {"value":"haiku","resolvedModel":model}]}}})
    }

    pub(crate) fn init() -> Value {
        json!({"type":"system","subtype":"init","session_id":SESSION,"model":MODEL,"tools":[],
            "mcp_servers":[],"apiKeySource":"none","permissionMode":"dontAsk"})
    }

    pub(crate) fn replay(id: Value, content: Value) -> Value {
        json!({"type":"user","uuid":id,"session_id":SESSION,"isReplay":true,"parent_tool_use_id":null,
            "message":{"role":"user","content":content}})
    }

    pub(crate) fn result(id: Value, turns: u64, text: &str) -> Value {
        json!({"type":"result","subtype":"success","is_error":false,"session_id":SESSION,"num_turns":turns,
            "result":text,"user_message_uuid":id,"usage":{"input_tokens":turns,"cache_creation_input_tokens":0,
                "cache_read_input_tokens":0,"output_tokens":turns}})
    }

    pub(crate) fn lifecycle(id: Value, state: &str) -> Value {
        json!({"type":"command_lifecycle","command_uuid":id,"state":state,"session_id":SESSION})
    }
}

#[cfg(test)]
mod tests {
    use super::native::{MODEL, SESSION, init, lifecycle, ready, replay, result};
    use super::*;
    use crate::process::{Invocation, RecordMode, run_child, start_test_spawner, stop_channel};
    use std::path::PathBuf;

    const PROMPT: &str = "  Original prompt.\nKeep this punctuation: ?!  ";
    const DATA: [&str; 3] = ["AAAA", "AAAB", "AAAC"];
    const MEDIA: [Media; 3] = [Media::Png, Media::Jpeg, Media::Png];

    fn blocks() -> Value {
        json!([
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}},
            {"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"AAAB"}},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAC"}},
        ])
    }

    fn prompt() -> Value {
        json!([{"type":"text","text":PROMPT}])
    }

    fn held_turn(images: &[Image], media: &[Media], prompt: &str) -> HeldTurn {
        HeldTurn::with_ids(MODEL, prompt, images, media, HELD_ID.to_owned(), TRIGGER_ID.to_owned())
    }

    fn sends(records: impl IntoIterator<Item = Value>) -> Vec<Value> {
        records.into_iter().map(|record| json!({"send":record})).collect()
    }

    /// The accepted images, up to and including the zero-turn result.
    fn acceptance() -> Vec<Value> {
        vec![
            lifecycle(json!(HELD_ID), "started"),
            init(),
            replay(json!(HELD_ID), blocks()),
            result(json!(HELD_ID), 0, ""),
        ]
    }

    fn start(records: Vec<Value>) -> Vec<Value> {
        let mut script = vec![
            json!({"send":{"type":"system","subtype":"ui_invalidate","event":"ui.render"}}),
            json!({"expect":{"type":"control_request","request_id":"image-initialize","request":{"subtype":"initialize"}}}),
            json!({"send":ready(MODEL)}),
            json!({"expect":user(HELD_ID, false, &blocks()), "exact":true}),
        ];
        script.extend(sends(records));
        script
    }

    fn turn(records: impl IntoIterator<Item = Value>) -> Vec<Value> {
        let mut script = start(acceptance());
        script.push(json!({"expect":user(TRIGGER_ID, true, &prompt()), "exact":true}));
        script.extend(sends(records));
        script
    }

    /// Run one scripted CLI. Returns the outcome, whether the prompt was
    /// released, and the kinds of the records the run decoder received.
    async fn drive(
        script: Vec<Value>,
        images: &[Image],
        media: &[Media],
        prompt: &str,
        admission: Option<Failure>,
    ) -> (Result<(), String>, bool, Vec<String>) {
        start_test_spawner();
        let root = crate::platform::TemporaryDirectory::new().unwrap();
        let scenario: PathBuf = root.path().join("scenario.json");
        std::fs::write(&scenario, json!({"session":{"script":script}}).to_string()).unwrap();
        let argv = [
            crate::evidence::schema_fake_cli().as_os_str().to_owned(),
            scenario.into_os_string(),
            "--print".into(),
            "--input-format".into(),
            "stream-json".into(),
        ];
        let mut held = held_turn(images, media, prompt);
        let limit = held.record_limit();
        let (_handle, stop) = stop_channel();
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut decoded = Vec::new();
        let mut on_record = |record: &[u8]| {
            let admission = admission.clone();
            held.record(
                record,
                &stop,
                deadline,
                move || admission.clone().map_or(Ok(()), Err),
                |record| {
                    let value: Value = serde_json::from_slice(record).unwrap();
                    decoded.push(value["type"].as_str().unwrap().to_owned());
                    Ok(Reply::Nothing)
                },
            )
        };
        let outcome = run_child(
            Invocation {
                argv: &argv,
                cwd: root.path(),
                input: HeldTurn::start(),
                interactive: true,
                records: RecordMode::LongJson(limit),
                label: "image-held-turn-test",
            },
            &mut on_record,
            &stop,
            deadline,
            None,
        )
        .await
        .and_then(|exit| exit.complete());
        let outcome = match outcome {
            Ok(exit) => {
                assert_eq!(exit.code, 0, "{}", exit.stderr);
                Ok(())
            }
            Err(error) => Err(error.code().unwrap_or("io").to_owned()),
        };
        (outcome, held.released(), decoded)
    }

    async fn witness(script: Vec<Value>, admission: Option<Failure>) -> (Result<(), String>, bool, Vec<String>) {
        let images = DATA.map(|data| Image { data: data.to_owned() });
        drive(script, &images, &MEDIA, PROMPT, admission).await
    }

    fn refused(code: &str, released: bool) -> (Result<(), String>, bool, Vec<String>) {
        (Err(code.to_owned()), released, Vec::new())
    }

    #[tokio::test]
    async fn native_records_release_one_ordered_turn_with_the_original_prompt() {
        let mut script = turn([
            lifecycle(json!(HELD_ID), "completed"),
            init(),
            replay(json!(TRIGGER_ID), prompt()),
            result(json!(TRIGGER_ID), 1, "Synthetic answer."),
            lifecycle(json!(TRIGGER_ID), "completed"),
        ]);
        script.push(json!({"expect_eof":true}));
        // The decoder sees the trigger's own init and result, not the held ones.
        let (outcome, released, decoded) = witness(script, None).await;
        assert_eq!((outcome, released), (Ok(()), true));
        assert_eq!(decoded, ["command_lifecycle", "system", "result"]);
    }

    #[tokio::test]
    async fn a_changed_or_unordered_acceptance_never_releases_the_prompt() {
        let changed = |edit: fn(&mut Vec<Value>)| {
            let mut records = acceptance();
            edit(&mut records);
            start(records)
        };
        let cases: [(&str, Vec<Value>); 18] = [
            ("text instead of an image", changed(|r| r[2]["message"]["content"][1] =
                json!({"type":"text","text":"[Image could not be processed]"}))),
            ("converted bytes", changed(|r| r[2]["message"]["content"][0]["source"]["data"] = json!("AAAD"))),
            ("converted type", changed(|r| r[2]["message"]["content"][0]["source"]["media_type"] = json!("image/webp"))),
            ("other order", changed(|r| r[2]["message"]["content"].as_array_mut().unwrap().swap(0, 2))),
            ("missing image", changed(|r| { r[2]["message"]["content"].as_array_mut().unwrap().pop(); })),
            ("extra block", changed(|r| r[2]["message"]["content"].as_array_mut().unwrap()
                .push(json!({"type":"text","text":"Extra."})))),
            ("replay of another message", changed(|r| r[2]["uuid"] = json!(TRIGGER_ID))),
            ("not a replay", changed(|r| r[2]["isReplay"] = json!(false))),
            ("other model", changed(|r| r[1]["model"] = json!("claude-sonnet-synthetic"))),
            ("tools", changed(|r| r[1]["tools"] = json!(["Read"]))),
            ("api key", changed(|r| r[1]["apiKeySource"] = json!("ANTHROPIC_API_KEY"))),
            ("result of another session", changed(|r| r[3]["session_id"] = json!("other"))),
            ("result of another message", changed(|r| r[3]["user_message_uuid"] = json!(TRIGGER_ID))),
            ("a model turn", changed(|r| r[3]["num_turns"] = json!(1))),
            ("used tokens", changed(|r| r[3]["usage"]["output_tokens"] = json!(1))),
            ("premature answer", changed(|r| r.insert(3, json!({"type":"assistant","session_id":SESSION,
                "message":{"model":MODEL,"content":[{"type":"text","text":"Early."}]}})))),
            ("compaction", changed(|r| r.insert(3, json!({"type":"system","subtype":"compact_boundary",
                "session_id":SESSION})))),
            ("partial compaction", changed(|r| r.insert(3, json!({"type":"system",
                "subtype":"microcompact_boundary","session_id":SESSION})))),
        ];
        for (name, script) in cases {
            assert_eq!(witness(script, None).await, refused("unsupported_input", false), "{name}");
        }
        let mut other_model = start(Vec::new());
        other_model[2] = json!({"send":ready("claude-sonnet-synthetic")});
        assert_eq!(witness(other_model, None).await, refused("unsupported_input", false));
    }

    #[tokio::test]
    async fn an_exit_during_the_hold_and_an_expired_guard_send_no_prompt() {
        let mut exits = start(Vec::new());
        exits.push(json!({"exit":0}));
        assert_eq!(witness(exits, None).await, (Ok(()), false, Vec::new()));
        let expired = Failure::new("usage_unavailable", "Synthetic quota expiry.");
        assert_eq!(
            witness(start(acceptance()), Some(expired)).await,
            refused("usage_unavailable", false)
        );
    }

    #[tokio::test]
    async fn an_unordered_turn_after_the_release_fails() {
        let answer = || result(json!(TRIGGER_ID), 1, "Synthetic answer.");
        let started = |last: Vec<Value>| [vec![init(), replay(json!(TRIGGER_ID), prompt())], last].concat();
        let cases: [(&str, Vec<Value>); 10] = [
            ("no init", vec![replay(json!(TRIGGER_ID), prompt()), answer()]),
            ("no prompt replay", vec![init(), answer()]),
            ("partial compaction", started(vec![json!({"type":"system","subtype":"microcompact_boundary",
                "session_id":SESSION}), answer()])),
            ("second prompt replay", vec![replay(json!(TRIGGER_ID), prompt()), replay(json!(TRIGGER_ID), prompt())]),
            ("changed prompt", vec![replay(json!(TRIGGER_ID), json!([{"type":"text","text":"Other."}]))]),
            ("late image replay", vec![replay(json!(HELD_ID), blocks())]),
            ("held result as the answer", started(vec![result(json!(HELD_ID), 1, "Synthetic answer.")])),
            ("success without a turn", started(vec![result(json!(TRIGGER_ID), 0, "Synthetic answer.")])),
            ("compaction", vec![json!({"type":"system","subtype":"status","status":"compacting","session_id":SESSION})]),
            ("second result", started(vec![answer(), answer()])),
        ];
        for (name, records) in cases {
            let (outcome, released, _) = witness(turn(records), None).await;
            assert_eq!((outcome, released), (Err("protocol_error".to_owned()), true), "{name}");
        }
    }

    #[tokio::test]
    async fn a_limit_that_passes_during_cleanup_keeps_the_first_outcome() {
        let image = Image { data: DATA[0].to_owned() };
        for (outcome, expected) in [("timeout", None), ("cancelled", Some("unsupported_input"))] {
            let held = std::sync::Mutex::new(held_turn(std::slice::from_ref(&image), &MEDIA[..1], PROMPT));
            let (hold, held_stop) = stop_channel();
            let (_handle, stop) = stop_channel();
            // The child has its outcome, and its cleanup lasts until the limit stops it.
            let cleanup = async {
                held_stop.wait().await;
                outcome
            };
            let outcome = TEST_ACCEPTANCE_LIMIT
                .scope(Duration::ZERO, within_acceptance(
                    cleanup, || held.lock().unwrap().expire(), hold, &stop,
                ))
                .await;
            let explained = held.lock().unwrap().expiry_behind(outcome);
            assert_eq!(explained.map(|failure| failure.code), expected);
        }
    }

    fn refusal(held: &mut HeldTurn) -> Result<Reply, Failure> {
        let (_handle, stop) = stop_channel();
        let mut refused = result(Value::Null, 0, "Synthetic sign-in failure.");
        refused["is_error"] = json!(true);
        held.record(
            refused.to_string().as_bytes(), &stop, Instant::now() + Duration::from_secs(30),
            || Ok(()), |_| Ok(Reply::Nothing),
        )
    }

    #[test]
    fn a_failure_after_the_expiry_keeps_the_expiry() {
        let image = Image { data: DATA[0].to_owned() };
        let mut held = held_turn(std::slice::from_ref(&image), &MEDIA[..1], PROMPT);
        assert!(held.expire());
        assert_eq!(refusal(&mut held).err().unwrap().code, "unsupported_input");
        assert_eq!(held.expiry_behind("cancelled").unwrap().code, "unsupported_input");
    }

    #[test]
    fn an_expiry_after_a_decoded_failure_keeps_the_failure() {
        let image = Image { data: DATA[0].to_owned() };
        let mut held = held_turn(std::slice::from_ref(&image), &MEDIA[..1], PROMPT);
        assert!(matches!(refusal(&mut held), Ok(Reply::Close)));
        assert!(held.expire());
        assert!(held.failed() && held.expiry_behind("cancelled").is_none());
    }

    #[tokio::test]
    async fn the_largest_attachments_and_an_escaped_prompt_fit_their_replays() {
        // 1.5 MiB of base64, and a prompt whose JSON form is six times longer.
        let images = [1_398_100, 174_764].map(|size| Image { data: "A".repeat(size) });
        let media = [Media::Png, Media::Png];
        let long = "\u{1}".repeat(300_000);
        let held = held_turn(&images, &media, &long);
        let mut acceptance = acceptance();
        acceptance[2] = replay(json!(HELD_ID), json!(held.blocks));
        let mut script = start(acceptance);
        script[3] = json!({"expect":{"type":"user","uuid":HELD_ID}});
        script.push(json!({"expect":{"type":"user","uuid":TRIGGER_ID}}));
        script.extend(sends([
            init(),
            replay(json!(TRIGGER_ID), json!([{"type":"text","text":long}])),
            result(json!(TRIGGER_ID), 1, "Synthetic answer."),
        ]));
        let (outcome, released, _) = drive(script, &images, &media, &long, None).await;
        assert_eq!((outcome, released), (Ok(()), true));
    }
}
