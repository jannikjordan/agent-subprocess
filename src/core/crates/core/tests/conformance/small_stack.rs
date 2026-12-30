//! Run whole operations in the real core with a small main thread stack.
//!
//! The core polls its provider futures on the main thread. Windows reserves
//! 1 MiB for that thread, Linux and macOS usually 8 MiB, so a future that is
//! too large for Windows passes everywhere else. These tests give the core
//! three quarters of the Windows reserve on every OS.

use super::common::{eventually, fake_cli};
use super::{
    Core, GIVE_UP, Launch, Line, PathBuf, TempDir, Value, confined_env, fake_override, fs,
    hooks_ignored, json, lock_held, observations, run_id, write_scenario,
};

const STACK_BYTES: usize = 768 * 1024;
const CLAUDE_ID: &str = "00000000-0000-4000-8000-000000000c1a";
const CODEX_ID: &str = "00000000-0000-7000-8000-00000000c0de";
const TURN_ID: &str = "00000000-0000-7000-8000-0000000000a1";
const PROMPT: &str = "Synthetic prompt";
/// Created by the fake once its helper runs, while the turn is active.
const RUNNING: &str = "helper-running";
/// Held by the fake's helper until the core has stopped it.
const HELPER_LOCK: &str = "helper.lock";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Success,
    Cancel,
}

