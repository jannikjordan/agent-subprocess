use crate::evidence::{self, Retention, RunRoute};
use crate::platform::{self, Platform, TemporaryDirectory};
use crate::process::{self, Spec};
use crate::protocol::{Inbound, ModelSelection, RunFrame, Writer};
use crate::providers::{
    Permission, Provider, Session, Settings, claude_launch, codex_run_launch, run_launch,
    select_run,
};
use crate::run_test_hooks::{BEFORE_FINISHED, BEFORE_SPAWN, SETTLEMENT, SettlementGate};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
#[cfg(unix)]
use std::ffi::OsString;
use std::fs;
use std::future::{Future, ready};
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

const SCHEMA: &str = r#"{"type":"object","properties":{"n":{"type":"integer","enum":[9223372036854775807]}},"required":["n"],"additionalProperties":false}"#;
const PROMPT: &str = "Synthetic prompt on stdin";
const RESUME_ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
const EXEC_HELP: &str = include_str!("../../../../../protocol/conformance/help/codex-exec.txt");
const APP_HELP: &str =
    include_str!("../../../../../protocol/conformance/help/codex-app-server.txt");

fn schema_flag(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "--json-schema",
        Provider::Codex => "--output-schema",
    }
}

fn with_schema_help(help: &str, provider: Provider, present: bool) -> String {
    // Checkout line endings vary, so match declarations by their option name.
    let flag = schema_flag(provider);
    let declares_schema = |line: &str| line.split_whitespace().next() == Some(flag);
    let mut lines: Vec<_> = help.lines().collect();
    if !present {
        lines.retain(|line| !declares_schema(line));
    } else if !lines.iter().copied().any(declares_schema) {
        lines.push(match provider {
            Provider::Claude => "  --json-schema <schema>",
            Provider::Codex => "      --output-schema <FILE>",
        });
    }
    lines.join("\n")
}

fn help(provider: Provider, schema: bool) -> String {
    let (built_in, account) = match provider {
        Provider::Codex => (EXEC_HELP, APP_HELP),
        Provider::Claude => (
            include_str!("../../../../../protocol/conformance/help/claude.txt"),
            include_str!("../../../../../protocol/conformance/help/claude-auth-status.txt"),
        ),
    };
    // The fake's custom help is shared by the root and account scopes.
    format!(
        "{}\n{account}",
        with_schema_help(built_in, provider, schema)
    )
}

fn init(tools: &[&str], servers: Value) -> Value {
    json!({"emit": {"type": "system", "subtype": "init", "session_id": RESUME_ID, "tools": tools, "mcp_servers": servers}})
}

fn tool(name: &str, kind: &str, stream: bool) -> Value {
    let item = json!({"type": kind, "name": name});
    if stream {
        json!({"emit": {"type": "stream_event", "event": {"type": "content_block_start", "content_block": item}}})
    } else {
        json!({"emit": {"type": "assistant", "message": {"content": [item]}}})
    }
}

