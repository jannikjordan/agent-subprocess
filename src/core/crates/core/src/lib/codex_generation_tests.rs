//! Image generation from the run request to the terminal frame, against a
//! scripted App Server. A refusal before release has to leave no `turn/start`.

use super::*;
use crate::providers::codex_app_server::image_generation::{MANDATORY_CONFIG, MANDATORY_FEATURES};

#[path = "codex_template_tests.rs"]
mod templates;

const PIN: &str = "features.image_generation=true";
/// "AAAA" and "AAAB" are any bytes: the helper of these tests accepts them.
const DATA: &str = "AAAA";

fn features() -> Vec<Value> {
    MANDATORY_FEATURES.iter().map(|(name, enabled)| json!({"name":name, "enabled":enabled})).collect()
}

/// `config/read` of a launch that took every pin.
fn echoed_config() -> Value {
    let mut config = json!({});
    for (key, value) in MANDATORY_CONFIG {
        let mut entry = &mut config;
        for part in key.split('.') {
            entry = &mut entry[part];
        }
        *entry = serde_json::from_str(value).unwrap();
    }
    json!({"config":config, "origins":{}})
}

fn names() -> Vec<Value> {
    features().iter().map(|row| row["name"].clone()).collect()
}

fn image(id: &str, fields: Value) -> Value {
    let mut item = json!({"type":"imageGeneration", "id":id, "status":"completed", "result":DATA});
    item.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    notify("item/completed", json!({"threadId":THREAD, "turnId":TURN, "item":item}))
}

/// Only an `emit` step expands repeated text.
fn emitted(step: Value) -> Value {
    json!({"emit":step["send"]})
}

fn started_image(id: &str) -> Value {
    notify("item/started", json!({"threadId":THREAD, "turnId":TURN,
        "item":{"type":"imageGeneration", "id":id, "status":"in_progress", "result":""}}))
}

fn failed_image(id: &str, failure: Value) -> Value {
    image(id, json!({"status":"failed", "result":"", "failure":failure}))
}

fn limit(id: &str, resets_at: Value) -> Value {
    json!({"type":"usageLimitExceeded", "limitId":id, "resetsAt":resets_at})
}

fn server_row(name: &str, status: Value) -> Value {
    json!({"name":name, "runtimeStatus":status})
}

fn startup(status: &str) -> Value {
    notify("mcpServer/startupStatus/updated", json!({"name":"late", "status":status}))
}

fn turn(steps: Vec<Value>) -> Vec<Value> {
    [
        vec![
            respond(8, json!({"turn":{"id":TURN, "status":"inProgress"}})),
            notify("turn/started", json!({"threadId":THREAD, "turn":{"id":TURN, "status":"inProgress"}})),
        ],
        steps,
        vec![turn_ended("completed", Value::Null)],
    ]
    .concat()
}

struct Gen {
    config: Value,
    models: Value,
    /// `config` of the expected `thread/start`.
    thread_config: Value,
    opened: Value,
    features: Value,
    pages: Vec<Value>,
    held: Vec<Value>,
    turn: Vec<Value>,
    exit_code: i32,
    /// The template images of the request, and what Codex answers to them.
    /// Without an answer of its own, Codex records them as sent.
    templates: Vec<&'static str>,
    recorded: Option<Vec<Value>>,
    /// A script a test changed itself.
    replaced: Option<Vec<Value>>,
}

impl Default for Gen {
    fn default() -> Self {
        let mut opened = opened("gpt-vision", "low");
        opened["thread"]["environments"] = json!([]);
        opened.as_object_mut().unwrap().remove("isolatedDynamicTools");
        Self {
            config: echoed_config(),
            models: Server::default().models,
            thread_config: json!({"model_reasoning_effort":"low", "tools":{
                "image_generation":{"storage":"workspace"}, "experimental_request_user_input":{"enabled":false}}}),
            opened,
            features: json!({"data":features(), "nextCursor":null}),
            pages: vec![json!({"data":[], "nextCursor":null})],
            held: Vec::new(),
            turn: turn(vec![started_image("i1"), image("i1", json!({}))]),
            exit_code: 0,
            templates: Vec::new(),
            recorded: None,
            replaced: None,
        }
    }
}

impl Gen {
    fn turning(steps: Vec<Value>) -> Self {
        Self { turn: turn(steps), ..Self::default() }
    }