struct Workspace {
    root: TempDir,
    cwd: PathBuf,
    home: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let root = TempDir::new("small-stack");
        let cwd = root.path.join("workspace");
        let home = root.path.join("home");
        for directory in [&cwd, &home, &home.join(".claude"), &home.join(".codex")] {
            fs::create_dir(directory).unwrap();
        }
        Self { root, cwd, home }
    }

    /// Send `request` to a core with a small stack.
    fn start(&self, request: &Value) -> Core {
        let text = |path: PathBuf| path.into_os_string().into_string().unwrap();
        let host = [
            ("HOME", self.home.clone()),
            ("USERPROFILE", self.home.clone()),
            ("CLAUDE_CONFIG_DIR", self.home.join(".claude")),
            ("CODEX_HOME", self.home.join(".codex")),
        ]
        .map(|(key, path)| (key.to_owned(), text(path)));
        let launch = Launch {
            env: confined_env(&self.root.path, None, &host),
            ..Launch::default()
        };
        let mut core = Core::start_with_stack(launch, &self.root.path, STACK_BYTES);
        core.hello();
        core.send(request);
        core
    }

    /// Cancel once the helper runs, then check the end and that no process is left.
    fn settle(&self, mut core: Core, end: End, provider: &str) -> Value {
        if end == End::Cancel {
            assert!(
                eventually(GIVE_UP, || self.root.path.join(RUNNING).exists()),
                "the turn did not start; stderr {}",
                core.stderr_text()
            );
            assert!(lock_held(&self.root.path.join(HELPER_LOCK)));
            core.send(&json!({"type":"cancel"}));
        }
        let finished = until(&core, |frame| frame["type"] == "finished");
        assert!(matches!(core.next_line(GIVE_UP), Some(Line::Eof)));
        assert!(core.wait_exit(GIVE_UP).unwrap().success());
        assert!(!lock_held(&self.root.path.join(HELPER_LOCK)));
        // Reading them also checks the fake's own assertions.
        observations(&self.root.path.join(format!("{provider}.observations.jsonl"))).unwrap();
        finished
    }

    fn run(&self, provider: &str, scenario: &Value, end: End) {
        let core = self.start(&json!({
            "type":"run", "run_id":run_id(), "provider":provider, "cwd":self.cwd, "prompt":PROMPT,
            "permissions":"user_cli", "workspace_trusted":true, "deadline_seconds":30.0,
            "executable":fake_override(&self.root.path, provider, scenario),
        }));
        let result = self.settle(core, end, provider)["result"].clone();
        match end {
            End::Success => assert_eq!(result["text"], "Answer", "{result}"),
            End::Cancel => assert_eq!(result["status"], "cancelled", "{result}"),
        }
    }

    fn session(&self, provider: &str, scenario: &Value, end: End, settings: Value) {
        let mut request = json!({
            "type":"open_session", "session_ref":"s1", "provider":provider, "cwd":self.cwd,
            "permissions":"user_cli", "workspace_trusted":true, "approval_mode":"ask",
            "startup_timeout_seconds":30.0,
            "executable":fake_override(&self.root.path, provider, scenario),
        });
        for (key, value) in settings.as_object().unwrap() {
            request[key] = value.clone();
        }
        request.as_object_mut().unwrap().retain(|_, value| !value.is_null());
        let mut core = self.start(&request);
        until(&core, |frame| frame["kind"] == "session");
        core.send(&json!({"type":"send", "command_id":"send", "text":PROMPT}));
        if end == End::Success {
            let turn = until(&core, |frame| frame["kind"] == "turn_finished");
            assert_eq!(turn["data"]["outcome"], "completed", "{turn}");
            core.send(&json!({"type":"close", "command_id":"close"}));
        }
        let session = self.settle(core, end, provider)["session"].clone();
        let status = match end {
            End::Success => "closed",
            End::Cancel => "cancelled",
        };
        assert_eq!(session["status"], status, "{session}");
    }

    /// Initialize, take one prompt and end the turn as `end` asks.
    fn claude(&self, configured: bool, end: End) -> Value {
        let mode = if configured { "manual" } else { "default" };
        let mut script = vec![
            json!({"expect":{"type":"control_request", "request_id":"initialize"}}),
            json!({"send":{"type":"control_response", "response":{"request_id":"initialize",
                "subtype":"success", "response":{"current_permission_mode":mode}}}}),
            json!({"expect":{"type":"user"}}),
            json!({"send":{"type":"system", "subtype":"init", "permissionMode":mode, "cwd":self.cwd,
                "session_id":CLAUDE_ID, "model":"claude-haiku-5-5", "tools":[], "mcp_servers":[],
                "apiKeySource":"none"}}),
        ];
        script.extend(claude_turn(end));
        claude_scenario(script)
    }

    fn codex(&self, configured: bool, end: End) -> Value {
        let cwd = &self.cwd;
        let home = self.home.join(".codex");
        let projects = json!({ (cwd.to_str().unwrap()): {"trust_level":"trusted"} });
        let config = json!({"config":{"projects":projects}, "origins":{}, "layers":[{
            "name":{"type":"user", "file":home.join("config.toml")}, "version":"1",
            "config":{"projects":projects}}]});
        let environments = json!([{"environmentId":"local", "cwd":cwd, "runtimeWorkspaceRoots":[cwd]}]);
        let mut thread = json!({"id":CODEX_ID, "cwd":cwd, "environments":environments});
        let mut sandbox = json!({"type":"workspaceWrite", "networkAccess":false, "writableRoots":[],
            "excludeTmpdirEnvVar":true, "excludeSlashTmp":false});
        if configured {
            thread["ephemeral"] = json!(true);
            thread["path"] = Value::Null;
            thread["modelProvider"] = json!("openai");
            sandbox = json!({"type":"readOnly", "networkAccess":false});
        }
        let opened = json!({"thread":thread, "cwd":cwd, "model":"gpt-6-luna", "reasoningEffort":"low",
            "modelProvider":"openai", "serviceTier":"priority", "instructionSources":[],
            "runtimeWorkspaceRoots":[cwd], "activePermissionProfile":null,
            "approvalPolicy":"on-request", "approvalsReviewer":"user", "sandbox":sandbox});
        let mut calls = vec![("initialize", Value::Null)];
        if configured {
            calls.push(("account/read", json!({"account":{"type":"chatgpt", "planType":"plus"},
                "requiresOpenaiAuth":true})));
        }
        calls.extend([
            ("configRequirements/read", json!({"requirements":null})),
            ("config/read", config.clone()),
            ("thread/start", opened),
            ("config/read", config),
            ("collaborationMode/list", json!({"data":[]})),
            ("turn/start", json!({"turn":{"id":TURN_ID}})),
        ]);
        let mut script = Vec::new();
        for (method, result) in calls {
            script.push(json!({"expect":{"method":method}, "capture":{"id":"/id"}}));
            if method == "initialize" {
                script.push(json!({"send":{"$template":"codex.initialize_response",
                    "id":{"$var":"id"}, "result":{"codexHome":home}}}));
                script.push(json!({"expect":{"method":"initialized"}}));
            } else {
                script.push(json!({"send":{"id":{"$var":"id"}, "result":result}}));
            }
        }
        let note = |method: &str, extra: Value| {
            let mut params = json!({"threadId":CODEX_ID, "turnId":TURN_ID});
            params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            json!({"send":{"method":method, "params":params}})
        };
        script.extend(match end {
            End::Success => vec![
                note("item/completed", json!({"item":{"type":"agentMessage", "id":"m1",
                    "phase":"final_answer", "text":"Answer"}})),
                note("turn/completed", json!({"turn":{"id":TURN_ID, "status":"completed"}})),
                json!({"expect_eof":true}),
            ],
            End::Cancel => hold_turn(),
        });
        json!({"version":"codex-cli 0.178.0",
            "session":{"script":script, "allow_unexpected":true}})
    }

    /// Claude behind the relay of an app server, with one relayed call.
    fn app_tools(&self, end: End) -> (Value, Value) {
        let rpc = |control: &str, message: Value| {
            json!({"send":{"type":"control_request", "request_id":control, "request":{
                "subtype":"mcp_message", "server_name":"app", "message":message}}})
        };
        let status = json!({"type":"control_request", "request":{"subtype":"mcp_status"}});
        let relayed = |control: &str| {
            json!({"expect":{"type":"control_response", "response":{"subtype":"success",
                "request_id":control}}, "defer":[status]})
        };
        let ask = |subtype: &str| {
            json!({"expect":{"type":"control_request", "request":{"subtype":subtype}},
                "capture":{"id":"/request_id"}})
        };
        let reply = |body: Value| {
            json!({"send":{"type":"control_response", "response":{"request_id":{"$var":"id"},
                "subtype":"success", "response":body}}})
        };
        let mut script = vec![
            ask("initialize"),
            rpc("m1", json!({"jsonrpc":"2.0", "id":0, "method":"initialize", "params":{
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"claude-code", "version":"1"}}})),
            relayed("m1"),
            rpc("m2", json!({"jsonrpc":"2.0", "method":"notifications/initialized"})),
            relayed("m2"),
            rpc("m3", json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"})),
            relayed("m3"),
            reply(json!({})),
            ask("mcp_status"),
            reply(json!({"mcpServers":[{"name":"app", "source":"sdk", "status":"connected",
                "tools":[{"name":"ping"}]}]})),
            json!({"expect":{"type":"user"}, "defer":[status]}),
            json!({"send":{"type":"system", "subtype":"init", "cwd":self.cwd,
                "model":"claude-haiku-5-5", "permissionMode":"dontAsk", "apiKeySource":"none",
                "session_id":CLAUDE_ID, "tools":["mcp__app__ping"],
                "mcp_servers":[{"name":"app", "source":"sdk", "status":"connected"}]}}),
            json!({"send":{"type":"assistant", "session_id":CLAUDE_ID, "message":{"content":[
                {"type":"tool_use", "id":"toolu_1", "name":"mcp__app__ping", "input":{"n":1}}]}}}),
            rpc("c1", json!({"jsonrpc":"2.0", "id":"c1", "method":"tools/call", "params":{
                "name":"ping", "arguments":{"n":1}, "_meta":{"claudecode/toolUseId":"toolu_1"}}})),
            relayed("c1"),
            json!({"send":{"type":"user", "session_id":CLAUDE_ID, "message":{"content":[
                {"type":"tool_result", "tool_use_id":"toolu_1", "is_error":false, "content":"pong"}]}}}),
        ];
        script.extend(claude_turn(end));
        let mut scenario = claude_scenario(script);
        scenario["version"] = json!("2.1.400 (Claude Code)");
        scenario["account"]["result"]["configDirectory"] = json!(self.home.join(".claude"));

        let call = |method: &str, result: Value| {
            [
                json!({"expect":{"method":method}, "capture":{"id":"/id"}}),
                json!({"send":{"jsonrpc":"2.0", "id":{"$var":"id"}, "result":result}}),
            ]
        };
        let mut server: Vec<Value> = call("initialize", json!({"protocolVersion":"2025-06-18",
            "capabilities":{"tools":{}}, "serverInfo":{"name":"synthetic", "version":"1"}}))
        .into();
        server.push(json!({"expect":{"method":"notifications/initialized"}}));
        server.extend(call("tools/list",
            json!({"tools":[{"name":"ping", "inputSchema":{"type":"object"}}]})));
        server.extend(call("tools/call", json!({"content":[{"type":"text", "text":"pong"}]})));
        let path = self.root.path.join("server.json");
        write_scenario(&path, &json!({"session":{"script":server}}), "server.jsonl");
        let settings = json!({
            "permissions":"app_tools", "workspace_trusted":null, "approval_mode":null,
            "session":"ephemeral", "model":"haiku",
            "app_tools":{"command":fake_cli(), "args":[path, "--input-format", "stream-json"],
                "allowed_tools":["ping"]},
        });
        (scenario, settings)
    }
}

