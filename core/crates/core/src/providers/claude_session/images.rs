//! Admission for a held Claude turn. The receipt format requires a live
//! witness before any platform can enable this route.

use crate::auth::guard::strict_record;
use crate::failure::Failure;
use crate::image_input::{Image, unsupported, validator::Media};
use crate::process::{Reply, Stop, check_deadline};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::time::Instant;

const MAX_RECEIPT_BYTES: usize = 65_536;
#[cfg(test)]
const HELD_ID: &str = "00000000-0000-4000-8000-000000000001";
#[cfg(test)]
const TRIGGER_ID: &str = "00000000-0000-4000-8000-000000000002";

/// Native proof must come from the qualified CLI, after conversion.
pub(crate) trait ImageProof: Sync {
    fn ready(&self, frame: &Value, model: &str) -> bool;
    fn accepted(&self, frame: &Value, held_id: &str, model: &str, blocks: &Value) -> bool;
}

/// No native proof adapter has passed the live qualification.
pub(crate) fn native_proof() -> Option<&'static dyn ImageProof> {
    None
}

enum Stage {
    Initialize,
    AwaitAcceptance,
    Released,
    Finished,
}

pub(crate) struct HeldTurn<'a> {
    expected_model: &'static str,
    proof: &'static dyn ImageProof,
    accepted_blocks: Value,
    held_id: String,
    trigger_id: String,
    prompt: &'a str,
    images: &'a [Image],
    media: &'a [Media],
    stage: Stage,
    delivered: Arc<AtomicBool>,
}

fn line(value: Value) -> Vec<u8> {
    let mut line = value.to_string().into_bytes();
    line.push(b'\n');
    line
}

fn user(id: &str, query: bool, content: Value) -> Value {
    json!({
        "type":"user", "uuid":id, "shouldQuery":query, "client_composed":true,
        "message":{"role":"user","content":content}, "parent_tool_use_id": null,
    })
}