    fn servers(names: &[&str], pages: Vec<Value>) -> Self {
        let mut server = Self { pages, ..Self::default() };
        let listed: serde_json::Map<_, _> = names.iter()
            .map(|name| ((*name).to_owned(), json!({"command":"synthetic"}))).collect();
        server.config["config"]["mcp_servers"] = Value::Object(listed);
        server.thread_config["mcp_servers"] = Value::Object(names.iter()
            .map(|name| ((*name).to_owned(), json!({"enabled":false}))).collect());
        server
    }

    fn script(&self) -> Vec<Value> {
        let mut instructions = "Create the image the user asks for with the image generation tool. \
            Create only what was asked. Use no other tool and ask nothing back.".to_owned();
        let count = self.templates.len();
        if count > 0 {
            instructions += &format!(" The conversation holds exactly {count} template images. \
                Pass num_last_images_to_include={count} to the image generation tool.");
        }
        let mut names = names();
        if count > 0 {
            // Template runs also pin the image budget, listed in name order.
            names.insert(names.len() - 1, json!("unified_image_budget"));
        }
        let mut thread = json!({
            "ephemeral":true, "environments":[], "sandbox":"read-only", "approvalPolicy":"never",
            "modelProvider":"openai", "model":"gpt-vision", "config":self.thread_config,
            "baseInstructions":instructions, "developerInstructions":instructions,
        });
        if count > 0 {
            thread["experimentalRawEvents"] = json!(true);
        }
        let mut script = vec![
            json!({"expect":{"id":1, "method":"initialize"}}),
            respond(1, json!({})),
            json!({"expect":{"method":"initialized"}}),
            expect(2, "account/read", json!({"refreshToken":false})),
            respond(2, json!({"account":{"type":"chatgpt", "planType":"plus", "email":SECRET},
                "requiresOpenaiAuth":true})),
            expect(3, "config/read", json!({"includeLayers":false})),
            respond(3, self.config.clone()),
            expect(4, "model/list", json!({"limit":50, "cursor":null, "includeHidden":true})),
            respond(4, self.models.clone()),
            expect(5, "thread/start", thread),
            respond(5, self.opened.clone()),
            expect(6, "experimentalFeature/list", json!({"threadId":THREAD, "names":names, "limit":100})),
            respond(6, self.features.clone()),
        ];
        let mut id = 7;
        let mut cursor = Value::Null;
        for page in &self.pages {
            script.push(expect(id, "mcpServerStatus/list",
                json!({"threadId":THREAD, "detail":"toolsAndAuthOnly", "cursor":cursor})));
            // What happens during the hold arrives before the last reply.
            if page["nextCursor"].is_null() {
                script.extend(self.held.clone());
            }
            script.push(respond(id, page.clone()));
            cursor = page["nextCursor"].clone();
            id += 1;
        }
        if count > 0 {
            let content: Vec<_> = self.templates.iter().map(|data| {
                json!({"type":"input_image", "image_url":format!("data:image/png;base64,{data}")})
            }).collect();
            script.push(json!({"expect":{"id":id, "method":"thread/inject_items", "params":{"threadId":THREAD,
                "items":[{"type":"message", "role":"user", "content":content}]}},
                "capture":{"item":"/params/items/0/id"}}));
            script.extend(self.recorded.clone().unwrap_or_else(|| {
                vec![kept(self.templates.iter().map(|data| part(data)).collect()), respond(id, json!({}))]
            }));
            id += 1;
        }
        script.push(expect(id, "turn/start", json!({"threadId":THREAD, "input":[{"type":"text", "text":PROMPT}]})));
        script.extend(self.turn.iter().map(|step| {
            // The scripted turn is written for the reply of request 8.
            let mut step = step.clone();
            if step["send"]["id"] == 8 {
                step["send"]["id"] = json!(id);
            }
            step
        }));
        script
    }

    fn install(&self) -> (Fake, RunFrame, PathBuf) {
        let fake = Fake::new(Provider::Codex, true, Vec::new(), Vec::new());
        let path = fake.root.path().join("scenario.json");
        let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        scenario["session"] = json!({"select_argv":{"contains":[PIN]}, "script":self.replaced.clone().unwrap_or_else(|| self.script()),
            "exit_code":self.exit_code});
        fs::write(path, scenario.to_string()).unwrap();
        let artifacts = crate::system::platform::resolve(fake.root.path()).unwrap().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let mut request = fake.request(None, Permission::PromptOnly);
        request.selection = ModelSelection { model: Some("gpt-vision".to_owned()), effort: Some("low".to_owned()) };
        request.artifact_dir = Some(artifacts.to_str().unwrap().to_owned());
        request.images = self.templates.iter().map(|data| Image { data: (*data).to_owned() }).collect();
        (fake, request, artifacts)
    }