fn claude_scenario(script: Vec<Value>) -> Value {
    json!({
        "version":"2.1.353 (Claude Code)",
        "account":{"result":{"loggedIn":true, "authMethod":"claude.ai", "apiProvider":"firstParty",
            "subscriptionType":"pro"}, "report_config_dir":true},
        "session":{"script":script, "allow_unexpected":true},
    })
}

fn claude_turn(end: End) -> Vec<Value> {
    match end {
        End::Success => vec![
            json!({"send":{"type":"assistant", "session_id":CLAUDE_ID, "message":{
                "role":"assistant", "model":"claude-haiku-5-5",
                "content":[{"type":"text", "text":"Answer"}]}}}),
            json!({"send":{"type":"result", "subtype":"success", "is_error":false,
                "session_id":CLAUDE_ID, "uuid":"result", "result":"Answer"}}),
        ],
        End::Cancel => hold_turn(),
    }
}

/// Keep the turn open with a helper that only the core's cleanup can stop.
fn hold_turn() -> Vec<Value> {
    vec![
        json!({"spawn":{"steps":[
            {"ignore_sigterm":true}, {"hold_lock":HELPER_LOCK}, {"touch":RUNNING}, {"sleep_ms":60000}
        ]}}),
        json!({"wait_for_file":"never-created", "timeout_ms":60000}),
    ]
}

