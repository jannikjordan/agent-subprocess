//! Codex image runs from the run request to the terminal frame, against a
//! scripted App Server. The images and the prompt travel in separate requests,
//! so the recorded requests show what Codex received.

use super::*;
use crate::run::image_input::{Image, TEST_ACCEPTANCE_LIMIT, validator::TEST_VALIDATOR_ARGV};
use crate::run::operation::TEST_IMAGE_ROUTE;
use std::sync::{Arc, Mutex};

#[path = "codex_generation_tests.rs"]
mod generation;

const IMAGE_PIN: &str = "features.unified_image_budget=true";
pub(super) const THREAD: &str = "00000000-0000-7000-8000-00000000c0de";
pub(super) const TURN: &str = "00000000-0000-7000-8000-0000000000a1";
/// Stands for everything Codex reports that no caller may see.
const SECRET: &str = "synthetic-secret-marker";
const ANSWER: &str = "Synthetic image answer.";
const NOT_KEPT: &str = "Codex did not keep every image. The prompt was not sent.";

pub(super) fn notify(method: &str, params: Value) -> Value {
    json!({"send":{"method":method, "params":params}})
}

pub(super) fn respond(id: u64, result: Value) -> Value {
    json!({"send":{"id":id, "result":result}})
}

fn reject(id: u64, message: &str) -> Value {
    json!({"send":{"id":id, "error":{"code":-32600, "message":format!("{message} {SECRET}")}}})
}

pub(super) fn expect(id: u64, method: &str, params: Value) -> Value {
    json!({"expect":{"id":id, "method":method, "params":params}, "exact":true})
}

fn account(mode: Value, plan: &str) -> Value {
    notify("account/updated", json!({"authMode":mode, "planType":plan, "reason":SECRET}))
}

fn part(data: &str) -> Value {
    json!({"type":"input_image", "image_url":format!("data:image/png;base64,{data}"), "detail":"original"})
}

fn placeholder() -> Value {
    json!({"type":"input_text", "text":format!("image content omitted because it could not be processed {SECRET}")})
}

fn raw(thread: &str, item: Value) -> Value {
    notify("rawResponseItem/completed", json!({"threadId":thread, "turnId":"auto-compact-0", "item":item}))
}

/// The event for our own message, with the parts Codex recorded.
fn kept(parts: Vec<Value>) -> Value {
    raw(THREAD, json!({"type":"message", "role":"user", "id":{"$var":"item"}, "content":parts}))
}

fn injected() -> Value {
    respond(6, json!({}))
}

pub(super) fn item(method: &str, kind: &str, id: &str, text: &str) -> Value {
    notify(method, json!({"threadId":THREAD, "turnId":TURN, "item":{"type":kind, "id":id, "text":text}}))
}

pub(super) fn answer(id: &str, text: &str) -> Vec<Value> {
    vec![item("item/started", "agentMessage", id, ""), item("item/completed", "agentMessage", id, text)]
}

pub(super) fn turn_ended(status: &str, error: Value) -> Value {
    notify("turn/completed", json!({"threadId":THREAD, "turn":{"id":TURN, "status":status, "error":error}}))
}

fn tokens(input: u64) -> Value {
    notify("thread/tokenUsage/updated", json!({"threadId":THREAD, "turnId":TURN, "tokenUsage":{"total":{
        "inputTokens":input, "cachedInputTokens":0, "outputTokens":6, "reasoningOutputTokens":0}}}))
}

fn turn_begins() -> Vec<Value> {
    vec![
        respond(7, json!({"turn":{"id":TURN, "status":"inProgress"}})),
        notify("turn/started", json!({"threadId":THREAD, "turn":{"id":TURN, "status":"inProgress"}})),
        item("item/started", "userMessage", "prompt", ""),
        item("item/completed", "userMessage", "prompt", ""),
    ]
}

/// One scripted App Server, step by step as Codex 0.180.0 was observed.
struct Server {
    data: Vec<&'static str>,
    model: Option<&'static str>,
    effort: Option<&'static str>,
    /// A short name instead of `model`.
    family: Option<&'static str>,
    account: Vec<Value>,
    config: Value,
    models: Value,
    /// The model and effort that `thread/start` has to name.
    selected: (&'static str, &'static str),
    opened: Vec<Value>,
    acceptance: Vec<Value>,
    turn: Vec<Value>,
    exit_code: i32,
    vars: Value,
}

fn model(name: &str, default: bool, modalities: Value) -> Value {
    json!({"id":name, "model":name, "displayName":"Fixture", "hidden":false, "isDefault":default,
        "defaultReasoningEffort":"medium", "inputModalities":modalities,
        "supportedReasoningEfforts":[{"reasoningEffort":"low"}, {"reasoningEffort":"medium"}]})
}

fn opened(model: &str, effort: &str) -> Value {
    json!({"isolatedDynamicTools":true, "model":model, "modelProvider":"openai", "reasoningEffort":effort,
        "approvalPolicy":"never", "sandbox":{"type":"readOnly"}, "serviceTier":null, "cwd":SECRET,
        "thread":{"id":THREAD, "ephemeral":true, "path":null, "modelProvider":"openai"}})
}