    async fn run(&self) -> Generated {
        let media = vec!["image/png"; self.templates.len().max(1)];
        self.run_with(|request, _| request, |_| vec![json!({"read_stdin":{}}), json!({"emit":media})],
            |_, _| ready(())).await
    }

    async fn run_with<C: Future<Output = ()>>(
        &self,
        edit: impl FnOnce(RunFrame, &std::path::Path) -> RunFrame,
        helper: impl FnOnce(&std::path::Path) -> Vec<Value>,
        control: impl FnOnce(mpsc::Sender<Inbound>, PathBuf) -> C,
    ) -> Generated {
        let (fake, request, artifacts) = self.install();
        let request = edit(request, &artifacts);
        let root = fake.root.path().to_owned();
        let helper = validator_fixture(&root, helper(&root));
        let frames = TEST_VALIDATOR_ARGV.scope(helper,
            Box::pin(written_frames(request, |sender| control(sender, root)))).await;
        assert!(!frames.contains(SECRET), "{frames}");
        let frames: Vec<Value> = frames.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let left = fs::read_dir(&artifacts).map(|entries| entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect()).unwrap_or_default();
        Generated {
            result: frames.last().unwrap()["result"].clone(),
            observations: fake.observations(),
            frames,
            left,
            _root: fake,
        }
    }
}

struct Generated {
    result: Value,
    frames: Vec<Value>,
    observations: Vec<Value>,
    /// What is in `artifact_dir` after the run.
    left: Vec<String>,
    _root: Fake,
}

impl Generated {
    fn sent(&self, method: &str) -> usize {
        self.observations.iter().filter(|row| row["received"]["method"] == method).count()
    }

    #[track_caller]
    fn published(&self, name: &str, count: usize) {
        assert_eq!(self.result["status"], "succeeded", "{name}: {}", self.result);
        let artifacts = self.result["artifacts"].as_array().unwrap();
        assert_eq!(artifacts.len(), count, "{name}");
        assert!(matches!(self.left.as_slice(), [folder] if folder.starts_with("images-")), "{name}: {:?}", self.left);
        for artifact in artifacts {
            let path = artifact["path"].as_str().unwrap();
            assert_eq!(fs::metadata(path).unwrap().len(), artifact["byte_count"].as_u64().unwrap(), "{name}");
            assert_eq!(artifact["media_type"], "image/png", "{name}");
        }
    }

    /// Every failure has its code and leaves `artifact_dir` empty.
    #[track_caller]
    fn failed(&self, name: &str, code: &str, reason: &str) {
        assert_eq!(self.result["error"]["code"], code, "{name}: {}", self.result);
        assert_eq!(self.result["error"]["reason"].as_str().unwrap_or(""), reason, "{name}: {}", self.result);
        assert!(self.result.get("artifacts").is_none(), "{name}");
        assert!(self.left.is_empty(), "{name}: {:?}", self.left);
    }

    #[track_caller]
    fn refused(&self, name: &str, reason: &str) {
        self.failed(name, "unsupported_setting", reason);
        assert_eq!(self.sent("turn/start"), 0, "{name}");
    }
}

#[tokio::test]
async fn codex_generation_publishes_images_with_or_without_text() {
    let large = json!({"$repeat":"a", "count":9 * 1024 * 1024});
    let two = vec![image("i1", json!({})), image("i2", json!({"result":"AAAB", "savedPath":"/never/opened"}))];
    let cases = [
        ("one image", Gen::default(), 1),
        ("two images", Gen::turning(two), 2),
        ("above 8 MiB", Gen::turning(vec![emitted(image("i1", json!({"revisedPrompt":large})))]), 1),
        ("empty text", Gen::turning([answer("a", ""), vec![image("i1", json!({}))]].concat()), 1),
        ("repeated completion", Gen::turning(vec![image("i1", json!({})), image("i1", json!({}))]), 1),
        ("failure then success", Gen::turning(vec![
            failed_image("i0", limit("image_gen", json!(1_900_000_000))), image("i1", json!({}))]), 1),
        ("async message", Gen::turning(vec![
            notify("item/completed", json!({"threadId":THREAD, "turnId":TURN, "item":{
                "type":"agentMessage", "id":"m", "delivery":"async", "text":SECRET}})),
            image("i1", json!({}))]), 1),
    ];
    for (name, server, count) in cases {
        let outcome = server.run().await;
        outcome.published(name, count);
        assert_eq!(outcome.sent("turn/start"), 1, "{name}");
    }
    let outcome = Gen::turning([answer("a", ANSWER), vec![image("i1", json!({}))]].concat()).run().await;
    assert_eq!(outcome.result["text"], ANSWER);
}