fn until(core: &Core, mut matches: impl FnMut(&Value) -> bool) -> Value {
    loop {
        match core.next_line(GIVE_UP) {
            Some(Line::Frame(frame)) if matches(&frame) => return frame,
            Some(Line::Frame(frame)) if frame["type"] != "finished" => {}
            other => panic!("unexpected {other:?}; stderr {}", core.stderr_text()),
        }
    }
}

#[test]
fn configured_claude_runs_fit_a_small_stack() {
    check(|work, end| work.run("claude", &work.claude(true, end), end));
}

#[test]
fn configured_codex_runs_fit_a_small_stack() {
    check(|work, end| work.run("codex", &work.codex(true, end), end));
}

#[test]
fn claude_sessions_fit_a_small_stack() {
    check(|work, end| work.session("claude", &work.claude(false, end), end, json!({})));
}

#[test]
fn codex_sessions_fit_a_small_stack() {
    check(|work, end| work.session("codex", &work.codex(false, end), end, json!({})));
}

#[test]
fn app_tools_sessions_fit_a_small_stack() {
    check(|work, end| {
        let (scenario, settings) = work.app_tools(end);
        work.session("claude", &scenario, end, settings);
    });
}

fn check(operation: impl Fn(&Workspace, End)) {
    if hooks_ignored() {
        return;
    }
    for end in [End::Success, End::Cancel] {
        operation(&Workspace::new(), end);
    }
}