impl Default for Server {
    fn default() -> Self {
        let mut hidden = model("gpt-hidden", false, json!(["text", "image"]));
        hidden["hidden"] = json!(true);
        let mut turn = turn_begins();
        turn.extend(answer("answer", ANSWER));
        turn.push(turn_ended("completed", Value::Null));
        Self {
            data: vec!["AAAA", "AAAB"],
            model: Some("gpt-vision"),
            effort: Some("low"),
            family: None,
            account: vec![respond(2, json!({"account":{"type":"chatgpt", "planType":"plus", "email":SECRET},
                "requiresOpenaiAuth":true}))],
            config: json!({"config":{"model_provider":"openai", "chatgpt_base_url":"https://chatgpt.com/backend-api/",
                "model":"gpt-configured", "model_reasoning_effort":"xhigh"}, "origins":{}}),
            models: json!({"nextCursor":null, "data":[
                model("gpt-default", true, json!(["text", "image"])),
                model("gpt-vision", false, json!(["text", "image"])),
                model("gpt-text", false, json!(["text"])),
                hidden,
            ]}),
            selected: ("gpt-vision", "low"),
            opened: vec![respond(5, opened("gpt-vision", "low"))],
            acceptance: vec![kept(vec![part("AAAA"), part("AAAB")]), injected()],
            turn,
            exit_code: 0,
            vars: json!({}),
        }
    }
}

impl Server {
    fn accepting(steps: Vec<Value>) -> Self {
        Self { acceptance: steps, ..Self::default() }
    }

    /// The answered turn with other steps between its start and its end.
    fn turning(steps: Vec<Value>) -> Self {
        let turn = [turn_begins(), steps, vec![turn_ended("completed", Value::Null)]].concat();
        Self { turn, ..Self::default() }
    }

    fn script(&self) -> Vec<Value> {
        let instructions = "Answer the user's request. No tools are available.";
        let images: Vec<_> = self.data.iter().map(|data| {
            json!({"type":"input_image", "image_url":format!("data:image/png;base64,{data}")})
        }).collect();
        let developer = || raw(THREAD, json!({"type":"message", "role":"developer", "id":"msg_other",
            "content":[{"type":"input_text", "text":SECRET}]}));
        let mut script = vec![
            json!({"expect":{"id":1, "method":"initialize", "params":{"capabilities":{"experimentalApi":true}}}}),
            respond(1, json!({})),
            notify("remoteControl/status/changed", json!({"status":SECRET})),
            json!({"expect":{"method":"initialized"}}),
            expect(2, "account/read", json!({"refreshToken":false})),
        ];
        script.extend(self.account.clone());
        script.extend([
            expect(3, "config/read", json!({"includeLayers":false})),
            respond(3, self.config.clone()),
            expect(4, "model/list", json!({"limit":50, "cursor":null, "includeHidden":true})),
            match self.models["rejected"].as_str() {
                Some(message) => reject(4, message),
                None => respond(4, self.models.clone()),
            },
            expect(5, "thread/start", json!({
                "ephemeral":true, "isolatedDynamicTools":true, "environments":[], "experimentalRawEvents":true,
                "sandbox":"read-only", "approvalPolicy":"never", "modelProvider":"openai",
                "model":self.selected.0, "config":{"model_reasoning_effort":self.selected.1}, "serviceTier":null,
                "baseInstructions":instructions, "developerInstructions":instructions,
            })),
        ]);
        script.extend(self.opened.clone());
        script.extend([
            json!({"expect":{"id":6, "method":"thread/inject_items", "params":{"threadId":THREAD, "items":[
                {"type":"message", "role":"user", "content":images}]}}, "capture":{"item":"/params/items/0/id"}}),
            developer(),
            developer(),
        ]);
        script.extend(self.acceptance.clone());
        script.push(expect(7, "turn/start", json!({"threadId":THREAD, "input":[{"type":"text", "text":PROMPT}]})));
        // The prompt comes back as one more raw item.
        script.push(raw(THREAD, json!({"type":"message", "role":"user", "id":"msg_prompt",
            "content":[{"type":"input_text", "text":SECRET}]})));
        script.extend(self.turn.clone());
        script
    }

    fn install(&self) -> (Fake, RunFrame) {
        let fake = Fake::new(Provider::Codex, true, Vec::new(), Vec::new());
        let path = fake.root.path().join("scenario.json");
        let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        scenario["session"] = json!({"select_argv":{"contains":[IMAGE_PIN]}, "script":self.script(), "vars":self.vars,
            "exit_code":self.exit_code});
        fs::write(path, scenario.to_string()).unwrap();
        let mut request = fake.request(None, Permission::PromptOnly);
        request.selection = ModelSelection {
            model: self.model.map(str::to_owned),
            effort: self.effort.map(str::to_owned),
        };
        request.model_family = self.family.map(str::to_owned);
        request.images = self.data.iter().map(|data| Image { data: (*data).to_owned() }).collect();
        request.run_usage = true;
        (fake, request)
    }