#[tokio::test]
async fn codex_generation_switches_the_configured_servers_off() {
    let names = ["with.dot", "with space", "quo\"te", "back\\slash"];
    let rows: Vec<_> = names.iter().map(|name| server_row(name, json!("disabled"))).collect();
    let paged = vec![
        json!({"data":rows[..2], "nextCursor":"c1"}),
        json!({"data":rows[2..], "nextCursor":null}),
    ];
    Gen::servers(&names, paged).run().await.published("two pages", 1);
    Gen { held: vec![startup("disabled")], ..Gen::default() }.run().await.published("disabled notice", 1);

    let listed = |rows: Value| Gen::servers(&["a"], vec![json!({"data":rows, "nextCursor":null})]);
    let page = |data: Value, next: Value| json!({"data":data, "nextCursor":next});
    let row = |status: Value| server_row("a", status);
    let cases = [
        ("connected", listed(json!([row(json!("connected"))]))),
        ("null status", listed(json!([row(Value::Null)]))),
        ("no status", listed(json!([{"name":"a"}]))),
        ("unknown status", listed(json!([row(json!("asleep"))]))),
        ("duplicate", listed(json!([row(json!("disabled")), row(json!("disabled"))]))),
        ("no name", listed(json!([{"runtimeStatus":"disabled"}]))),
        ("appeared later", listed(json!([row(json!("disabled")), server_row("new", json!("connected"))]))),
        ("no cursor member", Gen::servers(&["a"], vec![json!({"data":[]})])),
        ("bad second page", Gen::servers(&["a"], vec![
            page(json!([]), json!("c1")), page(json!([row(json!("connected"))]), Value::Null)])),
        ("repeated cursor", Gen::servers(&["a"], vec![
            page(json!([]), json!("c1")), page(json!([]), json!("c1"))])),
        ("notice before release", Gen { held: vec![startup("starting")], ..Gen::default() }),
    ];
    for (name, server) in cases {
        let outcome = server.run().await;
        outcome.refused(name, "tools_not_isolated");
        assert!(outcome.result["error"]["message"].as_str().unwrap().contains("prompt was not sent"), "{name}");
    }
    let outcome = Gen::turning(vec![startup("ready"), image("i1", json!({}))]).run().await;
    outcome.failed("notice after release", "unsupported_setting", "tools_not_isolated");
    assert!(!outcome.result["error"]["message"].as_str().unwrap().contains("not sent"));
}

#[tokio::test]
async fn codex_generation_reads_every_setting_back() {
    type Edit = fn(&mut Gen);
    let isolated: [(&str, Edit); 11] = [
        ("feature wrong", |g| g.features["data"][0]["enabled"] =
            json!(!g.features["data"][0]["enabled"].as_bool().unwrap())),
        ("feature missing", |g| { g.features["data"].as_array_mut().unwrap().pop(); }),
        ("feature twice", |g| { let row = g.features["data"][0].clone();
            g.features["data"].as_array_mut().unwrap().push(row); }),
        ("feature not a boolean", |g| g.features["data"][0]["enabled"] = json!("false")),
        ("feature cursor", |g| g.features["nextCursor"] = json!("more")),
        ("skill instructions", |g| g.config["config"]["skills"]["include_instructions"] = json!(true)),
        ("cloud skills", |g| g.config["config"]["cloud"]["skills"]["enabled"] = json!(true)),
        ("sub-agents", |g| g.config["config"]["agents"]["enabled"] = json!(true)),
        ("notify", |g| g.config["config"]["notify"] = json!(["run"])),
        ("environment", |g| g.opened["thread"]["environments"] = json!([{"id":"local"}])),
        ("sandbox", |g| g.opened["sandbox"]["type"] = json!("workspaceWrite")),
    ];
    for (name, edit) in isolated {
        let mut server = Gen::default();
        edit(&mut server);
        server.run().await.refused(name, "tools_not_isolated");
    }
    let mut endpoint = Gen::default();
    endpoint.config["config"]["chatgpt_base_url"] = json!(SECRET);
    let outcome = endpoint.run().await;
    assert_eq!(outcome.sent("turn/start"), 0);
    assert_eq!(outcome.result["status"], "failed");

    let mut text_model = Gen::default();
    text_model.models = json!({"data":[model("gpt-vision", true, json!(["text"]))], "nextCursor":null});
    text_model.run().await.refused("text model", "capability_missing");
}

