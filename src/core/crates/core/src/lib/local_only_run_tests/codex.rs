//! Codex runs in "local calls only" against a scripted App Server, through the
//! dispatcher: the thread is proven before the prompt, a kept chat is resumed,
//! and a report that contradicts the proof ends the run.

use super::super::codex_image_tests::{THREAD, TURN, answer, notify, respond, turn_ended};
use super::super::codex_quota_replies;
use super::routes::{claims, dispatch, dispatch_cancelling, dispatch_heard, launcher, run_frame, scoped};
use super::*;
use crate::providers::codex_local_only_settings;
use crate::run::operation::TEST_KILLED_BEFORE_FINISH;
use crate::system::claims::TEST_REMOVAL_FAILS;
use crate::system::policy::{LocalOnly, Source};
use std::path::{Path, PathBuf};

/// An argument every App Server of the mode takes.
const MODE_PIN: &str = "agents.enabled=false";
const ANSWERED: &str = "Synthetic Codex answer.";

mod compact;
mod dotenv;
mod proof;
mod stream;

/// One scripted App Server of a run, part by part.
struct Server {
    /// The account folder the App Server reports.
    home: String,
    requirements: Value,
    layers: Value,
    config: Value,
    features: Value,
    servers: Value,
    opened: Value,
    resumed: bool,
    /// What Codex reports while the thread is being checked.
    held: Vec<Value>,
    /// What Codex sends before it answers `turn/start`.
    early: Vec<Value>,
    /// What follows the prompt.
    turn: Vec<Value>,
}

fn settings() -> Vec<String> {
    codex_local_only_settings("/private")
}

/// `config/read` of a launch that took every setting.
fn echoed() -> Value {
    let mut config = json!({});
    for (key, value) in settings().iter().filter_map(|setting| setting.split_once('=')) {
        if key.starts_with("features.") || matches!(key, "log_dir" | "projects") {
            continue;
        }
        let mut entry = &mut config;
        for part in key.split('.') {
            entry = &mut entry[part];
        }
        *entry = match value.strip_prefix('\'').and_then(|rest| rest.strip_suffix('\'')) {
            Some(text) => json!(text),
            None => serde_json::from_str(value).unwrap_or_else(|_| json!(value)),
        };
    }
    config
}

fn features() -> Vec<Value> {
    settings().iter()
        .filter_map(|setting| setting.strip_prefix("features.")?.split_once('='))
        .map(|(name, value)| {
            json!({"name":name, "enabled":value == "true", "defaultEnabled":true})
        })
        .collect()
}

impl Server {
    fn new() -> Self {
        let mut turn = vec![
            notify("turn/started", json!({"threadId":THREAD,
                "turn":{"id":TURN, "status":"inProgress"}})),
        ];
        turn.extend(answer("answer", ANSWERED));
        turn.push(turn_ended("completed", Value::Null));
        Self {
            home: "@HOME@".to_owned(),
            requirements: json!({"requirements":null}),
            layers: json!([{"name":{"type":"sessionFlags"}}, {"name":{"type":"user"}},
                {"name":{"type":"system"}},
                {"name":{"type":"project"}, "disabledReason":"untrusted"}]),
            config: echoed(),
            features: json!({"data":features(), "nextCursor":null}),
            servers: json!({"data":[], "nextCursor":null}),
            opened: json!({"thread":{"id":THREAD, "ephemeral":true, "path":null,
                    "environments":[], "modelProvider":"openai"},
                "model":"gpt-small", "modelProvider":"openai", "reasoningEffort":"low",
                "approvalPolicy":"never", "sandbox":{"type":"readOnly", "networkAccess":false},
                "serviceTier":null, "instructionSources":[]}),
            resumed: false,
            held: Vec::new(),
            early: Vec::new(),
            turn,
        }
    }

    fn kept(mut self) -> Self {
        self.opened["thread"]["ephemeral"] = json!(false);
        self.opened["thread"]["path"] = json!("@HOME@/sessions/rollout.jsonl");
        self
    }

    fn resumed() -> Self {
        Self { resumed: true, ..Self::new().kept() }
    }

    fn feature(&mut self, name: &str, enabled: bool) {
        let rows = self.features["data"].as_array_mut().unwrap();
        rows.retain(|row| row["name"] != name);
        rows.push(json!({"name":name, "enabled":enabled, "defaultEnabled":true}));
    }

    fn answers(&mut self, text: &str) {
        let mut turn = vec![self.turn[0].clone()];
        turn.extend(answer("answer", text));
        turn.push(turn_ended("completed", Value::Null));
        self.turn = turn;
    }

    fn script(&self) -> Vec<Value> {
        let asked = |id: u64, method: &str| json!({"expect":{"id":id, "method":method}});
        let open = if self.resumed { "thread/resume" } else { "thread/start" };
        let model = json!({"id":"gpt-small", "model":"gpt-small", "displayName":"Fixture",
            "hidden":false, "isDefault":true, "defaultReasoningEffort":"low",
            "inputModalities":["text"],
            "supportedReasoningEfforts":[{"reasoningEffort":"low"}]});
        let mut script = vec![
            asked(1, "initialize"),
            respond(1, json!({"codexHome":self.home})),
            json!({"expect":{"method":"initialized"}}),
            asked(2, "account/read"),
            respond(2, json!({"account":{"type":"chatgpt", "planType":"plus"},
                "requiresOpenaiAuth":true})),
            asked(3, "config/read"),
            respond(3, json!({"config":self.config, "layers":self.layers, "origins":{}})),
            asked(4, "configRequirements/read"),
            respond(4, self.requirements.clone()),
            asked(5, "model/list"),
            respond(5, json!({"data":[model], "nextCursor":null})),
            asked(6, open),
            respond(6, self.opened.clone()),
            asked(7, "experimentalFeature/list"),
            respond(7, self.features.clone()),
            asked(8, "mcpServerStatus/list"),
        ];
        script.extend(self.held.clone());
        script.push(respond(8, self.servers.clone()));
        script.push(asked(9, "turn/start"));
        script.extend(self.early.clone());
        script.push(respond(9, json!({"turn":{"id":TURN, "status":"inProgress"}})));
        script.extend(self.turn.clone());
        script
    }