    async fn run(&self) -> Outcome {
        self.run_with(Duration::from_secs(60), 18.0, |_, _| ready(())).await
    }

    async fn run_with<C: Future<Output = ()>>(
        &self,
        limit: Duration,
        deadline: f64,
        control: impl FnOnce(mpsc::Sender<Inbound>, PathBuf) -> C,
    ) -> Outcome {
        let (fake, mut request) = self.install();
        request.deadline_seconds = deadline;
        let root = fake.root.path().to_owned();
        let media = vec!["image/png"; self.data.len()];
        let helper = validator_fixture(&root, vec![json!({"read_stdin":{}}), json!({"emit":media})]);
        let frames = TEST_VALIDATOR_ARGV.scope(helper, TEST_ACCEPTANCE_LIMIT.scope(limit,
            TEST_IMAGE_ROUTE.scope((), Box::pin(written_frames(request, |sender| control(sender, root)))))).await;
        // Nothing that Codex reports in private leaves the core in any case.
        assert!(!frames.contains(SECRET), "{frames}");
        assert!(!frames.contains("data:image"), "{frames}");
        let frames: Vec<Value> = frames.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        Outcome { result: frames.last().unwrap()["result"].clone(), frames, observations: fake.observations() }
    }
}

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl io::Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Everything the core writes to its stdout for one request.
async fn written_frames<C: Future<Output = ()>>(
    request: RunFrame,
    control: impl FnOnce(mpsc::Sender<Inbound>) -> C,
) -> String {
    process::start_test_spawner();
    let sink = Sink::default();
    let output = sink.clone();
    let (opened, open) = oneshot::channel();
    let (started, thread) = std::sync::mpsc::channel();
    let serve = super::super::serve(|identity, sender: mpsc::Sender<Inbound>, _, _| {
        let (writer, thread) = Writer::start_sink(identity, move || output)?;
        started.send(thread).unwrap();
        sender.try_send(Inbound::Run(request)).unwrap();
        assert!(opened.send(sender).is_ok());
        Ok((writer, || {}))
    });
    let control = async {
        let sender = open.await.unwrap();
        control(sender.clone()).await;
        sender
    };
    let (code, _sender) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(serve, control) })
        .await.expect("the run did not finish");
    assert_eq!(code, 0);
    tokio::task::spawn_blocking(move || thread.recv().unwrap().join().unwrap()).await.unwrap();
    String::from_utf8(sink.0.lock().unwrap().clone()).unwrap()
}

struct Outcome {
    result: Value,
    frames: Vec<Value>,
    observations: Vec<Value>,
}

impl Outcome {
    fn sent(&self, method: &str) -> usize {
        self.observations.iter().filter(|row| row["received"]["method"] == method).count()
    }

    #[track_caller]
    fn answered(&self, name: &str) {
        assert_eq!(self.result["status"], "succeeded", "{name}: {}", self.result);
        assert_eq!(self.result["text"], ANSWER, "{name}");
        assert_eq!((self.sent("thread/inject_items"), self.sent("turn/start")), (1, 1), "{name}");
        assert!(self.observations.iter().any(|row| row["completed"] == true), "{name}");
    }

    /// Refused while held: the prompt never reached Codex.
    #[track_caller]
    fn refused(&self, name: &str, code: &str, message: &str) {
        self.failed(name, code, message);
        assert_eq!(self.sent("turn/start"), 0, "{name}");
    }

    #[track_caller]
    fn failed(&self, name: &str, code: &str, message: &str) {
        assert_eq!(self.result["error"]["code"], code, "{name}: {}", self.result);
        assert!(self.result["error"]["message"].as_str().unwrap().contains(message), "{name}: {}", self.result);
        assert_eq!(self.result["text"], Value::Null, "{name}");
        assert!(!self.frames.iter().any(|frame| frame.to_string().contains(ANSWER)), "{name}");
    }
}

#[tokio::test]
async fn a_short_name_takes_its_model_from_the_catalog_of_the_image_turn() {
    let named = "gpt-9.1-vision";
    let server = Server {
        family: Some("vision"),
        model: None,
        models: json!({"nextCursor":null, "data":[model(named, false, json!(["text", "image"]))]}),
        selected: (named, "low"),
        opened: vec![respond(5, opened(named, "low"))],
        ..Server::default()
    };
    let outcome = server.run().await;
    assert_eq!(outcome.result["status"], "succeeded", "{}", outcome.result);
    assert_eq!(outcome.result["resolved_model"], named);

    let unknown = Server { family: Some("luna"), ..server };
    let outcome = unknown.run().await;
    assert_eq!(outcome.result["error"]["code"], "unknown_model_family", "{}", outcome.result);
    assert_eq!(outcome.sent("thread/start"), 0);

    let broken = Server { models: json!({"nextCursor":null}), ..unknown };
    let outcome = broken.run().await;
    assert_eq!(outcome.result["error"]["code"], "model_catalog_unavailable", "{}", outcome.result);

    let rejected = Server { models: json!({"rejected":"invalid request"}), ..broken };
    let outcome = rejected.run().await;
    assert_eq!(outcome.result["error"]["code"], "model_catalog_unavailable", "{}", outcome.result);
    let signed_out = Server { models: json!({"rejected":"Not logged in"}), ..rejected };
    let outcome = signed_out.run().await;
    assert_eq!(outcome.result["error"]["code"], "auth_required", "{}", outcome.result);
}

