//! Admission for a held Codex turn. The images go into an isolated thread
//! first, without a turn. The prompt follows only after Codex reported that it
//! recorded every image for the model.

use super::adapter::remote_failure;
use super::held::{Call, HeldTurn, Rejected, Route};
use super::rpc::RemoteError;
use crate::base::failure::Failure;
use crate::run::image_input::{Image, refused, validator::Media};
use crate::providers::session_events::PromptIds;
use crate::providers::{
    CODEX_HOOKS_DISABLED, CODEX_SUBAGENTS_DISABLED, Launch, codex_app_server_stdio, codex_config_settings,
    codex_private_settings, config_args, recognized_error,
};
use serde_json::{Value, json};
use std::borrow::Cow;

/// Codex reports the recorded images in one record.
pub(crate) const RECORD_LIMIT: usize = crate::session::transport::MAX_LINE_BYTES;
/// An isolated thread needs instructions of its own.
const INSTRUCTIONS: &str = "Answer the user's request. No tools are available.";
/// App Server loads the user's configuration, which `codex exec` can ignore.
/// These values keep Codex's own defaults over a user value that breaks an
/// image run. A Codex that does not know one of them ignores it. Image
/// generation with templates also has Codex report them back.
pub(super) const IMAGE_PINS: [&str; 3] = [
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

/// The images of one run, which go into the thread before the prompt.
pub(crate) struct Images {
    /// The base64 payloads, in the order Codex has to keep them.
    payloads: Vec<String>,
    /// The images as one user message.
    message: Value,
    injected: bool,
    injection_confirmed: bool,
    images_kept: bool,
}

fn not_kept() -> Failure {
    refused("Codex did not keep every image. The prompt was not sent.")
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

/// The held turn of one image run.
pub(crate) fn held_turn(
    plan: String,
    selection: (Option<&str>, Option<&str>),
    prompt: &str,
    images: &[Image],
    media: &[Media],
) -> HeldTurn<Images> {
    HeldTurn::new(plan, selection, prompt, Images::new(images, media))
}

impl Images {
    /// The checked `images`, in the order of the request.
    pub(super) fn new(images: &[Image], media: &[Media]) -> Self {
        let parts: Vec<_> = images.iter().zip(media).map(|(image, media)| json!({
            "type":"input_image", "image_url":format!("data:{};base64,{}", media.mime(), image.data),
        })).collect();
        let id = format!("msg_{}", PromptIds::default().next());
        Self {
            payloads: images.iter().map(|image| image.data.clone()).collect(),
            message: json!({"type":"message", "role":"user", "id":id, "content":parts}),
            injected: false,
            injection_confirmed: false,
            images_kept: false,
        }
    }

    pub(super) fn count(&self) -> usize {
        self.payloads.len()
    }
}

impl Route for Images {
    const IMAGE_INPUT: bool = true;

    fn record_limit(&self) -> usize {
        RECORD_LIMIT
    }

    fn refused(&self, message: String) -> Failure {
        refused(message)
    }

    fn too_late(&self) -> Failure {
        refused(if self.injected {
            "Codex did not confirm the images in time. The prompt was not sent."
        } else {
            "Codex was not ready in time. The images and the prompt were not sent."
        })
    }

    fn rejected(&self, request: Rejected, error: &RemoteError) -> Failure {
        match request {
            Rejected::Thread => recognized_error(&error.message).unwrap_or_else(|| {
                refused("Codex refused the isolated session. Check the Codex configuration.")
            }),
            Rejected::Preparing => recognized_error(&error.message)
                .filter(|failure| matches!(failure.code, "auth_required" | "quota_exceeded"))
                .unwrap_or_else(not_kept),
            Rejected::Startup | Rejected::Turn => remote_failure(error, None),
        }
    }

    fn thread_settings(&mut self, params: &mut Value) -> Option<Cow<'static, str>> {
        params["isolatedDynamicTools"] = json!(true);
        params["experimentalRawEvents"] = json!(true);
        params["serviceTier"] = Value::Null;
        Some(INSTRUCTIONS.into())
    }

    fn attest(&self, opened: &Value) -> Result<(), Failure> {
        if opened["isolatedDynamicTools"] != true {
            return Err(refused("This Codex version cannot confirm images. Update Codex."));
        }
        Ok(())
    }

    fn other_settings(&self) -> Failure {
        Failure::protocol("Codex opened the image session with other settings.")
    }

    fn first_step(&mut self, thread: &str) -> Call {
        self.injected = true;
        Call("thread/inject_items", json!({"threadId":thread, "items":[self.message]}))
    }

    fn reply(&mut self, _: &Value) -> Result<Option<Call>, Failure> {
        self.injection_confirmed = true;
        Ok(None)
    }

    fn ready(&self) -> bool {
        self.injection_confirmed && self.images_kept
    }

    /// Raw items also carry instructions, so only the images are looked at.
    fn notification(
        &mut self,
        thread: &str,
        method: &str,
        params: &Value,
        released: bool,
    ) -> Result<(), Failure> {
        if released {
            return Ok(());
        }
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
        let ours = params["threadId"] == thread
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
}

impl Images {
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
}