    fn install(&self, fake: &Fake) {
        install_script(fake, self.script());
    }
}

fn account_folder(fake: &Fake) -> PathBuf {
    fs::canonicalize(fake.root.path()).unwrap().join(".codex")
}

/// What an account probe of the mode adds after its handshake.
fn asks_requirements() -> [Value; 2] {
    let id = "local-only-requirements";
    [
        json!({"expect":{"id":id, "method":"configRequirements/read"}}),
        json!({"emit":{"id":id, "result":{"requirements":null}}}),
    ]
}

/// The account process before a run.
fn account_scripts(home: &Path) -> Value {
    let mut script = vec![
        json!({"expect":{"id":1, "method":"initialize"}}),
        json!({"emit":{"id":1, "result":{"codexHome":home}}}),
        json!({"expect":{"method":"initialized"}}),
    ];
    script.extend(asks_requirements());
    script.push(json!({"expect":{"id":2, "method":"account/read"}}));
    script.push(json!({"emit":{"id":2, "result":{"account":{"type":"chatgpt", "planType":"plus"},
        "requiresOpenaiAuth":true}}}));
    json!([script])
}

fn install_script(fake: &Fake, script: Vec<Value>) {
    let home = json!(account_folder(fake).to_str().unwrap()).to_string();
    let script = Value::from(script).to_string().replace("@HOME@", home.trim_matches('"'));
    let script: Value = serde_json::from_str(&script).unwrap();
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for index in 0..2 {
        let _ = fs::remove_file(fake.root.path().join(format!("claimed-{index}")));
    }
    scenario["session"] = json!({"select_argv":{"contains":[MODE_PIN]},
        "first":account_scripts(&account_folder(fake)), "script":script});
    scenario["record_env"] = json!(["CODEX_EXEC_SERVER_URL"]);
    fs::write(path, scenario.to_string()).unwrap();
}

/// Without the mode the account process asks nothing about the computer.
fn without_first(fake: &Fake) {
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["session"].as_object_mut().unwrap().remove("first");
    fs::write(path, scenario.to_string()).unwrap();
}

fn host() -> Fake {
    let fake = Fake::new(Provider::Codex, true, Vec::new(), Vec::new());
    fs::create_dir(fake.root.path().join(".codex")).unwrap();
    fake
}

async fn run(fake: &Fake, server: &Server, extra: Value) -> Value {
    server.install(fake);
    let mut frame = json!({"provider":"codex"});
    frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    dispatch(fake, run_frame(fake, &frame), true).await
}

fn sent(fake: &Fake, method: &str) -> Vec<Value> {
    fake.observations().into_iter()
        .filter(|row| row["received"]["method"] == method)
        .map(|row| row["received"]["params"].clone())
        .collect()
}

/// Over once the fake was sent `method`, and a while later.
fn received(fake: &Fake, method: &'static str, later: Duration) -> impl Future<Output = ()> + Send + 'static {
    let path = fake.root.path().join("observations.jsonl");
    async move {
        while !fs::read_to_string(&path).unwrap_or_default().contains(method) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(later).await;
    }
}

fn entries(fake: &Fake) -> Vec<PathBuf> {
    let directory = crate::system::claims::CLAIM_DIRECTORY_COMPONENTS.iter()
        .take(2)
        .fold(claims(fake), |path, part| path.join(part));
    fs::read_dir(directory).map_or_else(|_| Vec::new(), |listed| {
        listed.map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "entry"))
            .collect()
    })
}

#[tokio::test]
async fn route_codex_prompt_only() {
    let fake = host();
    let result = run(&fake, &Server::new(), json!({})).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["text"], ANSWERED);
    let opened = &sent(&fake, "thread/start")[0];
    assert_eq!(opened["environments"], json!([]), "{opened}");
    assert_eq!(opened["ephemeral"], true);
    assert!(opened.get("baseInstructions").is_none(), "{opened}");
    assert_eq!(sent(&fake, "turn/start")[0]["environments"], json!([]));
    let session = fake.observations().into_iter()
        .find(|row| row["kind"] == "session" && row["argv"].is_array())
        .unwrap();
    assert_eq!(session["env"]["CODEX_EXEC_SERVER_URL"], "none");
    let argv: Vec<String> = serde_json::from_value(session["argv"].clone()).unwrap();
    for pin in ["features.code_mode_host=false", "features.shell_tool=false"] {
        assert!(argv.iter().any(|word| word == pin), "{pin}: {argv:?}");
    }
    assert!(entries(&fake).is_empty());
}

#[tokio::test]
async fn a_kept_codex_chat_is_resumed_from_its_entry() {
    let fake = host();
    let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    assert_eq!(entries(&fake).len(), 1);
    let mut server = Server::resumed();
    server.held = vec![notify("thread/tokenUsage/updated", json!({"threadId":THREAD,
        "turnId":"before", "tokenUsage":{"total":{"inputTokens":100, "cachedInputTokens":0,
        "outputTokens":10, "reasoningOutputTokens":0}}}))];
    // Codex confirms the totals of a turn after it, as the final reading.
    server.turn.push(notify("thread/tokenUsage/updated", json!({"threadId":THREAD,
        "turnId":TURN, "tokenUsage":{"total":{"inputTokens":130, "cachedInputTokens":0,
        "outputTokens":15, "reasoningOutputTokens":0}}})));
    let extra = json!({"session":"persistent", "resume_session_id":THREAD, "run_usage":true});
    let result = run(&fake, &server, extra).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    let resumed = &sent(&fake, "thread/resume")[0];
    assert_eq!(resumed["threadId"], THREAD, "{resumed}");
    assert_eq!(resumed["excludeTurns"], true);
    assert!(resumed.get("environments").is_none(), "{resumed}");
    assert_eq!(result["usage_summary"]["input_tokens"], 30, "{result}");
    assert_eq!(entries(&fake).len(), 1);
}

#[tokio::test]
async fn a_thread_that_is_not_kept_as_asked_keeps_the_prompt_back() {
    let fake = host();
    let result = run(&fake, &Server::new(), json!({"session":"persistent"})).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(sent(&fake, "turn/start").is_empty());
    assert!(entries(&fake).is_empty());
}