#[tokio::test]
async fn codex_images_release_the_prompt_once_after_both_signals() {
    let both = || kept(vec![part("AAAA"), part("AAAB")]);
    let same_account = || account(json!("chatgpt"), "plus");
    let repeated = Server {
        data: vec!["AAAA", "AAAB", "AAAA"],
        acceptance: vec![kept(vec![part("AAAA"), part("AAAB"), part("AAAA")]), injected()],
        ..Server::default()
    };
    let mut early = Server::default();
    early.account.insert(0, same_account());
    let mut during = turn_begins();
    during.push(same_account());
    during.extend(answer("answer", ANSWER));
    during.push(turn_ended("completed", Value::Null));
    let mut started_first = turn_begins();
    started_first.swap(0, 1);
    started_first.extend(answer("answer", ANSWER));
    started_first.push(turn_ended("completed", Value::Null));
    let cases = [
        ("event before the reply", Server::accepting(vec![both(), injected()])),
        ("reply before the event", Server::accepting(vec![injected(), both()])),
        ("repeated image in order", repeated),
        ("another encoding", Server::accepting(vec![kept(vec![
            json!({"type":"input_image", "image_url":"data:image/webp;base64,BBBB"}), part("AAAB")]), injected()])),
        ("account report before the account reply", early),
        ("account report during the hold", Server::accepting(vec![same_account(), injected(), both()])),
        ("account report during the turn", Server { turn: during, ..Server::default() }),
        ("turn start before its reply", Server { turn: started_first, ..Server::default() }),
    ];
    for (name, server) in cases {
        let outcome = server.run().await;
        outcome.answered(name);
        let snapshots: Vec<_> = outcome.frames.iter().filter(|frame| frame["kind"] == "answer_snapshot").collect();
        assert_eq!(snapshots.len(), 1, "{name}");
        assert_eq!(outcome.result["native_session_id"], THREAD, "{name}");
        assert_eq!(outcome.result["actual_model"], "gpt-vision", "{name}");
    }
}

#[tokio::test]
async fn codex_images_refuse_what_codex_did_not_keep() {
    let good = || part("AAAA");
    let both = || kept(vec![part("AAAA"), part("AAAB")]);
    let file = json!({"type":"input_image", "file_id":SECRET});
    let mut inline_file = part("AAAB");
    inline_file["file_id"] = json!(SECRET);
    let remote = json!({"type":"input_image", "image_url":"https://example.invalid/image.png"});
    let empty = json!({"type":"input_image", "image_url":"data:image/png;base64,"});
    let started = notify("turn/started", json!({"threadId":THREAD, "turn":{"id":TURN}}));
    let swapped = Server {
        data: vec!["AAAA", "AAAB", "AAAA"],
        acceptance: vec![injected(), kept(vec![part("AAAB"), part("AAAA"), part("AAAA")])],
        ..Server::default()
    };
    let cases = [
        ("first image replaced", vec![placeholder(), part("AAAB")]),
        ("last image replaced", vec![good(), placeholder()]),
        ("all images replaced", vec![placeholder(), placeholder()]),
        ("file reference", vec![good(), file]),
        ("file reference beside the image", vec![good(), inline_file]),
        ("remote image", vec![good(), remote]),
        ("image without data", vec![good(), empty]),
        ("fewer images", vec![good()]),
        ("more parts", vec![good(), part("AAAB"), placeholder()]),
        ("no parts", vec![]),
    ];
    let mut servers: Vec<_> = cases.into_iter()
        .map(|(name, parts)| (name, Server::accepting(vec![injected(), kept(parts)]), NOT_KEPT)).collect();
    servers.extend([
        ("swapped images", swapped, NOT_KEPT),
        ("second event", Server::accepting(vec![both(), both(), injected()]), NOT_KEPT),
        ("rejected injection", Server::accepting(vec![both(), reject(6, "invalid value")]), NOT_KEPT),
        ("compaction started during the hold", Server::accepting(vec![
            both(), item("item/started", "contextCompaction", "c", ""), injected()]), NOT_KEPT),
        ("compaction completed during the hold", Server::accepting(vec![
            both(), item("item/completed", "contextCompaction", "c", ""), injected()]), NOT_KEPT),
        ("early turn", Server::accepting(vec![injected(), started, both()]),
            "Codex started a turn before it confirmed the images."),
    ]);
    for (name, server, message) in servers {
        server.run().await.refused(name, "unsupported_input", message);
    }
}