#[tokio::test]
async fn codex_generation_classifies_only_typed_failures() {
    let prose = || json!({"message":"usage limit reached, please log in"});
    let untyped = image("i1", json!({"status":"failed", "result":"", "error":prose(),
        "failure":{"type":"other", "message":"usage limit; unauthorized"}}));
    let cases = [
        ("untyped item", Gen::turning(vec![untyped]), "image_generation_failed", "request_failed"),
        ("unknown limit", Gen::turning(vec![failed_image("i1", limit("other", json!(1_900_000_000)))]),
            "image_generation_failed", "request_failed"),
        ("no image call", Gen::turning(answer("a", ANSWER)), "image_generation_failed", "no_image"),
        ("never finished", Gen::turning(vec![started_image("i1")]), "protocol_error", ""),
        ("changed completion", Gen::turning(vec![image("i1", json!({})), image("i1", json!({"result":"AAAB"}))]),
            "protocol_error", ""),
        ("unknown status", Gen::turning(vec![image("i1", json!({"status":"paused"}))]), "protocol_error", ""),
        ("turn error prose", Gen { turn: [turn(Vec::new())[..2].to_vec(),
            vec![turn_ended("failed", prose())]].concat(), ..Gen::default() }, "provider_error", ""),
        ("error notification", Gen::turning(vec![notify("error", json!({"threadId":THREAD, "turnId":TURN,
            "willRetry":false, "error":prose()})), image("i1", json!({}))]), "provider_error", ""),
        ("typed turn error", Gen { turn: [turn(Vec::new())[..2].to_vec(), vec![turn_ended("failed",
            json!({"message":SECRET, "codexErrorInfo":"usageLimitExceeded"}))]].concat(), ..Gen::default() },
            "quota_exceeded", ""),
        ("rejected prompt", Gen { turn: vec![reject(8, "usage limit")], ..Gen::default() }, "provider_error", ""),
        ("exit code", Gen { exit_code: 1, turn: turn([vec![json!({"stderr":"usage limit; please log in"})],
            vec![image("i1", json!({}))]].concat()), ..Gen::default() }, "provider_error", ""),
        ("too many", Gen::turning((0..11).map(|n| image(&format!("i{n}"), json!({}))).collect()),
            "image_generation_failed", "invalid_image"),
        ("bad base64", Gen::turning(vec![image("i1", json!({"result":"A*=="}))]),
            "image_generation_failed", "invalid_image"),
        ("file reference", Gen::turning(vec![image("i1", json!({"fileId":"file-1"}))]),
            "image_generation_failed", "invalid_image"),
        ("bad image beside a good one", Gen::turning(vec![
            image("i1", json!({})), image("i2", json!({"result":""}))]),
            "image_generation_failed", "invalid_image"),
        ("tool call", Gen::turning(vec![item("item/started", "mcpToolCall", "t", "")]), "permission_denied", ""),
        ("file change", Gen::turning(vec![item("item/started", "fileChange", "t", "")]), "permission_denied", ""),
        ("command", Gen::turning(vec![item("item/started", "commandExecution", "t", "")]), "permission_denied", ""),
        ("sub-agent", Gen::turning(vec![item("item/started", "collabAgentToolCall", "t", "")]),
            "permission_denied", ""),
        ("compaction", Gen::turning(vec![item("item/started", "contextCompaction", "t", "")]),
            "protocol_error", ""),
    ];
    for (name, server, code, reason) in cases {
        server.run().await.failed(name, code, reason);
    }
}