#[tokio::test]
async fn an_earlier_chat_without_an_entry_is_not_resumed() {
    let fake = host();
    let extra = json!({"session":"persistent", "resume_session_id":THREAD});
    let result = run(&fake, &Server::resumed(), extra).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(fake.observations().is_empty(), "no process may start");
}

/// The run ends without its prompt and names the mode's refusal.
async fn assert_held_back(name: &str, change: impl FnOnce(&Fake, &mut Server)) {
    let fake = host();
    let mut server = Server::new();
    change(&fake, &mut server);
    let result = run(&fake, &server, json!({"deadline_seconds":5.0})).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{name}: {result}");
    assert!(sent(&fake, "turn/start").is_empty(), "{name}");
}

type Change = fn(&Fake, &mut Server);

#[tokio::test]
async fn a_looser_codex_report_keeps_the_prompt_back() {
    let cases: [(&str, Change); 23] = [
        ("requirement", |_, server| {
            server.requirements = json!({"requirements":{"allowedSandboxModes":["read-only"]}});
        }),
        ("unknown layer", |_, server| server.layers = json!([{"name":{"type":"mdm"}}])),
        ("project layer in force", |_, server| {
            server.layers = json!([{"name":{"type":"project"}}]);
        }),
        ("no layers", |_, server| server.layers = Value::Null),
        ("setting", |_, server| server.config["web_search"] = json!("live")),
        ("own instructions", |_, server| server.config["instructions"] = json!("do it")),
        ("own catalog", |_, server| server.config["model_catalog_json"] = json!("/m.json")),
        ("feature on", |_, server| {
            server.features["data"].as_array_mut().unwrap()
                .push(json!({"name":"new_runner", "enabled":true, "defaultEnabled":false}));
        }),
        ("pinned feature on", |_, server| server.features["data"][0]["enabled"] = json!(true)),
        ("switch not listed", |_, server| {
            server.features["data"].as_array_mut().unwrap()
                .retain(|row| row["name"] != "plugins");
        }),
        ("workspace roots", |_, server| server.opened["runtimeWorkspaceRoots"] = json!("/")),
        ("project layer without a reason", |_, server| {
            server.layers = json!([{"name":{"type":"project"}, "disabledReason":""}]);
        }),
        ("requirements not shown", |_, server| server.requirements = json!({})),
        ("item before the prompt", |_, server| server.held = vec![tool_call()]),
        ("code mode host not listed", |_, server| {
            server.features["data"].as_array_mut().unwrap()
                .retain(|row| row["name"] != "code_mode_host");
        }),
        ("another feature page", |_, server| server.features["nextCursor"] = json!("2")),
        ("MCP server", |_, server| {
            server.servers = json!({"data":[{"name":"own", "runtimeStatus":"connected"}],
                "nextCursor":null});
        }),
        ("environment", |_, server| {
            server.opened["thread"]["environments"] = json!([{"environmentId":"local"}]);
        }),
        ("environment not reported", |_, server| {
            server.opened["thread"].as_object_mut().unwrap().remove("environments");
        }),
        ("foreign instructions", |fake, server| {
            let file = fake.workspace.join("AGENTS.md");
            fs::write(&file, "Project.").unwrap();
            server.opened["instructionSources"] = json!([file]);
        }),
        ("network", |_, server| server.opened["sandbox"]["networkAccess"] = json!(true)),
        ("service tier", |_, server| server.opened["serviceTier"] = json!("fast")),
        ("remote control", |_, server| {
            server.held = vec![notify("remoteControl/status/changed",
                json!({"status":"connected"}))];
        }),
    ];
    for (name, change) in cases {
        assert_held_back(name, change).await;
    }
}

#[tokio::test]
async fn the_personal_instruction_files_of_the_account_folder_are_kept() {
    for name in ["AGENTS.md", "AGENTS.override.md"] {
        let fake = host();
        let file = fake.root.path().join(".codex").join(name);
        fs::write(&file, "Personal.").unwrap();
        let mut server = Server::new();
        server.opened["instructionSources"] = json!([file]);
        let result = run(&fake, &server, json!({})).await;
        assert_eq!(result["status"], "succeeded", "{name}: {result}");
    }
}

#[tokio::test]
async fn a_missing_or_doubled_answer_keeps_the_prompt_back() {
    // The script stops after `count` steps, or gives the reply at `again` twice.
    for (name, count, again, code) in [
        ("requirements missing", Some(8), None, "local_only_refused"),
        ("features missing", Some(14), None, "local_only_refused"),
        ("servers missing", Some(16), None, "local_only_refused"),
        ("requirements doubled", None, Some(8), "protocol_error"),
        ("features doubled", None, Some(14), "protocol_error"),
    ] {
        let fake = host();
        let mut script = Server::new().script();
        if let Some(count) = count {
            script.truncate(count);
            script.push(json!({"sleep_ms":60000}));
        }
        if let Some(again) = again {
            let reply = script[again].clone();
            script.insert(again + 1, reply);
        }
        install_script(&fake, script);
        let frame = run_frame(&fake, &json!({"provider":"codex", "deadline_seconds":8.0}));
        let limit = Duration::from_secs(3);
        let result = TEST_ACCEPTANCE_LIMIT.scope(limit, dispatch(&fake, frame, true)).await;
        assert_eq!(result["error"]["code"], code, "{name}: {result}");
        assert!(sent(&fake, "turn/start").is_empty(), "{name}");
    }
}

fn loosened() -> Value {
    notify("thread/settings/updated", json!({"threadId":THREAD, "threadSettings":{
        "approvalPolicy":"never", "model":"gpt-small", "modelProvider":"openai",
        "sandboxPolicy":{"type":"dangerFullAccess"}}}))
}

fn tool_call() -> Value {
    notify("item/started", json!({"threadId":THREAD, "turnId":TURN,
        "item":{"type":"mcpToolCall", "id":"t", "server":"codex", "tool":"list_mcp_resources"}}))
}