#[tokio::test]
async fn codex_images_wait_for_the_event_of_their_own_message() {
    let parts = || vec![part("AAAA"), part("AAAB")];
    let ours = json!({"$var":"item"});
    let message = |role: &str, id: Value| json!({"type":"message", "role":role, "id":id, "content":parts()});
    let cases = [
        ("no event", vec![injected()]),
        ("no reply", vec![kept(parts())]),
        ("other message", vec![injected(), raw(THREAD, message("user", json!("msg_other")))]),
        ("other role", vec![injected(), raw(THREAD, message("assistant", ours.clone()))]),
        ("other thread", vec![injected(), raw("other", message("user", ours))]),
    ];
    for (name, mut steps) in cases {
        steps.push(json!({"touch":"held"}));
        let server = Server::accepting(steps);
        // The limit is long enough for a loaded host to reach the injection.
        let outcome = server.run_with(Duration::from_secs(4), 18.0, |_, _| ready(())).await;
        outcome.refused(name, "unsupported_input", "Codex did not confirm the images in time.");
        assert_eq!(outcome.sent("thread/inject_items"), 1, "{name}");
    }
    let server = Server { account: vec![json!({"sleep_ms":20_000})], ..Server::default() };
    let outcome = server.run_with(Duration::from_millis(1500), 18.0, |_, _| ready(())).await;
    outcome.refused("before the injection", "unsupported_input", "Codex was not ready in time.");
    assert_eq!(outcome.sent("thread/inject_items"), 0);
}

#[tokio::test]
async fn codex_images_need_an_isolated_session_and_an_image_model() {
    type Edit = fn(&mut Value);
    let edits: [(&str, Edit, &str, &str); 11] = [
        ("flag missing", |r| { r.as_object_mut().unwrap().remove("isolatedDynamicTools"); },
            "unsupported_input", "This Codex version cannot confirm images."),
        ("flag false", |r| r["isolatedDynamicTools"] = json!(false),
            "unsupported_input", "This Codex version cannot confirm images."),
        ("not ephemeral", |r| r["thread"]["ephemeral"] = json!(false), "protocol_error", "with other settings"),
        ("stored", |r| r["thread"]["path"] = json!(SECRET), "protocol_error", "with other settings"),
        ("provider", |r| r["modelProvider"] = json!(SECRET), "protocol_error", "with other settings"),
        ("model", |r| r["model"] = json!(SECRET), "protocol_error", "with other settings"),
        ("effort", |r| r["reasoningEffort"] = json!("high"), "protocol_error", "with other settings"),
        ("no effort", |r| r["reasoningEffort"] = Value::Null, "protocol_error", "with other settings"),
        ("approvals", |r| r["approvalPolicy"] = json!("on-request"), "protocol_error", "with other settings"),
        ("sandbox", |r| r["sandbox"]["type"] = json!("workspaceWrite"), "protocol_error", "with other settings"),
        ("no thread", |r| r["thread"]["id"] = json!(""), "protocol_error", "with other settings"),
    ];
    let mut cases: Vec<_> = edits.into_iter().map(|(name, edit, code, message)| {
        let mut reply = opened("gpt-vision", "low");
        edit(&mut reply);
        (name, Server { opened: vec![respond(5, reply)], ..Server::default() }, code, message)
    }).collect();
    let rejected = |message| Server { opened: vec![reject(5, message)], ..Server::default() };
    let named = |model| Server { model: Some(model), ..Server::default() };
    let mut bare = model("gpt-default", true, Value::Null);
    bare.as_object_mut().unwrap().remove("inputModalities");
    let no_effort = |effort| {
        let mut row = model("gpt-vision", false, json!(["text", "image"]));
        row.as_object_mut().unwrap().remove("defaultReasoningEffort");
        Server { effort, models: json!({"data":[row], "nextCursor":null}), ..Server::default() }
    };
    no_effort(Some("low")).run().await.answered("named effort without a default one");
    let mut foreign = Server::default();
    foreign.config["config"]["chatgpt_base_url"] = json!(SECRET);
    cases.extend([
        ("refused session", rejected("invalid request"), "unsupported_input",
            "Codex refused the isolated session. Check the Codex configuration."),
        ("signed out session", rejected("Not logged in"), "auth_required", "Sign in"),
        ("text model", named("gpt-text"), "unsupported_input", "image input for the model gpt-text"),
        ("unknown model", named("gpt-unknown"), "unsupported_input", "image input for the model gpt-unknown"),
        ("undeclared modalities", Server { model: None, models: json!({"data":[bare], "nextCursor":null}),
            ..Server::default() }, "unsupported_input", "image input for its default model"),
        ("no default effort", no_effort(None), "unsupported_input",
            "Codex does not list a default effort for the model gpt-vision. Choose an effort."),
        ("malformed catalog", Server { models: json!({"data":SECRET}), ..Server::default() },
            "protocol_error", "invalid model list"),
        ("other endpoint", foreign, "auth_check_failed", ""),
        ("server request", Server { opened: vec![json!({"send":{"id":9, "method":"item/tool/call", "params":{}}})],
            ..Server::default() }, "protocol_error", ""),
    ]);
    for (name, server, code, message) in cases {
        let outcome = server.run().await;
        outcome.refused(name, code, message);
        assert_eq!(outcome.sent("thread/inject_items"), 0, "{name}");
    }
}