#[tokio::test]
async fn codex_generation_reports_the_image_limit_with_a_plausible_reset() {
    for (resets_at, expected) in [
        (json!(1_900_000_000), json!("2030-03-17T17:46:40+00:00")),
        (Value::Null, Value::Null),
        (json!("soon"), Value::Null),
        (json!(12), Value::Null),
    ] {
        let server = Gen::turning([vec![failed_image("i1", limit("imagegen_premium", resets_at.clone()))],
            answer("a", ANSWER)].concat());
        let outcome = server.run().await;
        outcome.failed("limit", "quota_exceeded", "image_limit");
        assert_eq!(outcome.result["error"]["tool"], "image_generation");
        assert_eq!(outcome.result["error"]["resets_at"], expected, "{resets_at}");
        // The answer still goes out before the failure.
        assert!(outcome.frames.iter().any(|frame| frame["kind"] == "answer_snapshot"));
    }
    let mixed = Gen::turning(vec![failed_image("i1", Value::Null),
        failed_image("i2", limit("image_gen", Value::Null))]);
    mixed.run().await.failed("limit wins", "quota_exceeded", "image_limit");
}

#[tokio::test]
async fn codex_generation_publishes_nothing_unless_the_end_is_clean() {
    Gen::default()
        .run_with(|request, _| request, |_| vec![json!({"read_stdin":{}}), json!({"exit":3})], |_, _| ready(()))
        .await
        .failed("helper refuses", "image_generation_failed", "invalid_image");
    for (name, frame, code) in [
        ("cancel while checking", Inbound::Cancel, "cancelled"),
        ("invalid frame while checking", Inbound::Invalid, "invalid_request"),
    ] {
        let helper = |_: &std::path::Path| vec![json!({"touch":"checking"}), json!({"sleep_ms":20_000})];
        let outcome = Gen::default().run_with(|request, _| request, helper, |sender, root| async move {
            wait_fixture(&root.join("checking")).await;
            sender.send(frame).await.unwrap();
        }).await;
        outcome.failed(name, code, "");
    }
    let held = Gen { held: vec![json!({"sleep_ms":20_000})], ..Gen::default() };
    held.run_with(|mut request, _| { request.deadline_seconds = 3.0; request }, |_| Vec::new(), |_, _| ready(()))
        .await
        .failed("deadline before the prompt", "timeout", "");
}

#[tokio::test]
async fn codex_generation_refuses_an_unknown_method_and_stops_during_a_call() {
    let mut server = Gen::default();
    server.pages = vec![json!({"data":[], "nextCursor":null})];
    let mut script = server.script();
    let reply = script.iter().position(|step| step["send"]["id"] == 7).unwrap();
    script[reply] = reject(7, "usage limit, please log in");
    server.replaced = Some(script);
    server.run().await.refused("unknown method", "capability_missing");

    for (name, frame, code, at_turn) in [
        ("cancel during the call", Inbound::Cancel, "cancelled", true),
        ("invalid frame before the prompt", Inbound::Invalid, "invalid_request", false),
    ] {
        let wait = vec![json!({"touch":"waiting"}), json!({"sleep_ms":20_000})];
        let server = if at_turn {
            Gen::turning([vec![started_image("i1")], wait].concat())
        } else {
            Gen { held: wait, ..Gen::default() }
        };
        let outcome = server.run_with(|request, _| request, |_| Vec::new(), |sender, root| async move {
            wait_fixture(&root.join("waiting")).await;
            sender.send(frame).await.unwrap();
        }).await;
        outcome.failed(name, code, "");
        assert_eq!(outcome.sent("turn/start"), usize::from(at_turn), "{name}");
    }
}

#[tokio::test]
async fn codex_generation_wants_every_configured_server_listed() {
    Gen::servers(&["a"], vec![json!({"data":[], "nextCursor":null})])
        .run().await.refused("omitted server", "tools_not_isolated");
}

#[tokio::test]
async fn codex_generation_startup_replies_are_classified_as_settings() {
    let mut routed = Gen::default();
    routed.config["config"]["model_provider"] = json!("other");
    routed.run().await.refused("another route", "tools_not_isolated");
    Gen { models: json!({"data":"none"}), ..Gen::default() }
        .run().await.refused("broken catalog", "capability_missing");
    for (name, path) in [("path", Some(json!("/history"))), ("no path", None)] {
        let mut server = Gen::default();
        let thread = server.opened["thread"].as_object_mut().unwrap();
        match path {
            Some(path) => thread.insert("path".to_owned(), path),
            None => thread.remove("path"),
        };
        server.run().await.refused(name, "tools_not_isolated");
    }
}