fn terminal(provider: Provider) -> Vec<Value> {
    match provider {
        Provider::Claude => vec![
            json!({"emit": {"type": "result", "subtype": "success", "session_id": RESUME_ID, "is_error": false, "result": "ok", "structured_output": {"n": 9223372036854775807_i64}}}),
        ],
        Provider::Codex => vec![
            json!({"emit": {"type": "item.completed", "item": {"id": "answer", "type": "agent_message", "text": r#"{"n":9223372036854775807}"#}}}),
            json!({"emit": {"type": "turn.completed"}}),
        ],
    }
}

struct Fake {
    root: TemporaryDirectory,
    provider: Provider,
    workspace: PathBuf,
}

impl Fake {
    fn new(provider: Provider, schema_help: bool, prelude: Vec<Value>, finish: Vec<Value>) -> Self {
        let root = TemporaryDirectory::for_test();
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let account = match provider {
            Provider::Codex => {
                json!({"account": {"type": "chatgpt", "planType": "plus"}, "requiresOpenaiAuth": true})
            }
            Provider::Claude => {
                json!({"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "pro"})
            }
        };
        let mut steps = vec![json!({"read_stdin": {"expect": PROMPT}})];
        steps.extend(prelude);
        steps.extend(finish);
        let mut scenario = json!({
            "help": {"raw": help(provider, schema_help)},
            "observe": "observations.jsonl",
            "account": {"result": account},
            "run": {"steps": steps},
        });
        if provider == Provider::Codex {
            scenario["run"]["record_file_arg"] = json!(schema_flag(provider));
        }
        fs::write(root.path().join("scenario.json"), scenario.to_string()).unwrap();
        Self {
            root,
            provider,
            workspace,
        }
    }

    fn request(&self, schema: Option<&str>, permission: Permission) -> RunFrame {
        RunFrame {
            model_family: None,
            event_window: None,
            workspace_trusted: false,
            approval_timeout_seconds: None,
            approval_policy: None,
            run_id: "schema-test".to_owned(),
            provider: self.provider,
            cwd: self.workspace.to_str().unwrap().to_owned(),
            prompt: PROMPT.to_owned(),
            selection: ModelSelection {
                model: None,
                effort: None,
            },
            permissions: match permission {
                Permission::PromptOnly => "prompt_only",
                Permission::WorkspaceRead => "workspace_read",
            }
            .to_owned(),
            deadline_seconds: 18.0,
            executable: Some(vec![
                evidence::schema_fake_cli().to_str().unwrap().to_owned(),
                self.root
                    .path()
                    .join("scenario.json")
                    .to_str()
                    .unwrap()
                    .to_owned(),
            ]),
            persistent: false,
            resume_session_id: None,
            selector_failure: None,
            native_web_search: false,
            app_tools: None,
            inventory_events: false,
            output_schema: schema.map(|text| RawValue::from_string(text.to_owned()).unwrap()),
            reports: None,
            answer_deltas: false,
            run_usage: false,
            max_turns: None,
            usage_guard: None,
            images: Vec::new(),
        }
    }

    fn observations(&self) -> Vec<Value> {
        match fs::read_to_string(self.root.path().join("observations.jsonl")) {
            Ok(records) => records
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read fake observations: {error}"),
        }
    }

    fn inference_argv(&self) -> Vec<String> {
        let record = self
            .observations()
            .into_iter()
            .find(|row| row["kind"] == "run" && row["argv"].is_array())
            .expect("fake inference was not launched");
        serde_json::from_value(record["argv"].clone()).unwrap()
    }
}

fn route(provider: Provider, permission: Permission, retention: Retention) -> RunRoute {
    RunRoute {
        provider,
        platform: platform::current().unwrap(),
        permission,
        retention,
    }
}

async fn drive<C: Future<Output = ()>>(
    request: RunFrame,
    routes: Vec<RunRoute>,
    control: impl FnOnce(mpsc::Sender<Inbound>, Writer) -> C,
) -> Value {
    process::start_test_spawner();
    let writer = Writer::new();
    let (opened, open) = oneshot::channel();
    let serve = super::serve(|_, sender: mpsc::Sender<Inbound>, _, _| {
        sender.try_send(Inbound::Run(request)).expect("send run");
        assert!(opened.send(sender).is_ok());
        Ok((writer.clone(), || {}))
    });
    let control = async { control(open.await.unwrap(), writer.clone()).await };
    let run = evidence::TEST_RUN_ROUTES.scope(routes, serve);
    let (code, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(run, control)
    })
    .await
    .expect("run or control did not finish");
    assert_eq!(code, 0);
    writer
        .take_finished_for_test()
        .expect("expected terminal frame")["result"]
        .clone()
}

fn only_route(provider: Provider) -> Vec<RunRoute> {
    vec![route(
        provider,
        Permission::PromptOnly,
        Retention::Ephemeral,
    )]
}

fn arg_value<'a, T: AsRef<OsStr>>(argv: &'a [T], flag: &str) -> Option<&'a OsStr> {
    argv.windows(2)
        .find(|pair| pair[0].as_ref() == flag)
        .map(|pair| pair[1].as_ref())
}

#[tokio::test]
async fn schema_wire_request_reaches_the_provider_and_settles() {
    for provider in Provider::ALL {
        let fake = Fake::new(
            provider,
            true,
            (provider == Provider::Claude)
                .then(|| init(&["StructuredOutput"], json!([])))
                .into_iter()
                .collect(),
            terminal(provider),
        );
        let request = fake.request(None, Permission::PromptOnly);
        let frame = json!({
            "type": "run", "run_id": request.run_id, "provider": provider.name(),
            "cwd": request.cwd, "prompt": request.prompt, "permissions": request.permissions,
            "deadline_seconds": request.deadline_seconds, "executable": request.executable,
        })
        .to_string();
        let line = format!(
            r#"{}, "output_schema":{SCHEMA}}}"#,
            &frame[..frame.len() - 1]
        );
        let Inbound::Run(parsed) = super::protocol::parse_frame(line.as_bytes(), true) else {
            panic!("the core did not accept the wire form of the run");
        };
        let result = drive(parsed, only_route(provider), |_, _| ready(())).await;
        assert_eq!(result["status"], "succeeded", "{result}");
        assert_eq!(result["structured_output"]["n"], 9223372036854775807_i64);
        if provider == Provider::Claude {
            assert_eq!(
                arg_value(&fake.inference_argv(), schema_flag(provider)),
                Some(OsStr::new(SCHEMA))
            );
        }
    }
}

#[tokio::test]
async fn route_requires_valid_schema_retention_evidence_and_the_fake_executable() {
    let provider = Provider::Claude;
    let fake = Fake::new(provider, true, vec![], terminal(provider));
    for (schema, routes, resume, override_argv, expected) in [
        (
            r#"{"type":"string"}"#,
            only_route(provider),
            None,
            None,
            "invalid_request",
        ),
        (
            SCHEMA,
            only_route(provider),
            Some("../invalid"),
            None,
            "invalid_request",
        ),
        (SCHEMA, vec![], None, None, "unsupported_setting"),
        (
            SCHEMA,
            only_route(Provider::Codex),
            None,
            None,
            "unsupported_setting",
        ),
        (
            SCHEMA,
            vec![route(
                provider,
                Permission::PromptOnly,
                Retention::Persistent,
            )],
            None,
            None,
            "unsupported_setting",
        ),
        (
            SCHEMA,
            vec![route(
                provider,
                Permission::WorkspaceRead,
                Retention::Ephemeral,
            )],
            None,
            None,
            "unsupported_setting",
        ),
        (
            SCHEMA,
            only_route(provider),
            None,
            Some(vec![
                fake.root
                    .path()
                    .join("other.exe")
                    .to_str()
                    .unwrap()
                    .to_owned(),
            ]),
            "unsupported_setting",
        ),
    ] {
        let mut request = fake.request(Some(schema), Permission::PromptOnly);
        request.resume_session_id = resume.map(str::to_owned);
        request.persistent = resume.is_some();
        if let Some(argv) = override_argv {
            request.executable = Some(argv);
        }
        let result = drive(request, routes, |_, _| ready(())).await;
        assert_eq!(result["error"]["code"], expected, "{result}");
        assert!(fake.observations().is_empty());
    }
}

#[tokio::test]
async fn schema_help_is_required_before_account_or_prompt_delivery() {
    for provider in Provider::ALL {
        let fake = Fake::new(provider, false, vec![], terminal(provider));
        let result = drive(
            fake.request(Some(SCHEMA), Permission::PromptOnly),
            only_route(provider),
            |_, _| ready(()),
        )
        .await;
        assert_eq!(result["error"]["code"], "unsupported_setting", "{result}");
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains(schema_flag(provider))
        );
        let observations = fake.observations();
        assert!(!observations.is_empty());
        assert!(observations.iter().all(|row| row["kind"] == "help"));
        let scope = if provider == Provider::Codex {
            json!(["exec", "--help"])
        } else {
            json!(["--help"])
        };
        assert!(observations.iter().any(|row| row["argv"] == scope));
    }
}

#[tokio::test]
async fn schema_flags_keep_existing_permissions_and_are_absent_on_plain_runs() {
    for provider in Provider::ALL {
        for permission in [Permission::PromptOnly, Permission::WorkspaceRead] {
            if permission == Permission::WorkspaceRead
                && platform::current() != Some(Platform::Darwin)
            {
                continue;
            }
            for schema in [None, Some(SCHEMA)] {
                let mut prelude = vec![];
                if provider == Provider::Claude {
                    let mut tools = vec![];
                    if permission == Permission::WorkspaceRead {
                        tools.push("Read");
                    }
                    if schema.is_some() {
                        tools.push("StructuredOutput");
                    }
                    prelude.push(init(&tools, json!([])));
                    for name in tools {
                        prelude
                            .extend([tool(name, "tool_use", true), tool(name, "tool_use", false)]);
                    }
                }
                let fake = Fake::new(provider, true, prelude, terminal(provider));
                let request = fake.request(schema, permission);
                let result = drive(
                    request,
                    vec![route(provider, permission, Retention::Ephemeral)],
                    |_, _| ready(()),
                )
                .await;
                assert_eq!(result["status"], "succeeded", "{result}");
                let mut argv = fake.inference_argv();
                let flag = schema_flag(provider);
                assert_eq!(arg_value(&argv, flag).is_some(), schema.is_some());
                if let Some(flag_index) = argv.iter().position(|arg| arg == flag) {
                    if provider == Provider::Claude {
                        assert_eq!(argv[flag_index + 1], SCHEMA);
                    } else {
                        let records = fake.observations();
                        let file = records.iter().find_map(|row| row.get("file_arg")).unwrap();
                        assert_eq!(file["content"], SCHEMA);
                        assert_eq!(file["path"], argv[flag_index + 1]);
                        assert_eq!(argv.last().unwrap(), "-");
                        assert_eq!(
                            arg_value(&argv, "--sandbox").is_some(),
                            permission == Permission::PromptOnly
                        );
                        assert_eq!(
                            argv.iter()
                                .any(|arg| arg.starts_with("default_permissions=")),
                            permission == Permission::WorkspaceRead
                        );
                    }
                    argv.drain(flag_index..=flag_index + 1);
                }
                let baseline = match provider {
                    Provider::Claude => {
                        claude_launch(permission, None, None, "text", Session::Ephemeral)
                    }
                    Provider::Codex => codex_run_launch(
                        permission,
                        None,
                        None,
                        fake.workspace.to_str().unwrap(),
                        Session::Ephemeral,
                    ),
                };
                assert!(argv.iter().eq(baseline.argv()));
            }
        }
    }
}

#[test]
fn persistent_schema_arguments_keep_resume_restrictions_and_scope() {
    let workspace = TemporaryDirectory::for_test();
    for provider in Provider::ALL {
        for permissions in ["prompt_only", "workspace_read"] {
            if permissions == "workspace_read" && platform::current() != Some(Platform::Darwin) {
                continue;
            }
            for expected in [Session::Persistent, Session::Resume(RESUME_ID)] {
                let mut settings = Settings {
                    provider,
                    model: None,
                    effort: None,
                    permissions,
                    persistent: true,
                    resume_session_id: matches!(expected, Session::Resume(_)).then_some(RESUME_ID),
                };
                let selection = select_run(&settings, false).unwrap();
                let (_, session) = selection;
                let mut launch = run_launch(&settings, workspace.path(), selection).unwrap();
                assert_eq!(session, expected);
                if matches!(expected, Session::Resume(_)) {
                    settings.persistent = false;
                    assert_eq!(
                        select_run(&settings, false).err().unwrap().code,
                        "invalid_request"
                    );
                }
                let baseline = process::command(&[], launch.argv());
                let operand = launch.add_output_schema(provider);
                let flag = schema_flag(provider);
                let mut argv = process::command(&[], launch.argv());
                operand.bind(&mut argv, OsStr::new("schema"));
                let at = argv.iter().position(|arg| arg == flag).unwrap();
                assert_eq!(argv[at + 1], "schema");
                if provider == Provider::Codex && matches!(session, Session::Resume(_)) {
                    assert_eq!(argv[argv.len() - 3..], ["resume", RESUME_ID, "-"]);
                    assert!(at < argv.len() - 3);
                }
                if provider == Provider::Claude {
                    assert_eq!(
                        arg_value(&argv, "--system-prompt-snapshot"),
                        Some(OsStr::new("off"))
                    );
                }
                argv.drain(at..=at + 1);
                assert_eq!(argv, baseline);
            }
        }
    }
}

#[tokio::test]
async fn schema_does_not_weaken_native_tool_checks() {
    let provider = Provider::Claude;
    for (schema, records, expected) in [
        (
            None,
            vec![init(&["StructuredOutput"], json!([]))],
            "permission_denied",
        ),
        (
            None,
            vec![
                init(&[], json!([])),
                tool("StructuredOutput", "tool_use", true),
            ],
            "permission_denied",
        ),
        (
            Some(SCHEMA),
            vec![init(&["structuredoutput"], json!([]))],
            "permission_denied",
        ),
        (
            Some(SCHEMA),
            vec![init(&["StructuredOutput"], json!([{"name":"unexpected"}]))],
            "permission_denied",
        ),
        (
            Some(SCHEMA),
            vec![
                init(&["StructuredOutput"], json!([])),
                tool("Bash", "tool_use", false),
            ],
            "permission_denied",
        ),
        (
            Some(SCHEMA),
            vec![
                init(&["StructuredOutput"], json!([])),
                tool("StructuredOutput", "server_tool_use", true),
            ],
            "permission_denied",
        ),
        (
            Some(SCHEMA),
            vec![init(&["StructuredOutput"], Value::Null)],
            "protocol_error",
        ),
        (Some(SCHEMA), vec![], "protocol_error"),
    ] {
        let fake = Fake::new(provider, true, records, terminal(provider));
        let result = drive(
            fake.request(schema, Permission::PromptOnly),
            only_route(provider),
            |_, _| ready(()),
        )
        .await;
        assert_eq!(result["error"]["code"], expected, "{result}");
    }
    let provider = Provider::Codex;
    let record = json!({"emit": {"type": "item.started", "item": {"type": "command_execution"}}});
    let fake = Fake::new(provider, true, vec![record], terminal(provider));
    let result = drive(
        fake.request(Some(SCHEMA), Permission::PromptOnly),
        only_route(provider),
        |_, _| ready(()),
    )
    .await;
    assert_eq!(result["error"]["code"], "permission_denied", "{result}");
}

#[tokio::test]
async fn schema_rejects_both_tool_record_forms_before_attestation() {
    let provider = Provider::Claude;
    for (stream, schema) in [
        (true, None),
        (false, None),
        (true, Some(SCHEMA)),
        (false, Some(SCHEMA)),
    ] {
        let fake = Fake::new(
            provider,
            true,
            vec![tool("Bash", "tool_use", stream), init(&[], json!([]))],
            terminal(provider),
        );
        let result = drive(
            fake.request(schema, Permission::PromptOnly),
            only_route(provider),
            |_, _| ready(()),
        )
        .await;
        if schema.is_some() {
            assert_eq!(result["error"]["code"], "permission_denied", "{result}");
        } else {
            assert_eq!(result["status"], "succeeded", "{result}");
        }
    }
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn codex_schema_resume_checks_parent_and_nested_help_separately() {
    const CHILD: &str = "S2A_RESUME_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // The native writer claim must use the confined root, including on Windows.
        let root = TemporaryDirectory::for_test();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "run_schema_tests::codex_schema_resume_checks_parent_and_nested_help_separately",
            ])
            .env(CHILD, "1")
            .env(crate::hooks::CONFINE, root.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    let provider = Provider::Codex;
    let nested_help =
        include_str!("../../../../../protocol/conformance/help/codex-exec-resume.txt");
    // Exercise Windows checkout line endings on every host.
    let as_crlf = |help: &str| help.lines().collect::<Vec<_>>().join("\r\n");
    for (parent_schema, nested_positionals) in [(true, true), (false, true), (true, false)] {
        let fake = Fake::new(provider, false, vec![
            json!({"emit":{"type":"thread.started","thread_id":RESUME_ID}}),
            json!({"emit":{"type":"turn.started"}}),
        ], terminal(provider));
        let scenario_path = fake.root.path().join("scenario.json");
        let store = fake.root.path().join("store");
        platform::create_private_directory(&store).unwrap();
        let mut env = crate::providers::child_environment();
        env.push(("CODEX_HOME".into(), store.into_os_string()));
        let parent_help = as_crlf(EXEC_HELP);
        let nested_help = as_crlf(nested_help);
        let hook = Box::new(move |spec: &Spec| {
            let help = match spec.argv[2..]
                .iter()
                .map(|arg| arg.to_str().unwrap())
                .collect::<Vec<_>>()
                .as_slice()
            {
                ["exec", "--help"] => with_schema_help(&parent_help, provider, parent_schema),
                ["exec", "resume", "--help"] if !nested_positionals => {
                    nested_help.replace("[SESSION_ID]", "")
                }
                ["exec", "resume", "--help"] => {
                    with_schema_help(&nested_help, provider, !parent_schema)
                }
                ["app-server", "--help"] => APP_HELP.to_owned(),
                _ => return Ok(()),
            };
            // Each probe starts after the preceding probe exited.
            let mut scenario: Value = serde_json::from_slice(&fs::read(&scenario_path)?).unwrap();
            scenario["help"]["raw"] = json!(help);
            fs::write(&scenario_path, scenario.to_string())
        });
        let mut request = fake.request(Some(SCHEMA), Permission::PromptOnly);
        request.persistent = true;
        request.resume_session_id = Some(RESUME_ID.to_owned());
        let routes = vec![route(provider, Permission::PromptOnly, Retention::Resume)];
        let run = drive(request, routes, |_, _| ready(()));
        let result = BEFORE_SPAWN
            .scope(hook, process::CHILD_ENVIRONMENT.scope(env, run))
            .await;
        if parent_schema && nested_positionals {
            assert_eq!(result["status"], "succeeded", "{result}");
            let argv = fake.inference_argv();
            let index = |arg| argv.iter().position(|word| word == arg).unwrap();
            assert!(index("--output-schema") < index("resume"));
        } else {
            assert_eq!(result["error"]["code"], "unsupported_setting", "{result}");
            let missing = if parent_schema {
                "subcommand"
            } else {
                "--output-schema"
            };
            assert!(
                result["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(missing),
                "{result}"
            );
            assert!(fake.observations().iter().all(|row| row["kind"] == "help"));
        }
    }
}

#[derive(Clone, Copy)]
enum Completion {
    Success,
    Failure,
    SpawnFailure,
    Cancel,
    Timeout,
    SdkEof,
    Replacement,
}

#[tokio::test]
async fn schema_file_stays_owned_through_settlement_on_every_exit() {
    let provider = Provider::Codex;
    for (completion, status, code) in [
        (Completion::Success, "succeeded", Value::Null),
        (Completion::Failure, "failed", json!("provider_error")),
        (
            Completion::SpawnFailure,
            "failed",
            json!("permission_denied"),
        ),
        (Completion::Cancel, "cancelled", json!("cancelled")),
        (Completion::Timeout, "timed_out", json!("timeout")),
        (Completion::SdkEof, "cancelled", json!("cancelled")),
        (Completion::Replacement, "succeeded", Value::Null),
    ] {
        let steps = match completion {
            Completion::Failure => {
                vec![
                    json!({"emit": {"type": "turn.failed", "error": {"message": "Synthetic failure"}}}),
                    json!({"exit": 1}),
                ]
            }
            Completion::Cancel | Completion::Timeout | Completion::SdkEof => vec![
                json!({"touch": "prompt-read"}),
                json!({"wait_for_file": "leave", "timeout_ms": 19000}),
            ],
            _ => terminal(provider),
        };
        let fake = Fake::new(provider, true, vec![], steps);
        let mut request = fake.request(Some(SCHEMA), Permission::PromptOnly);
        if matches!(completion, Completion::Timeout) {
            request.deadline_seconds = 4.0;
        }
        let (entered, at_settlement) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        let gate = RefCell::new(Some(SettlementGate { entered, resume }));
        let owned_path = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&owned_path);
        let before_spawn = Box::new(move |spec: &Spec| {
            if let Some(path) = arg_value(&spec.argv, "--output-schema") {
                capture.replace(Some(PathBuf::from(path)));
                if matches!(completion, Completion::SpawnFailure) {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
            }
            Ok(())
        });
        let observed = Rc::new(Cell::new(false));
        let observed_at_writer = Rc::clone(&observed);
        let captured = Rc::clone(&owned_path);
        let before_finished = Box::new(move || {
            assert!(!observed_at_writer.replace(true));
            let captured = captured.borrow();
            let path = captured.as_ref().unwrap();
            if matches!(completion, Completion::Replacement) {
                assert_eq!(fs::read_to_string(path).unwrap(), "replacement");
            } else {
                assert!(!path.exists());
                assert!(!path.parent().unwrap().exists());
            }
        });
        let fixture = &fake;
        let seen = &owned_path;
        let control = |sender: mpsc::Sender<Inbound>, writer: Writer| async move {
            if matches!(completion, Completion::Cancel | Completion::SdkEof) {
                let ready = fixture.root.path().join("prompt-read");
                while !ready.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let frame = if matches!(completion, Completion::Cancel) {
                    Inbound::Cancel
                } else {
                    Inbound::Eof
                };
                sender.send(frame).await.unwrap();
            }
            at_settlement.await.unwrap();
            assert!(writer.take_finished_for_test().is_none());
            let path = seen
                .borrow()
                .clone()
                .expect("inference spawn was not attempted");
            assert!(path.is_absolute() && !path.starts_with(&fixture.workspace));
            assert_eq!(fs::read_to_string(&path).unwrap(), SCHEMA);
            let records = fixture.observations();
            let file = records.iter().find_map(|row| row.get("file_arg"));
            assert_eq!(
                file.is_none(),
                matches!(completion, Completion::SpawnFailure)
            );
            if let Some(file) = file {
                assert_eq!(file["content"], SCHEMA);
            }
            if matches!(completion, Completion::Timeout) {
                assert!(fixture.root.path().join("prompt-read").exists());
            }
            if matches!(completion, Completion::Replacement) {
                fs::rename(&path, path.with_file_name("original.json")).unwrap();
                fs::write(&path, "replacement").unwrap();
            }
            release.send(()).unwrap();
        };
        let run = drive(request, only_route(provider), control);
        let result = BEFORE_SPAWN
            .scope(
                before_spawn,
                BEFORE_FINISHED.scope(before_finished, SETTLEMENT.scope(gate, run)),
            )
            .await;
        assert!(observed.get(), "the writer did not observe cleanup");
        assert_eq!(result["status"], status, "{result}");
        assert_eq!(result["error"]["code"], code, "{result}");
        let path = owned_path.borrow_mut().take().unwrap();
        let directory = path.parent().unwrap();
        if matches!(completion, Completion::Replacement) {
            let original = path.with_file_name("original.json");
            assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
            assert_eq!(fs::read_to_string(&original).unwrap(), SCHEMA);
            fs::remove_file(original).unwrap();
            fs::remove_file(&path).unwrap();
            fs::remove_dir(directory).unwrap();
        }
    }
}

async fn count_spawn_attempts<T>(
    include: impl Fn(&Spec) -> bool + 'static,
    task: impl Future<Output = T>,
) -> (T, usize) {
    let attempts = Rc::new(Cell::new(0));
    let count = Rc::clone(&attempts);
    let hook = Box::new(move |spec: &Spec| {
        if include(spec) {
            count.set(count.get() + 1);
        }
        Ok(())
    });
    (BEFORE_SPAWN.scope(hook, task).await, attempts.get())
}

#[cfg(unix)]
#[tokio::test]
async fn injected_e2big_stops_help_account_and_inference_without_retry() {
    let provider = Provider::Claude;
    let stage = |argv: &[OsString]| {
        if argv.last().is_some_and(|arg| arg == "--help") {
            "help"
        } else if argv.iter().any(|arg| arg == "auth") {
            "account"
        } else {
            "run"
        }
    };
    for (fail_stage, schema, expected) in [
        ("help", Some(SCHEMA), "invalid_request"),
        ("account", Some(SCHEMA), "invalid_request"),
        ("run", Some(SCHEMA), "invalid_request"),
        ("run", None, "provider_error"),
    ] {
        let fake = Fake::new(provider, true, vec![], terminal(provider));
        let attempts = Rc::new(RefCell::new(Vec::new()));
        let capture = Rc::clone(&attempts);
        let hook = Box::new(move |spec: &Spec| {
            let stage = stage(&spec.argv);
            capture.borrow_mut().push(stage);
            if stage == fail_stage {
                return Err(io::Error::from_raw_os_error(libc::E2BIG));
            }
            Ok(())
        });
        let run = drive(
            fake.request(schema, Permission::PromptOnly),
            only_route(provider),
            |_, _| ready(()),
        );
        let result = BEFORE_SPAWN.scope(hook, run).await;
        assert_eq!(result["error"]["code"], expected, "{result}");
        if expected == "invalid_request" {
            assert!(result.get("auth_source").is_none(), "{result}");
        } else {
            assert_eq!(result["auth_source"], "subscription");
        }
        let attempts = attempts.borrow();
        assert_eq!(attempts.last().copied(), Some(fail_stage));
        assert_eq!(
            attempts
                .iter()
                .filter(|&&stage| stage == fail_stage)
                .count(),
            1
        );
        assert!(fake.observations().iter().all(|row| row["kind"] != "run"));
    }
}

#[cfg(unix)]
fn padded_environment(bytes: usize) -> Vec<(OsString, OsString)> {
    let mut env = crate::providers::child_environment();
    env.extend((0..bytes.div_ceil(32768)).map(|index| {
        let count = (bytes - index * 32768).min(32768);
        (
            format!("SYNTHETIC_{index}").into(),
            "x".repeat(count).into(),
        )
    }));
    env
}

#[cfg(unix)]
#[tokio::test]
async fn e2big_is_terminal_for_discovery_but_an_ordinary_spawn_error_falls_back() {
    process::start_test_spawner();
    let provider = Provider::Claude;
    for (errno, terminal) in [(libc::E2BIG, true), (libc::EACCES, false)] {
        let fake = Fake::new(provider, true, vec![], vec![]);
        let first = evidence::schema_fake_cli().to_owned();
        let second = fake.root.path().join("claude");
        fake_cli::executable::copy(&first, &second).unwrap();
        fs::copy(
            fake.root.path().join("scenario.json"),
            second.with_extension("scenario.json"),
        )
        .unwrap();
        let hook = Box::new({
            let first = first.clone();
            move |spec: &Spec| {
                if spec.argv[0] == first {
                    return Err(io::Error::from_raw_os_error(errno));
                }
                Ok(())
            }
        });
        let (_handle, stop) = process::stop_channel();
        let launch = crate::providers::claude_status_launch();
        let launches = [&launch];
        let selection = crate::operation::find_installation(
            provider,
            platform::current().unwrap(),
            None,
            &launches,
            fake.root.path(),
            &stop,
            tokio::time::Instant::now() + Duration::from_secs(10),
        );
        let result = crate::operation::TEST_DISCOVERY_CANDIDATES
            .scope(
                vec![first, second.clone()],
                BEFORE_SPAWN.scope(hook, process::CHECK_RUN_ARGUMENTS.scope((), selection)),
            )
            .await;
        if terminal {
            assert_eq!(result.err().unwrap().code(), Some("invalid_request"));
            assert!(fake.observations().is_empty());
        } else {
            let installation = result.unwrap();
            assert!(installation.compatible());
            assert_eq!(installation.argv[0], second);
            assert!(!fake.observations().is_empty());
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn oversized_account_argv_refuses_after_help_and_before_spawn() {
    let provider = Provider::Codex;
    let fake = Fake::new(provider, true, vec![], terminal(provider));
    let request = fake.request(Some(SCHEMA), Permission::PromptOnly);
    let mut help = Spec {
        argv: request
            .executable
            .as_ref()
            .unwrap()
            .iter()
            .map(OsString::from)
            .chain(["app-server".into(), "--help".into()])
            .collect(),
        cwd: fake.workspace.clone(),
        env: padded_environment(process::argument_limit().unwrap() - 32768),
        label: "help",
    };
    // Pad up to the exact boundary using the same encoder as the real launch.
    help.env.push(("PADDING".into(), OsString::new()));
    let last = help.env.len() - 1;
    let (mut fits, mut exceeds) = (0, 32768);
    while exceeds - fits > 1 {
        let padding = (fits + exceeds) / 2;
        help.env[last].1 = "x".repeat(padding).into();
        if help.check_argument_size().is_ok() {
            fits = padding;
        } else {
            exceeds = padding;
        }
    }
    help.env[last].1 = "x".repeat(fits).into();
    help.check_argument_size().unwrap();
    let run = drive(request, only_route(provider), |_, _| ready(()));
    let (result, attempts) = count_spawn_attempts(
        |spec| spec.argv.last().is_none_or(|arg| arg != "--help"),
        process::CHILD_ENVIRONMENT.scope(help.env, run),
    )
    .await;
    assert_eq!(result["error"]["code"], "invalid_request", "{result}");
    assert_eq!(attempts, 0);
    let records = fake.observations();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|row| row["kind"] == "help"));
}

#[cfg(unix)]
#[tokio::test]
async fn posix_guard_counts_the_actual_child_environment_before_help() {
    let arg_max = process::argument_limit().unwrap();
    let provider = Provider::Claude;
    for fits in [true, false] {
        let fake = Fake::new(
            provider,
            true,
            vec![init(&["StructuredOutput"], json!([]))],
            terminal(provider),
        );
        let bytes = if fits { arg_max / 2 } else { arg_max };
        let env = padded_environment(bytes);
        let run = drive(
            fake.request(Some(SCHEMA), Permission::PromptOnly),
            only_route(provider),
            |_, _| ready(()),
        );
        let (result, attempts) =
            count_spawn_attempts(|_| true, process::CHILD_ENVIRONMENT.scope(env, run)).await;
        assert_eq!(attempts > 0, fits);
        if fits {
            assert_eq!(result["status"], "succeeded", "{result}");
        } else {
            assert_eq!(result["error"]["code"], "invalid_request", "{result}");
            assert!(fake.observations().is_empty());
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_oversized_fixed_argument_refuses_before_running_help() {
    // SAFETY: sysconf accepts these constants without an input buffer.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let limit = (32 * page) as usize;
    assert!(limit + 8192 < process::argument_limit().unwrap());
    for (bytes, expected, launched) in [
        (limit - 1, "unsupported_setting", true),
        (limit, "invalid_request", false),
    ] {
        let provider = Provider::Claude;
        let fake = Fake::new(provider, true, vec![], terminal(provider));
        let mut request = fake.request(Some(SCHEMA), Permission::PromptOnly);
        request.executable.as_mut().unwrap().push("x".repeat(bytes));
        let run = drive(request, only_route(provider), |_, _| ready(()));
        let (result, attempts) = count_spawn_attempts(|_| true, run).await;
        assert_eq!(attempts > 0, launched);
        assert_eq!(result["error"]["code"], expected, "{result}");
        // The fake records the valid native launch but has no such help scope.
        assert_eq!(
            fake.observations().iter().any(|row| row["kind"] == "help"),
            launched
        );
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_quote_heavy_schema_is_guarded_before_inference() {
    use windows_sys::Win32::Foundation::ERROR_FILENAME_EXCED_RANGE;
    let provider = Provider::Claude;
    for (quotes, expected, launched) in [
        (7_800, Value::Null, true),
        (8_085, json!("invalid_request"), false),
    ] {
        let mut schema: Value = serde_json::from_str(SCHEMA).unwrap();
        schema["description"] = json!("\"".repeat(quotes));
        let fake = Fake::new(
            provider,
            true,
            vec![init(&["StructuredOutput"], json!([]))],
            terminal(provider),
        );
        let mut request = fake.request(Some(&schema.to_string()), Permission::PromptOnly);
        // Reserve room in the argument vector beyond the schema itself. The
        // fake accepts a model while help only sees the plain launcher prefix.
        request.selection.model = Some("m".repeat(120));
        let run = drive(request, only_route(provider), |_, _| ready(()));
        let (result, attempts) =
            count_spawn_attempts(|spec| arg_value(&spec.argv, "--json-schema").is_some(), run)
                .await;
        assert_eq!(attempts, usize::from(launched));
        assert_eq!(result["error"]["code"], expected, "{result}");
        assert_eq!(
            fake.observations().iter().any(|row| row["kind"] == "run"),
            launched
        );
    }
    let fake = Fake::new(provider, true, vec![], terminal(provider));
    let run = drive(
        fake.request(Some(SCHEMA), Permission::PromptOnly),
        only_route(provider),
        |_, _| ready(()),
    );
    let hook = Box::new(|spec: &Spec| {
        if arg_value(&spec.argv, "--json-schema").is_some() {
            return Err(io::Error::from_raw_os_error(
                ERROR_FILENAME_EXCED_RANGE as i32,
            ));
        }
        Ok(())
    });
    let result = BEFORE_SPAWN.scope(hook, run).await;
    assert_eq!(result["error"]["code"], "provider_error", "{result}");
}

fn image_fixture(hold_result: bool) -> (Fake, RunFrame) {
    use crate::image_input::Image;
    use crate::providers::claude_session::images::native;
    let fake = Fake::new(Provider::Claude, true, Vec::new(), Vec::new());
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let data = ["AAAA", "AAAB"];
    let mut request = fake.request(None, Permission::PromptOnly);
    request.selection.model = Some("haiku".into());
    request.images = data.map(|data| Image { data: data.to_owned() }).into();
    let blocks: Vec<_> = data.iter().map(|data| {
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":data}})
    }).collect();
    let (held, trigger) = (json!({"$var":"held"}), json!({"$var":"trigger"}));
    let mut script = vec![
        json!({"expect":{"type":"control_request","request_id":"image-initialize","request":{"subtype":"initialize"}}}),
        json!({"send":native::ready(native::MODEL)}),
        json!({"expect":{"type":"user","shouldQuery":false,"message":{"role":"user","content":blocks}},
            "capture":{"held":"/uuid"}}),
        json!({"send":native::init()}),
        json!({"send":native::replay(held.clone(), json!(blocks))}),
        json!({"send":native::result(held, 0, "")}),
        json!({"expect":{"type":"user","shouldQuery":true, "message":{"role":"user",
          "content":[{"type":"text","text":PROMPT}]}}, "capture":{"trigger":"/uuid"}}),
    ];
    if hold_result {
        script.extend([json!({"touch":"turn-ready"}), json!({"wait_for_file":"turn-resume"})]);
    }
    script.extend([
        json!({"send":native::init()}),
        json!({"send":native::replay(trigger.clone(), json!([{"type":"text","text":PROMPT}]))}),
        json!({"send":native::result(trigger, 1, "Synthetic image answer.")}),
    ]);
    scenario["session"] = json!({"script":script});
    scenario["version"] = json!("2.1.351 (Claude Code)");
    scenario["record_env"] = json!(["ANTHROPIC_CONFIG_DIR", "DISABLE_COMPACT"]);
    fs::write(path, scenario.to_string()).unwrap();
    (fake, request)
}

fn validator_fixture(root: &std::path::Path, steps: Vec<Value>) -> Vec<std::ffi::OsString> {
    let path = root.join("validator.json");
    fs::write(&path, json!({"run":{"steps":steps}}).to_string()).unwrap();
    vec![evidence::schema_fake_cli().as_os_str().to_owned(), path.into_os_string()]
}

fn helper_success() -> Vec<Value> {
    vec![json!({"read_stdin":{}}), json!({"emit":["image/png", "image/png"]})]
}

async fn wait_fixture(path: &std::path::Path) {
    tokio::time::timeout(Duration::from_secs(8), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("fake process never reached its checkpoint");
}

#[tokio::test]
async fn image_run_entry_validates_then_releases_and_reports_private_residue() {
    use crate::image_input::validator::TEST_VALIDATOR_ARGV;
    use crate::operation::TEST_IMAGE_ROUTE;
    for private_residue in [false, true] {
        let (fake, request) = image_fixture(private_residue);
        let root = fake.root.path();
        let result = TEST_VALIDATOR_ARGV.scope(validator_fixture(root, helper_success()),
            TEST_IMAGE_ROUTE.scope((), drive(request, vec![], |_, _| async {
                if private_residue {
                    wait_fixture(&root.join("turn-ready")).await;
                    let path = fake.observations().into_iter()
                        .find(|row| row["kind"] == "session" && row["argv"].is_array())
                        .unwrap()["env"]["ANTHROPIC_CONFIG_DIR"].as_str().unwrap().to_owned();
                    let marker = std::path::Path::new(&path).parent().unwrap().join(".agent-subprocess-owner");
                    fs::write(marker, "changed synthetic marker").unwrap();
                    fs::write(root.join("recorded-profile"), path).unwrap();
                    fs::write(root.join("turn-resume"), []).unwrap();
                }
            })),
        ).await;
        if private_residue {
            assert_eq!(result["error"]["code"], "image_cleanup_failed");
            assert_eq!(result["image_cleanup_error"]["reason"], "private_residue");
            let path = fs::read_to_string(root.join("recorded-profile")).unwrap();
            let retained = std::path::Path::new(&path).parent().unwrap();
            assert!(retained.is_dir());
            fs::remove_dir_all(retained).unwrap();
        } else {
            assert_eq!(result["status"], "succeeded", "{result}");
            assert_eq!(result["text"], "Synthetic image answer.");
            let session = fake.observations().into_iter()
                .find(|row| row["kind"] == "session" && row["argv"].is_array()).unwrap();
            assert_eq!(session["env"]["DISABLE_COMPACT"], "1");
            assert!(session["argv"].as_array().unwrap().contains(&json!("--replay-user-messages")));
        }
    }
}

#[tokio::test]
async fn image_run_stops_a_cli_that_never_accepts_and_keeps_a_cancel_and_the_deadline() {
    use crate::image_input::validator::TEST_VALIDATOR_ARGV;
    use crate::operation::TEST_IMAGE_ROUTE;
    use crate::providers::claude_session::images::TEST_ACCEPTANCE_LIMIT;
    for (limit, deadline, cancel, expected) in [
        (300, 18.0, false, "unsupported_input"),
        (60_000, 18.0, true, "cancelled"),
        (60_000, 6.0, false, "timeout"),
    ] {
        let (fake, mut request) = image_fixture(false);
        request.deadline_seconds = deadline;
        let root = fake.root.path();
        let path = root.join("scenario.json");
        let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.truncate(4);
        script.extend([json!({"touch":"turn-held"}), json!({"wait_for_file":"never"})]);
        fs::write(path, scenario.to_string()).unwrap();
        let result = TEST_VALIDATOR_ARGV.scope(validator_fixture(root, helper_success()),
            TEST_ACCEPTANCE_LIMIT.scope(Duration::from_millis(limit), TEST_IMAGE_ROUTE.scope((),
                drive(request, vec![], |sender, _| async move {
                    if cancel {
                        wait_fixture(&root.join("turn-held")).await;
                        sender.send(Inbound::Cancel).await.unwrap();
                    }
                })))).await;
        assert_eq!(result["error"]["code"], expected, "{result}");
        assert!(result.get("image_cleanup_error").is_none());
        assert!(!fake.observations().iter().any(|row| row["received"]["shouldQuery"] == true));
    }
}

/// What the CLI reports about itself during the hold decides the result.
#[tokio::test]
async fn image_run_reports_a_native_failure_before_the_release() {
    use crate::image_input::validator::TEST_VALIDATOR_ARGV;
    use crate::operation::TEST_IMAGE_ROUTE;
    use crate::providers::claude_session::images::native;
    let refused = |text: &str| {
        let mut result = native::result(json!({"$var":"held"}), 1, text);
        result["is_error"] = json!(true);
        json!({"send":result})
    };
    let message = json!({"send":{"type":"assistant","session_id":native::SESSION,"error":"authentication_failed",
        "message":{"model":"<synthetic>","content":[{"type":"text","text":"Please run /login"}]}}});
    let start_error = json!({"send":{"type":"control_response","response":{"request_id":"image-initialize",
        "subtype":"error","error":"Not logged in"}}});
    // The number of scripted steps kept, the steps after them, and the exit code.
    let cases = [
        ("crash", 3, vec![], 7, "provider_error"),
        ("crash after init", 4, vec![], 7, "provider_error"),
        ("stderr", 3, vec![json!({"stderr":"Error: Not logged in\n"})], 1, "auth_required"),
        ("early exit", 4, vec![], 0, "protocol_error"),
        ("refused result", 4, vec![refused("Please run /login")], 1, "auth_required"),
        ("refused message", 4, vec![message, refused("Please run /login")], 1, "auth_required"),
        ("unknown refusal", 4, vec![refused("Synthetic failure.")], 1, "provider_error"),
        ("refused start", 1, vec![start_error], 0, "auth_required"),
    ];
    for (name, kept, steps, code, expected) in cases {
        let (fake, request) = image_fixture(false);
        let root = fake.root.path();
        let path = root.join("scenario.json");
        let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.truncate(kept);
        script.extend(steps);
        script.push(json!({"exit":code}));
        fs::write(path, scenario.to_string()).unwrap();
        let result = TEST_VALIDATOR_ARGV.scope(validator_fixture(root, helper_success()),
            TEST_IMAGE_ROUTE.scope((), drive(request, vec![], |_, _| ready(())))).await;
        assert_eq!(result["error"]["code"], expected, "{name}: {result}");
        assert!(!fake.observations().iter().any(|row| row["received"]["shouldQuery"] == true), "{name}");
    }
}

#[tokio::test]
async fn image_run_entry_handles_validator_crash_exhaustion_bad_reply_and_spawn_failure() {
    use crate::image_input::validator::TEST_VALIDATOR_ARGV;
    use crate::operation::TEST_IMAGE_ROUTE;
    for action in ["crash", "budget", "malformed", "bad_reply", "spawn"] {
        let (fake, request) = image_fixture(false);
        let root = fake.root.path();
        let argv = match action {
            "crash" => validator_fixture(root, vec![json!({"exit":101})]),
            "budget" => validator_fixture(root, vec![json!({"exit":4})]),
            "malformed" => validator_fixture(root, vec![json!({"exit":3})]),
            "bad_reply" => validator_fixture(root, vec![json!({"emit":["text/plain"]})]),
            "spawn" => vec![root.join("missing-helper").into_os_string()],
            _ => unreachable!(),
        };
        let result = TEST_VALIDATOR_ARGV.scope(argv,
            TEST_IMAGE_ROUTE.scope((), drive(request, vec![], |_, _| async {}))).await;
        let expected = if action == "malformed" { "invalid_request" } else { "image_validation_failed" };
        assert_eq!(result["error"]["code"], expected, "{action}: {result}");
        assert!(!fake.observations().iter().any(|row| row["kind"] == "session"));
    }
}

#[tokio::test]
async fn image_run_entry_cancels_validator_on_cancel_and_disconnect() {
    use crate::image_input::validator::TEST_VALIDATOR_ARGV;
    use crate::operation::TEST_IMAGE_ROUTE;
    for action in [Inbound::Cancel, Inbound::Eof] {
        let (fake, request) = image_fixture(false);
        let root = fake.root.path();
        let argv = validator_fixture(root, vec![json!({"touch":"helper-ready"}), json!({"sleep_ms":10000})]);
        let result = TEST_VALIDATOR_ARGV.scope(argv,
            TEST_IMAGE_ROUTE.scope((), drive(request, vec![], |sender, _| async move {
                wait_fixture(&root.join("helper-ready")).await;
                sender.send(action).await.unwrap();
            }))).await;
        assert_eq!(result["error"]["code"], "cancelled", "{result}");
        assert!(!fake.observations().iter().any(|row| row["kind"] == "session"));
    }
}

#[tokio::test]
async fn image_run_reports_unsettled_descendant_before_release_of_ownership() {
    use crate::image_input::validator::TEST_VALIDATOR_ARGV;
    use crate::operation::TEST_IMAGE_ROUTE;
    let (fake, request) = image_fixture(false);
    let root = fake.root.path();
    let argv = validator_fixture(root, vec![
        json!({"spawn":{"steps":[{"sleep_ms":1500},{"touch":"descendant-survived"}]}}),
        json!({"touch":"helper-ready"}),
        json!({"sleep_ms":10000}),
    ]);
    process::start_test_spawner();
    let writer = Writer::new();
    let permit = std::sync::Arc::new(tokio::sync::Notify::new());
    let (sender, opened) = oneshot::channel();
    let serve = super::serve(|_, input, _, _| {
        input.try_send(Inbound::Run(request)).unwrap();
        sender.send(input).unwrap();
        Ok((writer.clone(), || {}))
    });
    let runner = TEST_VALIDATOR_ARGV.scope(argv, TEST_IMAGE_ROUTE.scope((),
        process::TEST_UNCONFIRMED_CLEANUP.scope(("image-validator", permit.clone()), serve)));
    let controller = async {
        let input = opened.await.unwrap();
        wait_fixture(&root.join("helper-ready")).await;
        input.send(Inbound::Cancel).await.unwrap();
        let result = loop {
            if let Some(frame) = writer.take_finished_for_test() {
                break frame["result"].clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(result["error"]["code"], "cancelled");
        assert_eq!(result["image_cleanup_error"]["reason"], "process_unsettled");
        permit.notify_one();
        input
    };
    let (code, _input) = tokio::time::timeout(Duration::from_secs(12), async { tokio::join!(runner, controller) })
        .await.unwrap();
    assert_eq!(code, 0);
    assert!(writer.take_finished_for_test().is_none());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!root.join("descendant-survived").exists());
}

#[tokio::test]
async fn guard_threshold_refusal_at_run_entry_prevents_inference() {
    use crate::auth::{LimitKind, Window, guard::TEST_PROVEN_USAGE};
    let fake = Fake::new(Provider::Claude, true, Vec::new(), Vec::new());
    let mut request = fake.request(None, Permission::PromptOnly);
    request.usage_guard = crate::usage_headroom::Guard::parse(Some(&json!(r#"{"session":80,"weekly":100}"#)), None).unwrap();
    let sample = Window {kind: LimitKind::Session, used_percent: 85.0, resets_at: Some("2030-01-01T00:00:00Z".into())};
    let result = TEST_PROVEN_USAGE.scope((vec![sample], Duration::from_secs(10)),
        drive(request, vec![], |_, _| async {})).await;
    assert_eq!(result["error"]["code"], "usage_headroom");
    assert_eq!(result["usage_readings"][0]["used_percent"], 85.0);
    assert!(!fake.observations().iter().any(|row| row["kind"] == "run"));
}

#[cfg(not(windows))]
#[tokio::test]
async fn combined_image_guard_rechecks_expired_usage_before_release() {
    use crate::auth::{LimitKind, Window, guard::TEST_PROVEN_USAGE};
    use crate::image_input::validator::TEST_VALIDATOR_ARGV;
    use crate::operation::TEST_IMAGE_ROUTE;
    for expires in [false, true] {
        let (fake, mut request) = image_fixture(false);
        let root = fake.root.path();
        if expires {
            let path = root.join("scenario.json");
            let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            scenario["session"]["script"].as_array_mut().unwrap().insert(3, json!({"sleep_ms":1000}));
            fs::write(path, scenario.to_string()).unwrap();
        }
        request.usage_guard = crate::usage_headroom::Guard::parse(Some(&json!(r#"{"session":80}"#)), None).unwrap();
        let sample = Window {kind: LimitKind::Session, used_percent: 70.0, resets_at: Some("2030-01-01T00:00:00Z".into())};
        let lifetime = Duration::from_millis(if expires { 600 } else { 5000 });
        let result = TEST_VALIDATOR_ARGV.scope(validator_fixture(root, helper_success()),
            TEST_PROVEN_USAGE.scope((vec![sample], lifetime), TEST_IMAGE_ROUTE.scope((),
                drive(request, vec![], |_, _| async {})))).await;
        let releases = fake.observations().into_iter()
            .filter(|record| record["received"]["shouldQuery"] == true).count();
        if expires {
            assert_eq!(result["error"]["code"], "usage_unavailable");
            assert!(result.get("usage_readings").is_none());
            assert_eq!(releases, 0);
        } else {
            assert_eq!(result["status"], "succeeded", "{result}");
            assert_eq!(result["usage_readings"][0]["used_percent"], 70.0);
            assert_eq!(releases, 1);
        }
    }
}

#[tokio::test]
async fn image_run_keeps_the_run_deadline_when_validation_is_interrupted() {
    use crate::image_input::validator::TEST_VALIDATOR_ARGV;
    use crate::operation::TEST_IMAGE_ROUTE;
    let (fake, mut request) = image_fixture(false);
    request.deadline_seconds = 3.0;
    let root = fake.root.path();
    let argv = validator_fixture(root, vec![json!({"touch":"helper-ready"}), json!({"sleep_ms":10000})]);
    let result = TEST_VALIDATOR_ARGV.scope(argv,
        TEST_IMAGE_ROUTE.scope((), drive(request, vec![], |_, _| async {}))).await;
    assert!(root.join("helper-ready").exists());
    assert_eq!(result["error"]["code"], "timeout");
    assert!(!fake.observations().iter().any(|row| row["kind"] == "session"));
}

async fn result_during_cleanup(
    request: RunFrame,
    label: &'static str,
    pending_spawn: bool,
) -> Value {
    process::start_test_spawner();
    let writer = Writer::new();
    let permit = std::sync::Arc::new(tokio::sync::Notify::new());
    let reply_ready = std::sync::Arc::new(tokio::sync::Notify::new());
    let (sender, opened) = oneshot::channel();
    let serve = super::serve(|_, input, _, _| {
        input.try_send(Inbound::Run(request)).unwrap();
        sender.send(input).unwrap();
        Ok((writer.clone(), || {}))
    });
    let controller = async {
        let input = opened.await.unwrap();
        if pending_spawn {
            reply_ready.notified().await;
            input.send(Inbound::Cancel).await.unwrap();
        }
        let frame = loop {
            if let Some(frame) = writer.take_finished_for_test() {
                break frame;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        permit.notify_one();
        (frame["result"].clone(), input)
    };
    let (code, (result, _input)) = tokio::time::timeout(Duration::from_secs(8), async {
        if pending_spawn {
            tokio::join!(process::TEST_SPAWN_REPLY_DELAY.scope((label, reply_ready.clone(), permit.clone()), serve), controller)
        } else {
            tokio::join!(process::TEST_UNCONFIRMED_CLEANUP.scope((label, permit.clone()), serve), controller)
        }
    }).await.expect("the terminal frame must arrive while cleanup still owns the child");
    assert_eq!(code, 0);
    assert!(writer.take_finished_for_test().is_none());
    result
}

#[tokio::test]
async fn delayed_image_cleanup_preserves_validation_and_native_errors() {
    use crate::image_input::validator::TEST_VALIDATOR_ARGV;
    use crate::operation::TEST_IMAGE_ROUTE;
    for (label, expected) in [("image-validator", "image_validation_failed"), ("run", "auth_required")] {
        let (fake, request) = image_fixture(false);
        let root = fake.root.path();
        let helper = if label == "image-validator" {
            vec![json!({"read_stdin":{}})]
        } else {
            let path = root.join("scenario.json");
            let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let mut failed = crate::providers::claude_session::images::native::result(json!({"$var":"trigger"}), 1, "Please log in.");
            failed["subtype"] = json!("error_during_execution");
            failed["is_error"] = json!(true);
            scenario["session"]["script"][9] = json!({"send":failed});
            scenario["session"]["exit_code"] = json!(1);
            fs::write(path, scenario.to_string()).unwrap();
            helper_success()
        };
        let result = TEST_VALIDATOR_ARGV.scope(validator_fixture(root, helper),
            TEST_IMAGE_ROUTE.scope((), result_during_cleanup(request, label, false))).await;
        assert_eq!(result["error"]["code"], expected, "{result}");
        assert_eq!(result["image_cleanup_error"]["reason"], "process_unsettled");
    }
}

#[tokio::test]
async fn guarded_account_probe_reports_unsettled_before_releasing_ownership() {
    let fake = Fake::new(Provider::Claude, true, Vec::new(), Vec::new());
    let mut request = fake.request(None, Permission::PromptOnly);
    request.usage_guard = crate::usage_headroom::Guard::parse(Some(&json!(r#"{"session":80}"#)), None).unwrap();
    let result = result_during_cleanup(request, "account", false).await;
    assert_eq!(result["error"]["code"], "usage_probe_failed", "{result}");
    assert!(result.get("image_cleanup_error").is_none());
    assert!(!fake.observations().iter().any(|entry| entry["kind"] == "run"));
}

#[tokio::test]
async fn guarded_account_probe_preserves_diagnosis_during_delayed_cleanup() {
    for (status, expected) in [
        (
            json!({"loggedIn": false, "authMethod": "none"}),
            "auth_required",
        ),
        (
            json!({"loggedIn": true, "authMethod": "api_key"}),
            "subscription_required",
        ),
    ] {
        let fake = Fake::new(Provider::Claude, true, Vec::new(), Vec::new());
        let path = fake.root.path().join("scenario.json");
        let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        scenario["account"]["result"] = status;
        fs::write(path, scenario.to_string()).unwrap();
        let mut request = fake.request(None, Permission::PromptOnly);
        request.usage_guard =
            crate::usage_headroom::Guard::parse(Some(&json!(r#"{"session":80}"#)), None).unwrap();
        let result = result_during_cleanup(request, "account", false).await;
        assert_eq!(result["error"]["code"], expected, "{result}");
        assert!(!fake.observations().iter().any(|entry| entry["kind"] == "run"));
    }
}

#[tokio::test]
async fn image_run_reports_stalled_spawn_before_receiving_the_handle() {
    use crate::image_input::validator::TEST_VALIDATOR_ARGV;
    use crate::operation::TEST_IMAGE_ROUTE;
    let (fake, request) = image_fixture(false);
    let root = fake.root.path();
    let helper = validator_fixture(root, vec![json!({"touch":"helper-ready"}), json!({"sleep_ms":10000})]);
    let result = TEST_VALIDATOR_ARGV.scope(helper, TEST_IMAGE_ROUTE.scope((),
        result_during_cleanup(request, "image-validator", true))).await;
    assert_eq!(result["error"]["code"], "cancelled", "{result}");
    assert_eq!(result["image_cleanup_error"]["reason"], "process_unsettled");
}

#[cfg(windows)]
#[tokio::test]
async fn windows_refuses_combined_run_before_any_provider_launch() {
    let (fake, mut request) = image_fixture(false);
    request.usage_guard = crate::usage_headroom::Guard::parse(Some(&json!(r#"{"session":80}"#)), None).unwrap();
    let result = crate::operation::TEST_IMAGE_ROUTE.scope((), drive(request, vec![], |_, _| ready(()))).await;
    assert_eq!(result["error"]["code"], "unsupported_input");
    assert!(fake.observations().is_empty());
}