/// The configuration names another model and effort, which the thread ignores.
#[tokio::test]
async fn codex_images_take_an_omitted_model_and_effort_from_the_catalog() {
    for (model, effort, selected) in [
        (None, None, ("gpt-default", "medium")),
        (Some("gpt-vision"), None, ("gpt-vision", "medium")),
        (None, Some("low"), ("gpt-default", "low")),
        (Some("gpt-hidden"), Some("low"), ("gpt-hidden", "low")),
    ] {
        let server = Server {
            model, effort, selected,
            opened: vec![respond(5, opened(selected.0, selected.1))],
            ..Server::default()
        };
        let outcome = server.run().await;
        outcome.answered(selected.0);
        assert_eq!(outcome.result["actual_model"], selected.0);
    }
}

#[tokio::test]
async fn codex_images_keep_a_cancel_and_the_deadline_during_the_hold() {
    for (cancel, deadline, code, status) in [(true, 18.0, "cancelled", "cancelled"), (false, 10.0, "timeout", "timed_out")] {
        let server = Server::accepting(vec![injected(), json!({"touch":"held"}), json!({"wait_for_file":"never"})]);
        let outcome = server.run_with(Duration::from_secs(60), deadline, |sender, root| async move {
            if cancel {
                wait_fixture(&root.join("held")).await;
                sender.send(Inbound::Cancel).await.unwrap();
            }
        }).await;
        outcome.refused(code, code, "");
        assert_eq!(outcome.result["status"], status);
        assert_eq!(outcome.sent("thread/inject_items"), 1, "{code} before the hold");
        assert!(outcome.result.get("image_cleanup_error").is_none());
    }
}

#[tokio::test]
async fn codex_images_report_an_unsettled_process() {
    let (fake, request) = Server::accepting(vec![injected(), kept(vec![placeholder(), placeholder()])]).install();
    let result = TEST_VALIDATOR_ARGV.scope(validator_fixture(fake.root.path(), helper_success()),
        TEST_IMAGE_ROUTE.scope((), result_during_cleanup(request, json!({"images": []}), "run", false))).await;
    assert_eq!(result["error"]["message"], NOT_KEPT, "{result}");
    assert_eq!(result["image_cleanup_error"]["reason"], "process_unsettled");
}

#[tokio::test]
async fn codex_images_stop_when_the_account_changes() {
    let changes = [
        ("signed out", account(Value::Null, "plus"), "auth_required"),
        ("changed plan", account(json!("chatgpt"), "pro"), "subscription_required"),
        ("api key", account(json!("apikey"), "plus"), "subscription_required"),
    ];
    for (name, change, code) in changes {
        Server::accepting(vec![injected(), change.clone(), kept(vec![part("AAAA"), part("AAAB")])])
            .run().await.refused(name, code, "");
        let outcome = Server::turning([vec![change], answer("answer", ANSWER)].concat()).run().await;
        outcome.failed(name, code, "");
        assert_eq!(outcome.sent("turn/start"), 1, "{name}");
    }
    let mut other = Server::default();
    other.account = vec![respond(2, json!({"account":{"type":"chatgpt", "planType":"pro"}, "requiresOpenaiAuth":true}))];
    other.run().await.refused("other plan than the check", "subscription_required", "");
}

#[tokio::test]
async fn codex_images_return_no_answer_after_a_compaction_or_a_tool() {
    let compaction = |id| vec![item("item/started", "contextCompaction", id, ""), item("item/completed", "contextCompaction", id, "")];
    let command = || vec![item("item/started", "commandExecution", "tool", SECRET)];
    let done = || answer("answer", ANSWER);
    let cases = [
        ("compaction before the answer", [compaction("c"), done()].concat(), "protocol_error"),
        ("compaction after the answer", [done(), vec![tokens(167)], compaction("c"), vec![tokens(9000)]].concat(), "protocol_error"),
        ("completed compaction only", [done(), vec![item("item/completed", "contextCompaction", "c", "")]].concat(), "protocol_error"),
        ("tool", [command(), done()].concat(), "permission_denied"),
        ("unknown item", [vec![item("item/completed", "synthetic", "tool", "")], done()].concat(), "permission_denied"),
    ];
    for (name, steps, code) in cases {
        let outcome = Server::turning(steps).run().await;
        outcome.failed(name, code, "");
        assert_eq!(outcome.sent("turn/start"), 1, "{name}");
        // The usage of the compaction itself is never reported.
        assert!(!outcome.frames.iter().any(|frame| frame.to_string().contains("9000")), "{name}");
    }
    let hook = || vec![item("item/completed", "hookPrompt", "hook", SECRET)];
    Server::turning([hook(), done()].concat()).run().await.answered("managed hook before the answer");
    Server::turning([answer("draft", "Synthetic draft."), hook(), done()].concat()).run().await
        .answered("managed stop hook that continues the turn");
}