fn settings_notice(changes: Value) -> Value {
    let mut settings = json!({"environments":[], "approvalPolicy":"never", "model":"gpt-vision",
        "modelProvider":"openai", "effort":"low", "sandboxPolicy":{"type":"readOnly", "networkAccess":false}});
    settings.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
    notify("thread/settings/updated", json!({"threadId":THREAD, "threadSettings":settings}))
}

#[tokio::test]
async fn codex_generation_settings_may_only_repeat_what_was_asked() {
    Gen { held: vec![settings_notice(json!({}))], ..Gen::default() }.run().await.published("equal", 1);
    Gen::turning(vec![settings_notice(json!({})), image("i1", json!({}))]).run().await.published("equal later", 1);
    for changes in [json!({"environments":null, "effort":null}), json!({"newField":true}),
        json!({"sandboxPolicy":{"type":"readOnly"}})]
    {
        Gen { held: vec![settings_notice(changes.clone())], ..Gen::default() }
            .run().await.published(&changes.to_string(), 1);
    }
    let deviations = [
        json!({"environments":[{"environmentId":"local"}]}),
        json!({"approvalPolicy":"on-request"}),
        json!({"sandboxPolicy":{"type":"workspaceWrite"}}),
        json!({"sandboxPolicy":{"type":"readOnly", "networkAccess":true}}),
        json!({"model":"other"}),
        json!({"modelProvider":"other"}),
        json!({"effort":"high"}),
        json!({"approvalPolicy":null}),
        json!({"sandboxPolicy":null}),
        json!({"model":null}),
        json!({"modelProvider":null}),
        json!({"sandboxPolicy":{"type":"readOnly", "networkAccess":null}}),
        json!({"sandboxPolicy":{"type":"readOnly", "networkAccess":"true"}}),
    ];
    for changes in deviations {
        let name = changes.to_string();
        Gen { held: vec![settings_notice(changes.clone())], ..Gen::default() }
            .run().await.refused(&name, "tools_not_isolated");
        let outcome = Gen::turning(vec![settings_notice(changes), image("i1", json!({}))]).run().await;
        outcome.failed(&name, "unsupported_setting", "tools_not_isolated");
    }
}

#[tokio::test]
async fn codex_generation_takes_only_the_items_of_its_turn() {
    let elsewhere = |turn: &str, item: Value| notify("item/completed",
        json!({"threadId":THREAD, "turnId":turn, "item":item}));
    let other = json!({"type":"imageGeneration", "id":"i2", "status":"completed", "result":DATA});
    let note = json!({"type":"agentMessage", "id":"m", "delivery":"async", "text":"working"});
    for (name, step) in [("other image", elsewhere("turn-2", other)), ("other note", elsewhere("turn-2", note))] {
        Gen::turning(vec![image("i1", json!({})), step]).run().await.failed(name, "protocol_error", "");
    }
    let after = |step: Value| {
        let mut server = Gen::default();
        server.turn.push(step);
        server
    };
    after(image("i1", json!({}))).run().await.published("replay after the turn", 1);
    after(image("i2", json!({}))).run().await.failed("image after the turn", "protocol_error", "");
    let working = |text: &str| notify("item/completed", json!({"threadId":THREAD, "turnId":TURN,
        "item":{"type":"agentMessage", "id":"m", "delivery":"async", "text":text}}));
    let mut repeated = Gen::turning(vec![working("working"), image("i1", json!({}))]);
    repeated.turn.push(working("working"));
    repeated.run().await.published("note replayed after the turn", 1);
    let nameless = notify("item/completed", json!({"threadId":THREAD, "turnId":TURN,
        "item":{"type":"agentMessage", "delivery":"async", "text":"working"}}));
    Gen::turning(vec![nameless, image("i1", json!({}))])
        .run().await.failed("note without an ID", "protocol_error", "");
    after(working("late")).run().await.failed("new note after the turn", "protocol_error", "");
    let mut changed = Gen::turning(vec![working("working"), image("i1", json!({}))]);
    changed.turn.push(working("changed"));
    changed.run().await.failed("changed note after the turn", "protocol_error", "");
}