#[tokio::test]
async fn a_later_report_that_contradicts_the_proof_ends_the_codex_run() {
    for (name, record) in [("settings", loosened()), ("tool call", tool_call())] {
        let fake = host();
        let mut server = Server::new();
        server.turn.insert(1, record);
        let result = run(&fake, &server, json!({})).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{name}: {result}");
        assert!(result["text"].as_str().is_none_or(str::is_empty), "{name}: {result}");
    }
}

#[tokio::test]
async fn a_contradicted_resume_removes_the_entry() {
    let fake = host();
    let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let mut server = Server::resumed();
    server.turn.insert(1, loosened());
    let extra = json!({"session":"persistent", "resume_session_id":THREAD});
    let result = run(&fake, &server, extra.clone()).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(entries(&fake).is_empty());

    let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let mut server = Server::resumed();
    server.turn.insert(1, tool_call());
    let result = run(&fake, &server, extra).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(entries(&fake).is_empty());
}

#[tokio::test]
async fn a_codex_turn_that_hangs_ends_at_its_deadline() {
    let fake = host();
    let mut server = Server::new();
    server.turn = vec![json!({"sleep_ms":60000})];
    let result = run(&fake, &server, json!({"deadline_seconds":4.0})).await;
    assert_eq!(result["error"]["code"], "timeout", "{result}");
}

#[tokio::test]
async fn a_codex_thread_on_the_named_standard_tier_runs() {
    let fake = host();
    let mut server = Server::new();
    server.opened["serviceTier"] = json!("default");
    let result = run(&fake, &server, json!({})).await;
    assert_eq!(result["status"], "succeeded", "{result}");
}

/// A `features` table in the thread configuration replaces the pins of the
/// launch, and Codex then starts its apps server.
#[tokio::test]
async fn the_codex_thread_pins_features_by_dotted_keys_only() {
    let fake = host();
    let result = run(&fake, &Server::new(), json!({})).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    let config = sent(&fake, "thread/start")[0]["config"].clone();
    assert_eq!(config["features.tool_suggest"], false, "{config}");
    assert!(config.get("features").is_none(), "{config}");
}

/// A stop or a crash must not cost the person their chat.
#[tokio::test]
async fn an_interrupted_resume_keeps_the_entry() {
    let fake = host();
    let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let extra = json!({"session":"persistent", "resume_session_id":THREAD});
    let mut server = Server::resumed();
    server.turn = vec![json!({"sleep_ms":60000})];
    let mut late = extra.clone();
    late["deadline_seconds"] = json!(4.0);
    let result = run(&fake, &server, late).await;
    assert_eq!(result["error"]["code"], "timeout", "{result}");
    let result = run(&fake, &Server::resumed(), extra).await;
    assert_eq!(result["status"], "succeeded", "{result}");
}

/// The run fails with `code` and its prompt is never written.
async fn assert_not_sent(name: &str, code: &str, change: impl FnOnce(&Fake, &mut Server)) {
    let fake = host();
    let mut server = Server::new().kept();
    change(&fake, &mut server);
    let extra = json!({"session":"persistent", "deadline_seconds":5.0});
    let result = run(&fake, &server, extra).await;
    assert_eq!(result["error"]["code"], code, "{name}: {result}");
    assert!(sent(&fake, "turn/start").is_empty(), "{name}");
}

#[tokio::test]
async fn a_codex_store_outside_the_account_folder_keeps_the_prompt_back() {
    assert_not_sent("reported folder", "core_error", |fake, server| {
        server.home = fake.workspace.to_str().unwrap().to_owned();
    }).await;
    assert_not_sent("sqlite home", "unsupported_setting", |fake, server| {
        server.config["sqlite_home"] = json!(fake.workspace.to_str().unwrap());
    }).await;
    for path in ["/sessions/rollout.jsonl", "@HOME@/sessions/../../rollout.jsonl", "@HOME@/rollout.jsonl"] {
        assert_not_sent(path, "local_only_refused", |_, server| {
            server.opened["thread"]["path"] = json!(path);
        }).await;
    }
}

#[tokio::test]
async fn only_the_personal_file_itself_or_its_link_target_is_accepted() {
    let fake = host();
    let target = fake.workspace.join("mine.md");
    fs::write(&target, "Personal.").unwrap();
    let file = account_folder(&fake).join("AGENTS.md");
    std::os::unix::fs::symlink(&target, &file).unwrap();
    for (name, sources, status) in [
        ("link", json!([file]), "succeeded"),
        ("target", json!([fs::canonicalize(&target).unwrap()]), "succeeded"),
        ("twice", json!([file, file]), "failed"),
        ("beside its target", json!([file, fs::canonicalize(&target).unwrap()]), "failed"),
        ("relative", json!([".codex/AGENTS.md"]), "failed"),
        ("another name", json!([account_folder(&fake).join("mine.md")]), "failed"),
    ] {
        let mut server = Server::new();
        server.opened["instructionSources"] = sources;
        let result = run(&fake, &server, json!({})).await;
        assert_eq!(result["status"], status, "{name}: {result}");
    }
}

/// A tool report without a thread, which the turn's own checks would refuse
/// for another reason.
fn unscoped_tool_call() -> Value {
    notify("item/started", json!({"item":{"type":"commandExecution", "id":"c"}}))
}

#[tokio::test]
async fn a_tool_report_contradicts_however_it_arrives() {
    let request = json!({"emit":{"id":99, "method":"item/commandExecution/requestApproval",
        "params":{}}});
    let delta = notify("item/commandExecution/outputDelta", json!({"threadId":THREAD}));
    for (name, record) in [("unscoped", unscoped_tool_call()), ("request", request), ("delta", delta)] {
        let fake = host();
        let mut server = Server::new();
        server.turn.insert(1, record);
        let result = run(&fake, &server, json!({})).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{name}: {result}");
    }
}

#[tokio::test]
async fn a_turn_that_is_not_the_asked_one_does_not_succeed() {
    let fake = host();
    let mut server = Server::new();
    server.turn[0] = notify("turn/started", json!({"threadId":"another",
        "turn":{"id":TURN, "status":"inProgress"}}));
    let result = run(&fake, &server, json!({})).await;
    assert_eq!(result["error"]["code"], "protocol_error", "{result}");

    // A turn that completes while its request is unanswered.
    let fake = host();
    let server = Server::new();
    let mut script = server.script();
    let reply = script.len() - server.turn.len() - 1;
    script.remove(reply);
    install_script(&fake, script);
    let result = dispatch(&fake, run_frame(&fake, &json!({"provider":"codex"})), true).await;
    assert_eq!(result["error"]["code"], "protocol_error", "{result}");
}