#[tokio::test]
async fn codex_images_follow_a_reroute_to_another_image_model() {
    let reroute = |thread: &str, to: &str| notify("model/rerouted", json!({"threadId":thread, "turnId":TURN,
        "fromModel":"gpt-vision", "toModel":to, "reason":SECRET}));
    let held = |step| Server::accepting(vec![kept(vec![part("AAAA"), part("AAAB")]), step, injected()]);
    let turning = |step| Server::turning([vec![step], answer("answer", ANSWER)].concat());
    for (name, thread, to, model) in [
        ("image model", THREAD, "gpt-default", "gpt-default"),
        ("hidden image model", THREAD, "gpt-hidden", "gpt-hidden"),
        ("other thread", "other", "gpt-text", "gpt-vision"),
    ] {
        for server in [held(reroute(thread, to)), turning(reroute(thread, to))] {
            let outcome = server.run().await;
            outcome.answered(name);
            assert_eq!(outcome.result["actual_model"], model, "{name}");
        }
    }
    let message = "Codex switched to a model that is not listed with image input.";
    for (name, to, model) in [("text model", "gpt-text", json!("gpt-text")), ("unlisted model", SECRET, Value::Null)] {
        let outcome = held(reroute(THREAD, to)).run().await;
        outcome.refused(name, "protocol_error", message);
        assert_eq!(outcome.result["actual_model"], model, "{name}");
        let outcome = turning(reroute(THREAD, to)).run().await;
        outcome.failed(name, "protocol_error", message);
        assert_eq!(outcome.result["actual_model"], model, "{name}");
    }
}

/// The core shares its stderr with the test, so a second test process keeps it.
#[tokio::test]
async fn codex_images_keep_provider_text_out_of_stderr() {
    const CHILD: &str = "AGENT_SUBPROCESS_TEST_CODEX_IMAGE_STDERR";
    if std::env::var_os(CHILD).is_some() {
        let native = || json!({"stderr":format!("Error: {SECRET}\n")});
        Server::accepting(vec![native(), kept(vec![part("AAAA"), part("AAAB")]), injected()])
            .run().await.answered("accepted");
        Server::accepting(vec![native(), reject(6, "invalid value")])
            .run().await.refused("rejected injection", "unsupported_input", NOT_KEPT);
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["run_schema_tests::codex_image_tests::codex_images_keep_provider_text_out_of_stderr", "--exact", "--nocapture"])
        .env(CHILD, "1").output().unwrap();
    for (stream, bytes) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        let text = String::from_utf8_lossy(bytes);
        assert!(!text.contains(SECRET) && !text.contains("data:image"), "{stream}: {text}");
    }
    crate::child_test::assert_ran_one_test(&output);
}

#[tokio::test]
async fn codex_images_report_how_the_turn_failed() {
    let error = |info: &str| json!({"message":SECRET, "codexErrorInfo":info});
    let failing = |steps: Vec<Value>| Server { turn: [turn_begins(), steps].concat(), ..Server::default() };
    let final_error = notify("error", json!({"threadId":THREAD, "turnId":TURN, "willRetry":false, "error":error("unauthorized")}));
    let retried = notify("error", json!({"threadId":THREAD, "turnId":TURN, "willRetry":true, "error":error("unauthorized")}));
    let other_turn = notify("turn/started", json!({"threadId":THREAD, "turn":{"id":"other"}}));
    let cases = [
        ("quota", failing(vec![turn_ended("failed", error("usageLimitExceeded"))]), "quota_exceeded"),
        ("unknown failure", failing(vec![turn_ended("failed", error("other"))]), "provider_error"),
        ("interrupted", failing(vec![turn_ended("interrupted", Value::Null)]), "provider_error"),
        ("final error", failing([vec![final_error], answer("answer", ANSWER), vec![turn_ended("completed", Value::Null)]].concat()), "auth_required"),
        ("rejected turn", Server { turn: vec![reject(7, "Not logged in")], ..Server::default() }, "auth_required"),
        ("another turn", failing(vec![other_turn]), "protocol_error"),
        ("no answer", failing(vec![turn_ended("completed", Value::Null)]), "protocol_error"),
        ("exit during the turn", failing(vec![json!({"exit":7})]), "protocol_error"),
    ];
    for (name, server, code) in cases {
        server.run().await.failed(name, code, "");
    }
    Server::turning([vec![retried], answer("answer", ANSWER)].concat()).run().await.answered("retried error");
    let outcome = Server { exit_code: 3, ..Server::default() }.run().await;
    assert_eq!(outcome.result["error"]["code"], "provider_error", "{}", outcome.result);
    let crashed = Server::accepting(vec![json!({"stderr":format!("Error: {SECRET}\n")}), json!({"exit":7})]);
    crashed.run().await.refused("exit during the hold", "provider_error", "before it accepted the images");
}