#[tokio::test]
async fn codex_generation_counts_calls_when_they_start() {
    let many = (0..11).map(|n| started_image(&format!("i{n}"))).collect();
    Gen::turning(many).run().await.failed("eleven started", "image_generation_failed", "invalid_image");
    let odd = notify("item/started", json!({"threadId":THREAD, "turnId":TURN,
        "item":{"type":"imageGeneration", "id":"i1", "status":"completed", "result":""}}));
    Gen::turning(vec![odd]).run().await.failed("started as completed", "protocol_error", "");
}

#[tokio::test]
async fn codex_generation_never_replaces_what_has_its_name() {
    let destination = TemporaryDirectory::for_test();
    let folder = crate::system::platform::resolve(destination.path()).unwrap();
    let taken = folder.join("images-taken");
    fs::create_dir(&taken).unwrap();
    fs::write(taken.join("kept"), "kept").unwrap();
    let shared = folder.to_str().unwrap().to_owned();
    let server = Gen::default();
    let run = server.run_with(move |mut request, _| { request.artifact_dir = Some(shared); request },
        |_| vec![json!({"read_stdin":{}}), json!({"emit":["image/png"]})], |_, _| ready(()));
    let outcome = crate::run::artifacts::TEST_FOLDER_NAME.scope("taken".to_owned(), Box::pin(run)).await;
    outcome.failed("name collision", "image_generation_failed", "artifact_write");
    assert_eq!(fs::read(taken.join("kept")).unwrap(), b"kept");
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn codex_generation_keeps_the_left_over_note_beside_a_later_invalid_frame() {
    use std::os::unix::fs::PermissionsExt;
    fn set_mode(artifacts: &std::path::Path, mode: u32) {
        for entry in fs::read_dir(artifacts).unwrap() {
            fs::set_permissions(entry.unwrap().path(), fs::Permissions::from_mode(mode)).unwrap();
        }
    }
    let helper = |_: &std::path::Path| vec![json!({"touch":"checking"}), json!({"sleep_ms":20_000})];
    let outcome = Gen::default().run_with(|request, _| request, helper, |sender, root| async move {
        wait_fixture(&root.join("checking")).await;
        set_mode(&root.join("artifacts"), 0o500);
        sender.send(Inbound::Invalid).await.unwrap();
    }).await;
    set_mode(&outcome._root.root.path().join("artifacts"), 0o700);
    assert_eq!(outcome.result["error"]["code"], "invalid_request");
    let message = outcome.result["error"]["message"].as_str().unwrap();
    assert!(message.contains(".partial folder"), "{message}");
}

#[tokio::test]
async fn codex_generation_needs_a_usable_destination() {
    for name in ["missing", "a file", "relative"] {
        let outcome = Gen::default().run_with(|mut request, artifacts| {
            request.artifact_dir = Some(match name {
                "missing" => artifacts.join("absent").to_str().unwrap().to_owned(),
                "a file" => {
                    fs::write(artifacts.with_file_name("file"), "").unwrap();
                    artifacts.with_file_name("file").to_str().unwrap().to_owned()
                }
                _ => "artifacts".to_owned(),
            });
            request
        }, |_| Vec::new(), |_, _| ready(())).await;
        outcome.failed(name, "invalid_request", "invalid");
        assert!(outcome.observations.is_empty(), "{name}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let outcome = Gen::default().run_with(|request, artifacts| {
            fs::set_permissions(artifacts, fs::Permissions::from_mode(0o555)).unwrap();
            request
        }, |_| Vec::new(), |_, _| ready(())).await;
        outcome.failed("read only", "image_generation_failed", "artifact_write");
    }
}

#[tokio::test]
async fn codex_generation_runs_in_one_folder_stay_apart() {
    let destination = TemporaryDirectory::for_test();
    let folder = crate::system::platform::resolve(destination.path()).unwrap();
    let run = || async {
        let shared = folder.to_str().unwrap().to_owned();
        Gen::default().run_with(move |mut request, _| { request.artifact_dir = Some(shared); request },
            |_| vec![json!({"read_stdin":{}}), json!({"emit":["image/png"]})], |_, _| ready(())).await
    };
    let (first, second) = tokio::join!(run(), run());
    assert_ne!(first.result["artifacts"][0]["path"], second.result["artifacts"][0]["path"]);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
}