impl<'a> HeldTurn<'a> {
    pub(crate) fn new(
        expected_model: &'static str,
        proof: &'static dyn ImageProof,
        prompt: &'a str,
        images: &'a [Image],
        media: &'a [Media],
    ) -> Result<Self, Failure> {
        let accepted_blocks: Option<Vec<_>> = images
            .iter()
            .zip(media)
            .enumerate()
            .map(|(index, (image, media))| {
                Some(json!({
                    "index": index, "type": "image", "media_type": media.mime(),
                    "sha256": image.digest()?, "accepted": true,
                }))
            })
            .collect();
        let mut ids = super::codec::PromptIds::default();
        Ok(Self {
            expected_model,
            proof,
            accepted_blocks: json!(accepted_blocks.ok_or_else(unsupported)?),
            held_id: ids.next(),
            trigger_id: ids.next(),
            prompt,
            images,
            media,
            stage: Stage::Initialize,
            delivered: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(crate) fn start() -> Vec<u8> {
        line(super::codec::control("image-initialize", "initialize"))
    }

    pub(crate) fn released(&self) -> bool {
        matches!(self.stage, Stage::Released | Stage::Finished)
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
            if matches!(self.stage, Stage::Finished) || !self.delivered.load(Ordering::Acquire) {
                return Err(unsupported());
            }
            // The result is terminal for this isolated, one-turn process.
            let value: Value = serde_json::from_slice(record).map_err(|_| unsupported())?;
            if value["type"] == "image_acceptance" || value["type"] == "control_response" {
                return Err(unsupported());
            }
            let reply = provider_record(record)?;
            if value["type"] == "result" {
                self.stage = Stage::Finished;
                return Ok(Reply::Close);
            }
            return Ok(reply);
        }
        let value = strict_record(record, MAX_RECEIPT_BYTES).map_err(|_| unsupported())?;
        match self.stage {
            Stage::Initialize => {
                if !self.proof.ready(&value, self.expected_model) {
                    return Err(unsupported());
                }
                let blocks: Vec<_> = self.images.iter().zip(self.media).map(|(image, media)| json!({
                    "type":"image", "source":{"type":"base64", "media_type":media.mime(), "data":image.data},
                })).collect();
                self.stage = Stage::AwaitAcceptance;
                Ok(Reply::Send(line(user(&self.held_id, false, json!(blocks)))))
            }
            Stage::AwaitAcceptance => {
                if !self.proof.accepted(
                    &value,
                    &self.held_id,
                    self.expected_model,
                    &self.accepted_blocks,
                ) {
                    return Err(unsupported());
                }
                admit()?;
                check_deadline(deadline)?;
                self.stage = Stage::Released;
                Ok(Reply::SendGuarded(
                    line(user(
                        &self.trigger_id,
                        true,
                        json!([{"type":"text","text":self.prompt}]),
                    )),
                    Box::new(admit),
                    Arc::clone(&self.delivered),
                ))
            }
            Stage::Released | Stage::Finished => unreachable!("checked above"),
        }
    }
}

#[cfg(test)]
pub(crate) struct TestProof;

#[cfg(test)]
impl ImageProof for TestProof {
    fn ready(&self, value: &Value, model: &str) -> bool {
        let response = &value["response"];
        let proof = &response["response"]["image_input"];
        value["type"] == "control_response"
            && response["request_id"] == "image-initialize"
            && response["subtype"] == "success"
            && proof["hold_before_inference"] == true
            && proof["effective_model"] == model
            && proof["effective_tools"] == json!([])
            && proof["mcp_servers"] == json!([])
            && proof["persistent"] == false
    }

    fn accepted(&self, value: &Value, held_id: &str, model: &str, blocks: &Value) -> bool {
        value["type"] == "image_acceptance"
            && value["held_id"] == held_id
            && value["inference_started"] == false
            && value["effective_model"] == model
            && value["blocks"] == *blocks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{Invocation, RecordMode, run_child, start_test_spawner, stop_channel};
    use std::path::PathBuf;
    use std::time::Duration;

    const MODEL: &str = "claude-haiku-synthetic";
    const PROMPT: &str = "  Original prompt.\nKeep this punctuation: ?!  ";

    fn ready(model: &str) -> Value {
        json!({"type":"control_response","response":{"request_id":"image-initialize","subtype":"success",
            "response":{"image_input":{"hold_before_inference":true,"effective_model":model,
                "effective_tools":[],"mcp_servers":[],"persistent":false}}}})
    }

    fn digest(data: &str) -> String {
        Image {
            data: data.to_owned(),
        }
        .digest()
        .unwrap()
    }

    fn accepts() -> Value {
        json!({"type":"image_acceptance","held_id":HELD_ID,"inference_started":false,"effective_model":MODEL,"blocks":[
            {"index":0,"type":"image","media_type":"image/png","sha256":digest(DATA[0]),"accepted":true},
            {"index":1,"type":"image","media_type":"image/jpeg","sha256":digest(DATA[1]),"accepted":true},
            {"index":2,"type":"image","media_type":"image/png","sha256":digest(DATA[2]),"accepted":true},
        ]})
    }

    const DATA: [&str; 3] = ["AAAA", "AAAB", "AAAC"];
    const MEDIA: [Media; 3] = [Media::Png, Media::Jpeg, Media::Png];

    fn blocks() -> Vec<Value> {
        vec![
            json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}),
            json!({"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"AAAB"}}),
            json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAC"}}),
        ]
    }

    async fn witness(script: Value, admission: Option<Failure>, expected: Option<&str>) {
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
        let images = DATA.map(|data| Image {
            data: data.to_owned(),
        });
        let mut held = HeldTurn {
            held_id: HELD_ID.to_owned(),
            trigger_id: TRIGGER_ID.to_owned(),
            ..HeldTurn::new(MODEL, &TestProof, PROMPT, &images, &MEDIA).unwrap()
        };
        let (_handle, stop) = stop_channel();
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut answer_count = 0;
        let mut on_record = |record: &[u8]| {
            let admission = admission.clone();
            held.record(
                record,
                &stop,
                deadline,
                move || admission.clone().map_or(Ok(()), Err),
                |_| {
                    answer_count += 1;
                    Ok(Reply::Nothing)
                },
            )
        };
        let result = run_child(
            Invocation {
                argv: &argv,
                cwd: root.path(),
                input: HeldTurn::start(),
                interactive: true,
                records: RecordMode::StrictJson,
                label: "image-held-turn-test",
            },
            &mut on_record,
            &stop,
            deadline,
            None,
        )
        .await;
        match expected {
            Some(code) => {
                if let Err(error) = result {
                    assert_eq!(error.code(), Some(code));
                } else {
                    assert_eq!(code, "unsupported_input");
                }
                assert!(!held.released());
                assert_eq!(answer_count, 0);
            }
            None => {
                assert_eq!(result.unwrap().complete().unwrap().code, 0);
                assert!(held.released());
                assert_eq!(answer_count, 1);
            }
        }
    }

    #[tokio::test]
    async fn fake_cli_releases_one_ordered_turn_with_original_prompt() {
        witness(json!([
            {"expect":{"type":"control_request","request_id":"image-initialize","request":{"subtype":"initialize"}}},
            {"send":ready(MODEL)},
            {"expect":user(HELD_ID, false, json!(blocks())), "exact":true},
            {"send":accepts()},
            {"expect":user(TRIGGER_ID, true, json!([{"type":"text","text":PROMPT}])), "exact":true},
            {"send":{"type":"result","subtype":"success","result":"Synthetic answer."}},
            {"expect_eof":true}
        ]), None, None).await;
    }

    #[tokio::test]
    async fn fake_cli_refuses_wrong_model_substitution_premature_inference_and_expired_guard() {
        let start = json!({"expect":{"type":"control_request","request_id":"image-initialize"}});
        witness(
            json!([start, {"send":ready("claude-sonnet-synthetic")}]),
            None,
            Some("unsupported_input"),
        )
        .await;
        let hold = json!({"expect":user(HELD_ID, false, json!(blocks())), "exact":true});
        witness(
            json!([start, {"send":ready(MODEL)}, hold, {"exit":0}]),
            None,
            Some("unsupported_input"),
        )
        .await;
        let mut substitution = accepts();
        substitution["blocks"][1]["type"] = json!("text");
        let mut wrong_digest = accepts();
        wrong_digest["blocks"][0]["sha256"] = json!(digest(DATA[2]));
        let mut wrong_order = accepts();
        wrong_order["blocks"].as_array_mut().unwrap().swap(0, 1);
        for bad in [
            substitution,
            wrong_order,
            wrong_digest,
            json!({"type":"result","result":"Text produced without images."}),
        ] {
            witness(
                json!([start, {"send":ready(MODEL)}, hold, {"send":bad}]),
                None,
                Some("unsupported_input"),
            )
            .await;
        }
        witness(
            json!([start, {"send":ready(MODEL)}, hold, {"send":accepts()}]),
            Some(Failure::new("usage_unavailable", "Synthetic quota expiry.")),
            Some("usage_unavailable"),
        )
        .await;
    }
}