#[tokio::test]
async fn a_codex_that_ends_early_is_refused_by_name() {
    for (stderr, message) in [
        ("boom", "ended before it proved"),
        ("unknown configuration field `features.plugins` for -c", "switch features.plugins"),
    ] {
        let fake = host();
        let mut script = Server::new().script();
        script.truncate(7);
        script.push(json!({"stderr":stderr}));
        script.push(json!({"exit":1}));
        install_script(&fake, script);
        let result = dispatch(&fake, run_frame(&fake, &json!({"provider":"codex"})), true).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
        assert!(result["error"]["message"].as_str().unwrap().contains(message), "{result}");
    }
}

#[tokio::test]
async fn a_contradicted_entry_that_cannot_be_removed_resumes_nothing() {
    let fake = host();
    let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let extra = json!({"session":"persistent", "resume_session_id":THREAD});
    let mut server = Server::resumed();
    server.turn.insert(1, loosened());
    let result = TEST_REMOVAL_FAILS.scope(false, run(&fake, &server, extra.clone())).await;
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("could not be removed"), "{result}");
    assert_eq!(entries(&fake).len(), 1);
    let result = run(&fake, &Server::resumed(), extra).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(entries(&fake).is_empty());
}

/// The entry goes when the contradiction is seen, not when the result is made.
#[tokio::test]
async fn a_contradicted_entry_is_gone_before_the_result() {
    let fake = host();
    let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let extra = json!({"session":"persistent", "resume_session_id":THREAD});
    let mut server = Server::resumed();
    server.turn.insert(1, tool_call());
    let result = TEST_KILLED_BEFORE_FINISH.scope((), run(&fake, &server, extra)).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(entries(&fake).is_empty());
}