#[tokio::test]
async fn codex_images_refuse_a_record_over_the_limit() {
    // The fake limits the size of its script, so it repeats one block.
    let block = "A".repeat(1024 * 1024);
    let mut pieces = vec![json!("data:image/png;base64,")];
    pieces.extend(vec![json!({"$var":"block"}); 8]);
    let long = json!({"$concat":pieces});
    let server = Server::accepting(vec![injected(), kept(vec![json!({"type":"input_image", "image_url":long}), part("AAAB")])]);
    let server = Server { vars: json!({"block":block}), ..server };
    server.run().await.refused("record over 8 MiB", "protocol_error", "");
}

#[tokio::test]
async fn codex_images_report_live_usage() {
    let outcome = Server::turning([vec![tokens(167)], answer("answer", ANSWER)].concat()).run().await;
    outcome.answered("usage");
    let live: Vec<_> = outcome.frames.iter().filter(|frame| frame["kind"] == "usage").collect();
    assert_eq!(live[0]["usage_summary"]["input_tokens"], 167, "{live:?}");
    assert_eq!(outcome.result["usage_summary"]["turns"], 1, "{}", outcome.result);
}

#[tokio::test]
async fn codex_images_launch_in_the_private_folder_with_their_own_pins() {
    let outcome = Server::default().run().await;
    let launches: Vec<_> = outcome.observations.iter()
        .filter(|row| row["argv"][0] == "app-server" && row["argv"][1] == "--listen").collect();
    let [probe, images] = launches[..] else { panic!("{launches:?}") };
    let settings = |row: &Value| -> Vec<String> {
        row["argv"].as_array().unwrap().iter().map(|value| value.as_str().unwrap().to_owned())
            .filter(|value| value != "--config").collect()
    };
    let mut expected = settings(probe);
    assert_eq!(expected.iter().filter(|value| *value == "features.hooks=false").count(), 1);
    expected.retain(|value| value != "features.hooks=false");
    expected.extend([
        "features.unified_image_budget=true",
        "model_auto_compact_token_limit=1000000000",
        "model_post_turn_compact_threshold_percent=0",
        "agents.enabled=false",
        "features.multi_agent_v2=false",
    ].map(str::to_owned));
    assert_eq!(settings(images), expected);
    assert_eq!(images["cwd"], probe["cwd"]);
    let private = images["cwd"].as_str().unwrap();
    assert!(!std::path::Path::new(private).exists(), "the private folder outlived the run");
    assert!(!images["argv"].to_string().contains("workspace\""), "{images}");
    assert!(!outcome.observations.iter().any(|row| row["argv"][0] == "exec"));
}

#[tokio::test]
async fn codex_images_exclude_every_other_route() {
    type Edit = fn(&mut RunFrame);
    let edits: [(&str, Edit); 4] = [
        ("workspace_read", |request| request.permissions = "workspace_read".to_owned()),
        ("persistent", |request| request.persistent = true),
        ("answer deltas", |request| request.answer_deltas = true),
        ("usage guard", |request| request.usage_guard = guard(r#"{"weekly":80}"#, "refuse")),
    ];
    for (name, edit) in edits {
        let (fake, mut request) = Server::default().install();
        edit(&mut request);
        let result = TEST_IMAGE_ROUTE.scope((), drive(request, vec![], |_, _| ready(()))).await;
        assert_eq!(result["error"]["code"], "unsupported_input", "{name}: {result}");
        assert!(fake.observations().is_empty(), "{name}");
    }
}

#[tokio::test]
async fn codex_images_stay_closed_without_a_verified_row() {
    use crate::rules::run_rules::{TEST_ADMISSION_ROUTES, table::ADMISSION_ROUTES};
    let edited = |minimum: Option<Option<[u32; 3]>>| -> Vec<_> {
        ADMISSION_ROUTES.iter().copied().filter_map(|mut row| {
            if (row.0, row.1) == ("image_input", "codex") {
                row.6 = minimum?;
            }
            Some(row)
        }).collect()
    };
    for (name, rows, open) in [
        ("generated rows", ADMISSION_ROUTES.to_vec(), true),
        ("no row", edited(None), false),
        ("row without a minimum", edited(Some(None)), false),
    ] {
        let server = Server::default();
        let (fake, request) = server.install();
        let media = vec!["image/png"; server.data.len()];
        let helper = validator_fixture(fake.root.path(), vec![json!({"read_stdin":{}}), json!({"emit":media})]);
        let result = TEST_VALIDATOR_ARGV.scope(helper,
            TEST_ADMISSION_ROUTES.scope(rows, drive(request, vec![], |_, _| ready(())))).await;
        if open {
            assert_eq!(result["status"], "succeeded", "{name}: {result}");
        } else {
            assert_eq!(result["error"]["code"], "unsupported_input", "{name}: {result}");
        }
        assert_eq!(fake.observations().is_empty(), !open, "{name}");
    }
}