#[tokio::test]
async fn codex_answers_with_a_schema_fresh_and_resumed() {
    let schema = json!({"type":"object", "properties":{"n":{"type":"integer"}},
        "required":["n"], "additionalProperties":false});
    let fake = host();
    for resumed in [false, true] {
        for (text, status) in [(r#"{"n":1}"#, "succeeded"), (r#"{"n":"one"}"#, "failed")] {
            let mut server = if resumed { Server::resumed() } else { Server::new().kept() };
            server.turn.splice(1..server.turn.len() - 1, answer("answer", text));
            let mut extra = json!({"session":"persistent", "output_schema":schema});
            if resumed {
                extra["resume_session_id"] = json!(THREAD);
            }
            let result = run(&fake, &server, extra).await;
            assert_eq!(result["status"], status, "{result}");
            if status == "succeeded" {
                assert_eq!(result["structured_output"], json!({"n":1}), "{result}");
            } else {
                assert_eq!(result["error"]["code"], "output_invalid", "{result}");
            }
        }
    }
    assert_eq!(sent(&fake, "turn/start")[0]["outputSchema"], schema);
}

/// Run one account frame of the mode against the scripted App Server.
async fn account_call(fake: &Fake, script: Vec<Value>, frame: Value) -> Value {
    account_call_reporting(fake, Value::Null, script, frame).await
}

/// The same, with `requirements` as what Codex reports about them.
async fn account_call_reporting(
    fake: &Fake,
    requirements: Value,
    script: Vec<Value>,
    frame: Value,
) -> Value {
    let launch = fake.observations().len();
    assert_eq!(launch, 0);
    install_script(fake, Vec::new());
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let home = account_folder(fake);
    let mut steps = vec![
        json!({"expect":{"id":1, "method":"initialize"}}),
        respond(1, json!({"userAgent":"fake", "codexHome":home, "platformFamily":"unix",
            "platformOs":"linux"})),
        json!({"expect":{"method":"initialized"}}),
        json!({"expect":{"id":2, "method":"configRequirements/read"}}),
        respond(2, json!({"requirements":requirements})),
    ];
    steps.extend(script);
    scenario["session"] = json!({"select_argv":{"contains":[MODE_PIN]}, "script":steps});
    fs::write(path, scenario.to_string()).unwrap();
    dispatch(fake, frame, true).await
}

fn auth_frame(fake: &Fake, extra: Value) -> Value {
    let mut frame = json!({"type":"auth", "auth_id":"route", "provider":"codex",
        "deadline_seconds":18.0, "executable":[launcher(fake)]});
    frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    frame
}

fn signed(account: Value) -> Value {
    json!({"account":account, "requiresOpenaiAuth":true})
}

/// The App Server's side of a sign-in by device code that succeeds.
fn device_sign_in() -> Vec<Value> {
    const LOGIN: &str = "00000000-0000-4000-8000-00000000000a";
    vec![
        json!({"expect":{"id":3, "method":"account/login/start",
            "params":{"type":"chatgptDeviceCode"}}}),
        respond(3, json!({"type":"chatgptDeviceCode", "loginId":LOGIN,
            "verificationUrl":crate::rules::run_rules::table::AUTH_DEVICE_URL, "userCode":"ABCD-EFGH"})),
        notify("account/login/completed", json!({"loginId":LOGIN, "success":true})),
        json!({"expect":{"id":4, "method":"account/read"}}),
        respond(4, signed(json!({"type":"chatgpt", "planType":"plus"}))),
    ]
}

#[tokio::test]
async fn a_codex_sign_in_by_device_code_runs_in_the_mode() {
    let fake = host();
    let script = device_sign_in();
    let frame = auth_frame(&fake, json!({"action":"sign_in", "method":"device"}));
    let result = account_call(&fake, script, frame).await;
    assert_eq!(result["outcome"], "succeeded", "{result}");

    // Claude's way is not Codex's.
    let fake = host();
    let frame = auth_frame(&fake, json!({"action":"sign_in", "method":"code"}));
    let result = dispatch(&fake, frame, true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(fake.observations().is_empty());
}

#[tokio::test]
async fn a_codex_sign_out_runs_in_the_mode() {
    let fake = host();
    let script = vec![
        json!({"expect":{"id":3, "method":"account/read"}}),
        respond(3, signed(json!({"type":"chatgpt", "planType":"plus"}))),
        json!({"expect":{"id":4, "method":"account/logout"}}),
        respond(4, json!({})),
        json!({"expect":{"id":5, "method":"account/read"}}),
        respond(5, signed(Value::Null)),
    ];
    let frame = auth_frame(&fake, json!({"action":"sign_out"}));
    let result = account_call(&fake, script, frame).await;
    assert_eq!(result["outcome"], "succeeded", "{result}");
    assert_eq!(sent(&fake, "account/logout").len(), 1);
}

/// A Codex that answers a listing with its account, usage and models.
fn listed_account(fake: &Fake) {
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["account"]["result"] = signed(json!({"type":"chatgpt", "planType":"plus"}));
    scenario["account"]["models"] = json!({"data":[{"id":"gpt-small", "model":"gpt-small",
        "displayName":"Fixture", "hidden":false, "isDefault":true, "defaultReasoningEffort":"low",
        "inputModalities":["text"], "supportedReasoningEfforts":[{"reasoningEffort":"low"}]}],
        "nextCursor":null});
    scenario["usage"] = json!({"result":{"rateLimits":{"limitId":"codex", "primary":{
        "windowDurationMins":10080, "usedPercent":40, "resetsAt":1_950_000_000}}}});
    fs::write(&path, scenario.to_string()).unwrap();
}

#[tokio::test]
async fn codex_status_usage_and_models_are_read_in_the_mode() {
    let fake = host();
    listed_account(&fake);
    let frame = json!({"type":"list_providers", "include_usage":true, "include_models":true,
        "deadline_seconds":18.0, "executables":{"codex":[launcher(&fake)]}});
    let result = dispatch(&fake, frame, true).await;
    let codex = result["providers"].as_array().unwrap().iter()
        .find(|entry| entry["provider"] == "codex").unwrap();
    assert_eq!(codex["error"], Value::Null, "{result}");
    assert_eq!(codex["plan"], "plus", "{result}");
    assert_eq!(codex["models"][0]["id"], "gpt-small", "{result}");
    assert_eq!(codex["limits"][0]["used_percent"], 40.0, "{result}");
}

/// The usage check of a guarded run reads the plan the held turn needs.
#[tokio::test]
async fn a_guarded_codex_run_of_the_mode_reaches_its_prompt() {
    let fake = host();
    guarded_account(&fake);
    let frame = run_frame(&fake, &json!({"provider":"codex", "max_used_percent":{"weekly":80}}));
    let result = dispatch(&fake, frame, true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(sent(&fake, "turn/start").len(), 1);
}

/// A Codex that answers the usage check of a guarded run and then the run.
fn guarded_account(fake: &Fake) {
    let methods = ["initialize", "account/read", "getAuthStatus", "config/read", "config/read",
        "account/read", "account/rateLimits/read", "account/read", "getAuthStatus"];
    let mut probe = Vec::new();
    for (index, (method, reply)) in methods.iter().zip(codex_quota_replies()).enumerate() {
        probe.push(json!({"expect":{"id":index + 1, "method":method}}));
        probe.push(respond(index as u64 + 1, reply));
        if index == 0 {
            probe.push(json!({"expect":{"method":"initialized"}}));
            probe.extend(asks_requirements());
        }
    }
    Server::new().install(fake);
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["session"]["first"] = json!([probe]);
    fs::write(path, scenario.to_string()).unwrap();
}

#[tokio::test]
async fn a_codex_account_call_with_managed_requirements_does_nothing() {
    let fake = host();
    let frame = auth_frame(&fake, json!({"action":"sign_out"}));
    let managed = json!({"allowedSandboxModes":["read-only"]});
    let result = account_call_reporting(&fake, managed, Vec::new(), frame).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(sent(&fake, "account/logout").is_empty());
}

#[tokio::test]
async fn an_entry_that_cannot_be_taken_back_is_told() {
    let fake = host();
    let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let mut server = Server::resumed();
    server.turn.insert(1, loosened());
    let extra = json!({"session":"persistent", "resume_session_id":THREAD});
    let result = TEST_REMOVAL_FAILS.scope(true, run(&fake, &server, extra)).await;
    assert_eq!(result["status"], "failed", "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("could not be taken back"), "{result}");
}

#[tokio::test]
async fn a_report_after_the_end_of_the_turn_fails_the_run() {
    let fake = host();
    let mut server = Server::new().kept();
    server.turn.push(loosened());
    let result = run(&fake, &server, json!({"session":"persistent"})).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(entries(&fake).is_empty());
}

/// Output that is not read to its end can hide a report that contradicts.
#[tokio::test]
async fn output_cut_off_after_the_answer_is_no_success() {
    let schema = json!({"type":"object", "properties":{"ok":{"type":"boolean"}},
        "required":["ok"], "additionalProperties":false});
    for extra in [json!({"session":"persistent"}), json!({"session":"persistent", "output_schema":schema})] {
        let fake = host();
        let mut server = Server::new().kept();
        if extra.get("output_schema").is_some() {
            server.answers(r#"{"ok":true}"#);
        }
        // A descendant that leaves the process group keeps the output open.
        server.turn.push(json!({"spawn":{"steps":[{"setsid":true}, {"touch":"left"},
            {"sleep_ms":4000}]}}));
        server.turn.push(json!({"wait_for_file":"left", "timeout_ms":3000}));
        let result = run(&fake, &server, extra).await;
        assert_eq!(result["status"], "failed", "{result}");
        assert!(entries(&fake).is_empty(), "{result}");
    }
}

#[tokio::test]
async fn an_answer_ahead_of_the_prompt_is_a_contradiction() {
    let fake = host();
    let server = Server::new().kept();
    let mut script = server.script();
    let reply = script.len() - server.turn.len() - 1;
    let acknowledged = script.remove(reply)["send"].to_string();
    let servers = script.remove(reply - 2)["send"].to_string();
    // Both in one write, so that the second is read before the prompt goes out.
    script.insert(reply - 2, json!({"stdout":format!("{servers}\n{acknowledged}\n")}));
    install_script(&fake, script);
    let frame = run_frame(&fake, &json!({"provider":"codex", "session":"persistent"}));
    let result = dispatch(&fake, frame, true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("before it had the prompt"), "{result}");
}

/// The person's own `config.toml` may switch features on that only the thread
/// switches off again. A report that still has one on refuses.
#[tokio::test]
async fn a_thread_pin_that_the_report_contradicts_refuses() {
    for resumed in [false, true] {
        let fake = host();
        let mut extra = json!({"session":"persistent"});
        let mut server = Server::new().kept();
        if resumed {
            let first = run(&fake, &Server::new().kept(), extra.clone()).await;
            assert_eq!(first["status"], "succeeded", "{first}");
            extra["resume_session_id"] = json!(THREAD);
            server = Server::resumed();
        }
        server.config["features"] = json!({"tool_suggest":true});
        server.feature("tool_suggest", true);
        let result = run(&fake, &server, extra).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
        assert!(sent(&fake, "turn/start").len() == usize::from(resumed), "{result}");
        let open = if resumed { "thread/resume" } else { "thread/start" };
        let config = &sent(&fake, open).pop().unwrap()["config"];
        assert_eq!(config["features.tool_suggest"], false, "{config}");
        assert!(config.get("features").is_none(), "{config}");
    }
}

/// A person may link their own `sessions` folder.
#[tokio::test]
async fn a_linked_sessions_folder_of_the_person_is_accepted() {
    let fake = host();
    let kept = fake.workspace.join("kept");
    fs::create_dir(&kept).unwrap();
    std::os::unix::fs::symlink(&kept, account_folder(&fake).join("sessions")).unwrap();
    for path in [kept.join("rollout.jsonl"), account_folder(&fake).join("sessions/rollout.jsonl")] {
        let mut server = Server::new().kept();
        server.opened["thread"]["path"] = json!(path);
        let result = run(&fake, &server, json!({"session":"persistent"})).await;
        assert_eq!(result["status"], "succeeded", "{result}");
    }
    let mut server = Server::new().kept();
    server.opened["thread"]["path"] = json!(fake.workspace.join("rollout.jsonl"));
    let result = run(&fake, &server, json!({"session":"persistent"})).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
}

/// A CLI without one of the switches does not start; the check before the run
/// names the switch.
#[tokio::test]
async fn an_unknown_switch_is_named_by_the_account_check() {
    let fake = host();
    let path = fake.root.path().join("scenario.json");
    Server::new().install(&fake);
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["session"] = json!({"script":[
        {"stderr":"unknown configuration field `features.hooks` for -c/--config"}, {"exit":1}]});
    fs::write(&path, scenario.to_string()).unwrap();
    let result = dispatch(&fake, run_frame(&fake, &json!({"provider":"codex"})), true).await;
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("features.hooks"), "{result}");
}

#[tokio::test]
async fn a_codex_listing_with_managed_requirements_reads_no_account() {
    let fake = host();
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["account"]["result"] = signed(json!({"type":"chatgpt", "planType":"plus"}));
    scenario["account"]["requirements"] = json!({"allowedSandboxModes":["read-only"]});
    fs::write(&path, scenario.to_string()).unwrap();
    let frame = json!({"type":"list_providers", "include_usage":true, "include_models":true,
        "deadline_seconds":18.0, "executables":{"codex":[launcher(&fake)]}});
    let result = dispatch(&fake, frame, true).await;
    let codex = result["providers"].as_array().unwrap().iter()
        .find(|entry| entry["provider"] == "codex").unwrap();
    assert!(codex.to_string().contains("managed requirements"), "{codex}");
    assert!(codex["plan"].is_null() && codex["limits"].as_array().is_none_or(Vec::is_empty), "{codex}");
}

#[tokio::test]
async fn a_switch_missing_from_the_report_is_named() {
    let fake = host();
    let mut server = Server::new();
    server.features["data"].as_array_mut().unwrap().retain(|row| row["name"] != "plugins");
    let result = run(&fake, &server, json!({})).await;
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("switch features.plugins"), "{result}");
}

/// A resumed chat whose proof `server` contradicts before the turn is gone.
async fn assert_contradiction_takes_the_entry(name: &str, change: impl FnOnce(&mut Vec<Value>)) {
    let fake = host();
    let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
    assert_eq!(first["status"], "succeeded", "{name}: {first}");
    let mut script = Server::resumed().script();
    change(&mut script);
    install_script(&fake, script);
    let frame = run_frame(&fake, &json!({"provider":"codex", "session":"persistent",
        "resume_session_id":THREAD}));
    let result = dispatch(&fake, frame, true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{name}: {result}");
    assert!(entries(&fake).is_empty(), "{name}: {result}");
}

#[tokio::test]
async fn a_turn_reported_before_the_checks_contradicts() {
    let turn = json!({"threadId":THREAD, "turnId":TURN, "turn":{"id":TURN, "status":"completed"}});
    let item = json!({"threadId":THREAD, "turnId":TURN, "item":{"type":"agentMessage", "id":"a", "text":""}});
    for (method, params) in [("turn/completed", turn), ("item/started", item)] {
        assert_contradiction_takes_the_entry(method, |script| {
            script.insert(script.len() - Server::resumed().turn.len() - 3, notify(method, params));
        }).await;
    }
}

#[tokio::test]
async fn an_error_for_the_turn_ahead_of_the_prompt_contradicts() {
    assert_contradiction_takes_the_entry("error answer", |script| {
        let reply = script.len() - Server::resumed().turn.len() - 1;
        script.remove(reply);
        let servers = script.remove(reply - 2)["send"].to_string();
        let error = json!({"id":9, "error":{"code":-32600, "message":"no"}});
        script.insert(reply - 2, json!({"stdout":format!("{servers}\n{error}\n")}));
    }).await;
}

/// The refusal of the mode reaches the application as it is.
#[tokio::test]
async fn a_probe_of_the_mode_keeps_its_own_refusal() {
    let fake = host();
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["account"]["requirements"] = json!({"allowedSandboxModes":["read-only"]});
    fs::write(&path, scenario.to_string()).unwrap();
    // The model read that gives a family name its ID.
    crate::system::process::start_test_spawner();
    let (_handle, stop) = crate::system::process::stop_channel();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let bound = (&stop, deadline, LocalOnly::On(Source::Client));
    let argv = [launcher(&fake).into_os_string()];
    let resolve = crate::account::auth::codex_family_id(&argv, &fake.workspace, ("gpt", None), bound);
    let refusal = resolve.await.unwrap_err().into_failure();
    assert_eq!(refusal.code, "local_only_refused", "{}", refusal.message);

    // The usage check before a guarded run.
    let fake = host();
    Server::new().install(&fake);
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut probe = vec![
        json!({"expect":{"id":1, "method":"initialize"}}),
        json!({"emit":{"id":1, "result":{"codexHome":account_folder(&fake)}}}),
        json!({"expect":{"method":"initialized"}}),
        json!({"expect":{"id":"local-only-requirements", "method":"configRequirements/read"}}),
    ];
    probe.push(json!({"emit":{"id":"local-only-requirements",
        "result":{"requirements":{"allowedSandboxModes":["read-only"]}}}}));
    scenario["session"]["first"] = json!([probe]);
    fs::write(&path, scenario.to_string()).unwrap();
    let frame = json!({"provider":"codex", "max_used_percent":{"weekly":80}});
    let result = dispatch(&fake, run_frame(&fake, &frame), true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(result["error"]["message"].as_str().unwrap().contains("managed requirements"), "{result}");
}

/// The run as the self test drives it, and what its end says.
async fn ended_in_mode(server: &Server, fake: &Fake, extra: Value) -> (crate::run::operation::Ended, Value) {
    server.install(fake);
    let mut frame = json!({"provider":"codex"});
    frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let frame = run_frame(fake, &frame).to_string();
    scoped(fake, async {
        let first = crate::wire::protocol::parse_frame(frame.as_bytes(), true);
        let Inbound::Run(request) = first else { panic!("no run frame") };
        let (_handle, stop) = process::stop_channel();
        super::ended(fake, request, &stop).await
    })
    .await
}

#[tokio::test]
async fn what_a_held_codex_run_ends_with_says_why() {
    let fake = host();
    let (run, result) = ended_in_mode(&Server::new(), &fake, json!({})).await;
    assert!(run.prompt_sent && !run.defect && !run.api_refused, "{result}");

    // The proof fails after its own guarded requests were written.
    let mut server = Server::new();
    server.servers = json!({"data":[{"name":"other", "runtimeStatus":"ready"}], "nextCursor":null});
    let (run, result) = ended_in_mode(&server, &host(), json!({})).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(!run.prompt_sent && run.defect, "{result}");

    let mut server = Server::new();
    server.turn.truncate(1);
    server.turn.push(turn_ended("failed", json!({"message":"Something went wrong.",
        "codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":403}}})));
    let (run, result) = ended_in_mode(&server, &host(), json!({})).await;
    assert!(run.prompt_sent && run.api_refused && !run.defect, "{result}");

    // The status of the error Codex reported before the end still counts.
    let mut server = Server::new();
    server.turn.truncate(1);
    server.turn.push(notify("error", json!({"threadId":THREAD, "turnId":TURN, "willRetry":false,
        "error":{"message":"Something went wrong.",
            "codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":429}}}})));
    server.turn.push(turn_ended("failed", Value::Null));
    let (run, result) = ended_in_mode(&server, &host(), json!({})).await;
    assert!(run.api_refused, "{result}");

    // A refusal of the account stays, whichever error comes later.
    let refusal = |status: u16| json!({"message":"Something went wrong.",
        "codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":status}}});
    let refused = notify("error", json!({"threadId":THREAD, "turnId":TURN, "willRetry":true,
        "error":refusal(403)}));
    let later = [
        turn_ended("failed", refusal(500)),
        notify("item/started", json!({"threadId":THREAD, "turnId":TURN,
            "item":{"type":"commandExecution", "id":"item"}})),
    ];
    for after in later {
        let mut server = Server::new();
        server.turn.truncate(1);
        server.turn.extend([refused.clone(), after]);
        let (run, result) = ended_in_mode(&server, &host(), json!({})).await;
        assert!(run.api_refused, "{result}");
    }

    // A result of another thread is a defect, one without a thread is not.
    for (thread, defect) in [(json!("other"), true), (Value::Null, false)] {
        let mut server = Server::new();
        server.turn.truncate(1);
        let mut ended = turn_ended("completed", Value::Null);
        ended["send"]["params"]["threadId"] = thread;
        server.turn.push(ended);
        let (run, result) = ended_in_mode(&server, &host(), json!({})).await;
        assert_eq!((result["status"].as_str(), run.defect), (Some("failed"), defect), "{result}");
    }

    // A request to approve a tool is a tool about to be used.
    let mut server = Server::new();
    server.turn.truncate(1);
    server.turn.push(json!({"send":{"id":99, "method":"item/commandExecution/requestApproval",
        "params":{"threadId":THREAD, "turnId":TURN, "itemId":"item"}}}));
    let (run, result) = ended_in_mode(&server, &host(), json!({})).await;
    assert!(run.defect, "{result}");

    let mut server = Server::new();
    server.turn.truncate(1);
    server.turn.push(notify("item/started", json!({"threadId":THREAD, "turnId":TURN,
        "item":{"type":"commandExecution", "id":"item"}})));
    let (run, result) = ended_in_mode(&server, &host(), json!({})).await;
    assert!(run.defect, "{result}");
}

#[tokio::test]
async fn a_resume_that_opens_another_codex_chat_is_a_defect() {
    for (opened, defect) in [(json!("00000000-0000-4000-8000-0000000000cc"), true), (Value::Null, false)] {
        let fake = host();
        let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
        assert_eq!(first["status"], "succeeded", "{first}");
        let mut server = Server::resumed();
        server.opened["thread"]["id"] = opened;
        let extra = json!({"session":"persistent", "resume_session_id":THREAD});
        let (run, result) = ended_in_mode(&server, &fake, extra).await;
        assert_eq!(result["status"], "failed", "{result}");
        assert_eq!((run.prompt_sent, run.defect), (false, defect), "{result}");
    }
}
