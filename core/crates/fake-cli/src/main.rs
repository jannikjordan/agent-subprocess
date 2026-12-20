//! Scripted stand-in for the `codex` and `claude` CLIs.
//!
//! Usage: `fake-cli <scenario.json> [provider arguments...]`
//!
//! The scenario path is a fixed launcher argument, because the library passes
//! only an allowlisted environment to provider processes. A copy of the binary
//! placed for discovery cannot receive launcher arguments, so a sidecar file
//! named `<executable>.scenario.json` takes precedence when it exists, and
//! then every argument is a provider argument.
//!
//! The fake classifies each invocation from the provider arguments, answers
//! it from the scenario and appends what it observed to a JSON-lines file next
//! to the scenario. It records only the environment variables the scenario
//! names in `record_env`. The scenario format is
//! `protocol/schema/fake-cli-scenario.schema.json`.

use fake_cli::lineage::parent;
use fake_cli::scenario::{self, Observer};
use fake_cli::session;
use fake_cli::stdio::{self, Stream};
use fake_cli::steps::{
    ASSERTION_EXIT, GRANDCHILD_FLAG, StepResult, common_step, count, repeated, spawn_grandchild,
    status, write_bytes, write_json,
};
use serde_json::{Map, Value, json};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::Duration;

/// Synthetic help by the exact subcommand whose help is probed.
const HELP: [(&[&str], &str); 6] = [
    (
        &["exec"],
        include_str!("../../../../protocol/conformance/help/codex-exec.txt"),
    ),
    (
        &["exec", "resume"],
        include_str!("../../../../protocol/conformance/help/codex-exec-resume.txt"),
    ),
    (
        &["app-server"],
        include_str!("../../../../protocol/conformance/help/codex-app-server.txt"),
    ),
    (
        &[],
        include_str!("../../../../protocol/conformance/help/claude.txt"),
    ),
    (
        &["auth"],
        "Usage: claude auth [command]\n\nCommands:\n  login  Sign in\n  logout  Sign out\n  status  Print status\n",
    ),
    (
        &["auth", "status"],
        include_str!("../../../../protocol/conformance/help/claude-auth-status.txt"),
    ),
];
/// Exit code when the scenario has no answer for this invocation.
const UNCONFIGURED_EXIT: i32 = 3;
const USAGE: &str = "fake-cli <scenario.json> [provider arguments...]";

// Limits keep a mistaken scenario from exhausting memory. Each stays well
// above the deliberate overflow fixtures (1.2 MB records, 4 MiB+ answers).
/// Prompts are capped at 1 MiB by the library; this leaves room for a bug report.
const MAX_STDIN_BYTES: u64 = 2 * 1024 * 1024;
const MAX_MESSAGE_BYTES: u64 = 1024 * 1024;

type Outcome = Result<i32, String>;

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if args.first().map(String::as_str) == Some(GRANDCHILD_FLAG) {
        process::exit(grandchild(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("--package-paths-absent") {
        process::exit(package_paths_absent(&args[1..]));
    }
    let opened = match scenario::open(&args, USAGE) {
        Ok(opened) => opened,
        Err(message) => {
            eprintln!("fake-cli: {message}");
            process::exit(2);
        }
    };
    let (scenario, base, cli_args) = (opened.scenario, opened.base, opened.args);
    let kind = classify(&scenario, cli_args);
    let observer = Observer::new(opened.observations, kind);
    let context = Context {
        base,
        observer: Some(&observer),
    };
    let outcome = record_invocation(&context, &scenario, cli_args).and_then(|()| match kind {
        "version" => version(&scenario),
        "help" => help(&context, &scenario, cli_args),
        "account" if cli_args.first().map(String::as_str) == Some("app-server") => {
            codex_account(&context, &scenario, cli_args)
        }
        "login" | "logout" => claude_mutation(&context, &scenario, cli_args, kind),
        "account" => claude_account(&context, &scenario, cli_args),
        "usage" => claude_usage(&context, &scenario, cli_args),
        "agents" => claude_agents(&context, &scenario, cli_args),
        "session" => run_session(&context, &observer, &scenario, cli_args),
        _ => run(&context, &scenario, cli_args),
    });
    match outcome {
        Ok(code) => process::exit(code),
        Err(message) => {
            // Best effort: the failure may be that observations cannot be written.
            let _ = observer.record(json!({ "assertion_failed": message }));
            eprintln!("fake-cli: assertion failed: {message}");
            process::exit(ASSERTION_EXIT);
        }
    }
}

/// Observe paths from the same filesystem view as the trusted packaging check.
fn package_paths_absent(paths: &[String]) -> i32 {
    for path in paths {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                eprintln!("fake-cli: checking {path}: {error}");
                return 1;
            }
            Ok(_) => {
                eprintln!("fake-cli: {path} is visible");
                return 19;
            }
        }
    }
    0
}

/// Record what this invocation received, including who started it.
fn record_invocation(context: &Context, scenario: &Value, args: &[String]) -> Result<(), String> {
    let parent = parent();
    context.record(json!({
        "argv": args,
        "cwd": std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).ok(),
        "ppid": parent.as_ref().map(|parent| parent.pid),
        "parent_exe": parent
            .and_then(|parent| parent.executable)
            .map(|path| path.to_string_lossy().into_owned()),
        "env": declared_env(scenario),
    }))
}

/// Where relative scenario paths resolve, and where observations go.
struct Context<'a> {
    base: PathBuf,
    observer: Option<&'a Observer>,
}

impl Context<'_> {
    fn path(&self, value: &str) -> Result<PathBuf, String> {
        scenario::resolve(&self.base, value)
    }

    fn record(&self, entry: Value) -> Result<(), String> {
        self.observer
            .map_or(Ok(()), |observer| observer.record(entry))
    }
}

/// Values of the variables the scenario names, null when unset. A value that
/// is not Unicode keeps its exact bytes as `{"hex": ...}`. Nothing else from
/// the environment is written to disk.
fn declared_env(scenario: &Value) -> Map<String, Value> {
    scenario
        .get("record_env")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|name| {
            let value = std::env::var_os(name).map(|value| match value.into_string() {
                Ok(text) => Value::String(text),
                Err(native) => {
                    let bytes = native.as_encoded_bytes().iter();
                    json!({ "hex": bytes.map(|byte| format!("{byte:02x}")).collect::<String>() })
                }
            });
            (name.to_owned(), value.unwrap_or(Value::Null))
        })
        .collect()
}

/// Name the invocation the way the library issues it. A `session` section
/// takes the stream-json and App Server invocations its `select_argv`
/// accepts (all of them without one); the probes keep the rest.
fn classify(scenario: &Value, args: &[String]) -> &'static str {
    let strings: Vec<&str> = args.iter().map(String::as_str).collect();
    let app_server = strings.first() == Some(&"app-server");
    let stream_json = strings
        .windows(2)
        .any(|pair| pair == ["--input-format", "stream-json"]);
    let selected = || {
        section(scenario, "session")
            .is_some_and(|spec| check_argv(spec.get("select_argv"), args).is_ok())
    };
    if strings == ["--version"] {
        "version"
    } else if strings.last() == Some(&"--help") {
        "help"
    } else if (app_server || stream_json) && selected() {
        "session"
    } else if strings == ["auth", "login"] {
        "login"
    } else if strings == ["auth", "logout"] {
        "logout"
    } else if app_server || strings.ends_with(&["auth", "status", "--json"]) {
        "account"
    } else if stream_json {
        "usage"
    } else if strings.contains(&"agents") && strings.contains(&"--json") {
        "agents"
    } else {
        "run"
    }
}

fn version(scenario: &Value) -> Outcome {
    if scenario.pointer("/version/hang").is_some() {
        // Longer than any metadata deadline; cleanup ends the process.
        thread::sleep(Duration::from_secs(60));
    }
    match scenario.get("version").and_then(Value::as_str) {
        Some(text) => {
            write_bytes(&mut io::stdout(), format!("{text}\n").as_bytes(), None);
            Ok(0)
        }
        None => {
            eprintln!("fake-cli: no version configured");
            Ok(UNCONFIGURED_EXIT)
        }
    }
}

/// Print the probed subcommand's synthetic help, as the scenario's `help`
/// section changes it. An unknown subcommand fails like a real CLI.
fn help(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let spec = section(scenario, "help");
    if let Some(spec) = spec
        && let Some(code) = run_before(context, spec)?
    {
        return Ok(code);
    }
    if let Some(milliseconds) = spec.map_or(Ok(None), |spec| count(spec, "sleep_ms"))? {
        thread::sleep(Duration::from_millis(milliseconds));
    }
    let field = |name: &str| spec.and_then(|spec| spec.get(name));
    let mut scope: Vec<&str> = args[..args.len() - 1].iter().map(String::as_str).collect();
    if scope.len() > 1
        && let Some(before) = field("nested_before")
    {
        if let Some(code) = run_before(context, json!({"before": before}).as_object().unwrap())? {
            return Ok(code);
        }
    }
    if field("parent_for_nested") == Some(&Value::Bool(true)) && scope.len() > 1 {
        // Like a CLI that ignores an unknown word after a subcommand.
        scope.pop();
    }
    let Some((_, default)) = HELP.iter().find(|(known, _)| *known == scope) else {
        eprintln!("fake-cli: no help for {scope:?}");
        return Ok(UNCONFIGURED_EXIT);
    };
    let omitted: Vec<&str> = field("omit")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    // Only declaration lines are removed; descriptions stay as decoys.
    let declares = |line: &str, option: &str| {
        !line.contains("description") && line.split([' ', ',']).any(|word| word == option)
    };
    let mut text = match field("raw").and_then(Value::as_str) {
        Some(raw) => raw.to_owned(),
        None => default
            .lines()
            .filter(|line| !omitted.iter().any(|option| declares(line, option)))
            .map(|line| format!("{line}\n"))
            .collect(),
    };
    if let Some(padding) = field("padding").and_then(Value::as_object) {
        let chunk = padding
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or("\n");
        let count = count(padding, "repeat")?.unwrap_or(1);
        let count = usize::try_from(count).map_err(|_| "repeat is too large")?;
        text.push_str(&repeated(chunk, count)?);
    }
    write_bytes(&mut io::stdout(), text.as_bytes(), None);
    Ok(spec
        .map_or(Ok(None), |spec| status(spec, "exit_code"))?
        .unwrap_or(0))
}

fn section<'a>(scenario: &'a Value, name: &str) -> Option<&'a Map<String, Value>> {
    scenario.get(name).and_then(Value::as_object)
}

/// Answer the Codex App Server `account/read` probe and the optional rate limit read.
fn codex_account(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let Some(account) = section(scenario, "account") else {
        eprintln!("fake-cli: no account configured");
        return Ok(UNCONFIGURED_EXIT);
    };
    check_argv(account.get("expect_argv"), args)?;
    if let Some(code) = run_before(context, account)? {
        return Ok(code);
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout();

    let initialize = read_message(&mut input)?;
    expect_field(&initialize, "method", &json!("initialize"))?;
    write_json(
        &mut output,
        &json!({ "id": initialize["id"], "result": {} }),
    );
    let initialized = read_message(&mut input)?;
    expect_equal(
        "initialized notification",
        &initialized,
        &json!({ "method": "initialized" }),
    )?;
    let read = read_message(&mut input)?;
    expect_field(&read, "method", &json!("account/read"))?;
    expect_field(&read, "params", &json!({ "refreshToken": false }))?;
    answer_probe(
        &mut output,
        account,
        |result| json!({ "id": read["id"], "result": result }),
    );

    if let Some(request) = read_optional_message(&mut input)? {
        expect_field(&request, "method", &json!("account/rateLimits/read"))?;
        context.record(json!({ "usage_requested": true }))?;
        let response = match section(scenario, "usage").and_then(|usage| usage.get("result")) {
            Some(result) => json!({ "id": request["id"], "result": result }),
            None => json!({ "id": request["id"], "error": { "message": usage_error(scenario) } }),
        };
        write_json(&mut output, &response);
        expect_eof(&mut input)?;
    }
    context.record(json!({ "control_eof": true }))?;
    exit_code(account, 0)
}

/// Answer `claude auth status --json`.
///
/// `result_if_env_set` models the macOS keychain, which Claude Code keys by
/// `CLAUDE_CONFIG_DIR`: when the variable is set, the stored login is not found.
fn claude_account(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let Some(account) = section(scenario, "account") else {
        eprintln!("fake-cli: no account configured");
        return Ok(UNCONFIGURED_EXIT);
    };
    let mut account = account.clone();
    if let Some(result) = account.get("result_if_env_set").cloned()
        && std::env::var_os("CLAUDE_CONFIG_DIR").is_some()
    {
        account.insert("result".to_owned(), result);
    }
    let account = &account;
    check_argv(account.get("expect_argv"), args)?;
    if let Some(code) = run_before(context, account)? {
        return Ok(code);
    }
    let stdin = read_stdin(context)?;
    if !stdin.is_empty() {
        return Err("the account status probe received stdin".to_owned());
    }
    let mut output = io::stdout();
    answer_probe(&mut output, account, |result| {
        // Pretty output checks that the reader accepts a multi-line document.
        let mut result = result;
        if account.get("report_config_dir") == Some(&Value::Bool(true))
            && let Some(data) = result.as_object_mut()
        {
            data.entry("configDirectory")
                .or_insert_with(|| json!(std::env::var("CLAUDE_CONFIG_DIR").ok()));
        }
        Value::String(serde_json::to_string_pretty(&result).unwrap_or_default())
    });
    let signed_out = account
        .get("result")
        .and_then(|result| result.get("loggedIn"))
        == Some(&Value::Bool(false));
    exit_code(account, i32::from(signed_out))
}

fn claude_mutation(context: &Context, scenario: &Value, args: &[String], action: &str) -> Outcome {
    use std::io::IsTerminal;

    let spec = section(scenario, action).ok_or("no mutation configured")?;
    check_argv(spec.get("expect_argv"), args)?;
    if action == "login" {
        context.record(json!({"direct_stdio": [
            io::stdin().is_terminal(), io::stdout().is_terminal(), io::stderr().is_terminal()
        ]}))?;
    }
    if spec.get("require_null_stdio") == Some(&Value::Bool(true)) && !null_stdio() {
        return Err("mutation did not receive null standard handles".to_owned());
    }
    if spec.get("require_no_terminal") == Some(&Value::Bool(true)) && has_controlling_terminal() {
        return Err("mutation inherited a terminal".to_owned());
    }
    if let Some(code) = run_before(context, spec)? {
        return Ok(code);
    }
    if spec.get("create_config_dir") == Some(&Value::Bool(true)) {
        let config =
            std::env::var_os("CLAUDE_CONFIG_DIR").ok_or("missing configuration override")?;
        fs::create_dir(config).map_err(|error| error.to_string())?;
    }
    if let Some(account) = spec.get("next_account") {
        let path = scenario::sidecar().ok_or("next_account needs a scenario sidecar")?;
        let mut next = scenario.clone();
        next["account"] = account.clone();
        fs::write(path, next.to_string()).map_err(|error| error.to_string())?;
    }
    exit_code(spec, 0)
}

#[cfg(unix)]
fn has_controlling_terminal() -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .is_ok()
}

#[cfg(windows)]
fn has_controlling_terminal() -> bool {
    use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
    // SAFETY: the process list output has room for one process ID.
    unsafe { GetConsoleProcessList(&mut 0, 1) != 0 || !GetConsoleWindow().is_null() }
}

#[cfg(unix)]
fn null_stdio() -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(null) = fs::metadata("/dev/null") else {
        return false;
    };
    (0..3).all(|fd| {
        let mut data = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat initializes the output on success.
        unsafe {
            libc::fstat(fd, data.as_mut_ptr()) == 0
                && data.assume_init().st_rdev as u64 == null.rdev()
        }
    })
}

#[cfg(windows)]
fn null_stdio() -> bool {
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, GetFileType};
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
        .into_iter()
        .all(|kind| {
            // SAFETY: the standard handle is borrowed and the mode output is writable.
            unsafe {
                let handle = GetStdHandle(kind);
                GetFileType(handle) == FILE_TYPE_CHAR && GetConsoleMode(handle, &mut 0) == 0
            }
        })
}

/// Answer the Claude `initialize` and `get_usage` control requests.
fn claude_usage(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let usage = section(scenario, "usage");
    if let Some(usage) = usage {
        check_argv(usage.get("expect_argv"), args)?;
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout();
    let initialize = read_message(&mut input)?;
    expect_field(&initialize, "type", &json!("control_request"))?;
    expect_field(&initialize, "request", &json!({ "subtype": "initialize" }))?;
    write_json(
        &mut output,
        &json!({ "type": "control_response", "response": {
            "request_id": initialize["request_id"], "subtype": "success", "response": {},
        }}),
    );
    let request = read_message(&mut input)?;
    expect_field(&request, "type", &json!("control_request"))?;
    expect_field(
        &request,
        "request",
        &json!({ "subtype": "get_usage", "skip_behaviors": true }),
    )?;
    context.record(json!({ "usage_requested": true }))?;
    let response = match usage.and_then(|usage| usage.get("result")) {
        Some(result) => json!({
            "request_id": request["request_id"], "subtype": "success", "response": result,
        }),
        None => json!({
            "request_id": request["request_id"], "subtype": "error", "error": usage_error(scenario),
        }),
    };
    write_json(
        &mut output,
        &json!({ "type": "control_response", "response": response }),
    );
    expect_eof(&mut input)?;
    context.record(json!({ "control_eof": true }))?;
    usage.map_or(Ok(0), |usage| exit_code(usage, 0))
}

/// Answer `claude agents --json`, the advisory list of live Claude sessions.
fn claude_agents(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let Some(agents) = section(scenario, "agents") else {
        eprintln!("fake-cli: no agents configured");
        return Ok(UNCONFIGURED_EXIT);
    };
    check_argv(agents.get("expect_argv"), args)?;
    if let Some(code) = run_before(context, agents)? {
        return Ok(code);
    }
    answer_probe(&mut io::stdout(), agents, |result| result);
    exit_code(agents, 0)
}

/// Run the scripted interactive session of the `session` section.
fn run_session(
    context: &Context,
    observer: &Observer,
    scenario: &Value,
    args: &[String],
) -> Outcome {
    let spec = section(scenario, "session").ok_or("no session configured")?;
    check_argv(spec.get("expect_argv"), args)?;
    if let Some(code) = run_before(context, spec)? {
        return Ok(code);
    }
    session::run(&context.base, observer, spec)
}

/// Run the section's `before` steps. `Some(code)` ends the process.
fn run_before(context: &Context, section: &Map<String, Value>) -> Result<Option<i32>, String> {
    for step in section
        .get("before")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let step = step.as_object().ok_or("each step must be an object")?;
        if let Some(code) = run_step(context, step)? {
            return Ok(Some(code));
        }
    }
    Ok(None)
}

fn usage_error(scenario: &Value) -> String {
    section(scenario, "usage")
        .and_then(|usage| usage.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("usage unavailable")
        .to_owned()
}

/// Write `raw` verbatim, or the wrapped `result`, as one stdout line.
fn answer_probe(
    output: &mut impl Write,
    spec: &Map<String, Value>,
    wrap: impl FnOnce(Value) -> Value,
) {
    let line = match spec.get("raw").and_then(Value::as_str) {
        Some(raw) => raw.to_owned(),
        None => match wrap(spec.get("result").cloned().unwrap_or(Value::Null)) {
            Value::String(text) => text,
            message => message.to_string(),
        },
    };
    write_bytes(output, format!("{line}\n").as_bytes(), None);
}

fn exit_code(section: &Map<String, Value>, default: i32) -> Result<i32, String> {
    Ok(status(section, "exit_code")?.unwrap_or(default))
}

fn run(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let Some(run) = section(scenario, "run") else {
        eprintln!("fake-cli: no run configured");
        return Ok(UNCONFIGURED_EXIT);
    };
    check_argv(run.get("expect_argv"), args)?;
    if let Some(option) = run.get("record_file_arg").and_then(Value::as_str) {
        record_file_arg(context, option, args)?;
    }
    let steps = run
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    run_steps(context, &steps)
}

/// Record the path that follows `option` and the text of that file at launch,
/// so a runner can compare the content and check the file is gone after the
/// run. The path is made absolute against this process's working directory,
/// where the CLI would resolve it, so a runner elsewhere checks the same file.
/// Null values mean the option, or a readable UTF-8 file, was absent.
fn record_file_arg(context: &Context, option: &str, args: &[String]) -> Result<(), String> {
    let path = args
        .iter()
        .position(|arg| arg == option)
        .and_then(|index| args.get(index + 1))
        .map(|path| std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path)));
    let content = path.as_ref().and_then(|path| {
        let mut data = Vec::new();
        fs::File::open(path)
            .and_then(|file| file.take(MAX_STDIN_BYTES).read_to_end(&mut data))
            .ok()
            .and_then(|_| String::from_utf8(data).ok())
    });
    let path = path.map(|path| path.to_string_lossy().into_owned());
    context.record(json!({ "file_arg": { "option": option, "path": path, "content": content } }))
}

/// Run a grandchild started by a `spawn` step: `--fake-cli-grandchild <base> <steps>`.
fn grandchild(args: &[String]) -> i32 {
    let (Some(base), Some(steps)) = (args.first(), args.get(1)) else {
        return 2;
    };
    let Ok(Value::Array(steps)) = serde_json::from_str(steps) else {
        return 2;
    };
    let context = Context {
        base: PathBuf::from(base),
        observer: None,
    };
    run_steps(&context, &steps).unwrap_or(ASSERTION_EXIT)
}

fn run_steps(context: &Context, steps: &[Value]) -> Outcome {
    for step in steps {
        let step = step.as_object().ok_or("each step must be an object")?;
        if let Some(code) = run_step(context, step)? {
            return Ok(code);
        }
    }
    Ok(0)
}

/// Perform one step. `Some(code)` ends the process with that code.
fn run_step(context: &Context, step: &Map<String, Value>) -> StepResult {
    if let Some(outcome) = common_step(&context.base, step) {
        return outcome;
    }
    if let Some(expectation) = step.get("read_stdin") {
        let stdin = read_stdin(context)?;
        if let Some(expected) = expectation.get("expect").and_then(Value::as_str)
            && stdin != expected
        {
            return Err(format!("stdin was {stdin:?}, expected {expected:?}"));
        }
        if let Some(prefix) = expectation.get("expect_prefix").and_then(Value::as_str)
            && !stdin.starts_with(prefix)
        {
            return Err(format!("stdin does not start with {prefix:?}"));
        }
    } else if step.contains_key("expect_anthropic_profiles") {
        let root = std::env::var_os("ANTHROPIC_CONFIG_DIR").map(PathBuf::from);
        if std::env::args_os().any(|arg| arg == "--restricted") {
            let root = root.ok_or("missing Anthropic profile directory override")?;
            if !root.is_absolute()
                || fs::read_dir(root)
                    .map_err(|error| error.to_string())?
                    .next()
                    .is_some()
            {
                return Err(
                    "isolated Anthropic profile directory must be absolute and empty".into(),
                );
            }
        } else {
            let root = root
                .or_else(|| {
                    if cfg!(windows) {
                        std::env::var_os("APPDATA")
                            .map(|base| PathBuf::from(base).join("Anthropic"))
                    } else {
                        std::env::var_os("XDG_CONFIG_HOME")
                            .map(PathBuf::from)
                            .or_else(|| {
                                std::env::var_os("HOME")
                                    .map(|home| PathBuf::from(home).join(".config"))
                            })
                            .map(|base| base.join("anthropic"))
                    }
                })
                .ok_or("missing default Anthropic profile directory")?;
            if !root.join("active_config").is_file() || !root.join("configs/default.json").is_file()
            {
                return Err("expected synthetic Anthropic selectors".into());
            }
        }
    } else if step.contains_key("ignore_sigterm") {
        ignore_sigterm();
    } else if step.contains_key("close_stdio") {
        stdio::close(&[Stream::Stdin, Stream::Stdout, Stream::Stderr])
            .map_err(|error| format!("close_stdio: {error}"))?;
    } else if step.contains_key("change_terminal_mode") {
        change_terminal_mode()?;
    } else if step.contains_key("setsid") {
        start_session()?;
    } else if step.contains_key("exit_main_thread") {
        exit_main_thread()?;
    } else if step.contains_key("non_dumpable") {
        non_dumpable()?;
    } else if let Some(path) = step.get("hold_lock").and_then(Value::as_str) {
        hold_lock(&context.path(path)?)?;
    } else if let Some(descriptor) = count(step, "record_descriptor")? {
        context.record(json!({
            "descriptor": descriptor,
            "open": descriptor_open(descriptor),
        }))?;
    } else if let Some(path) = step.get("write_pid").and_then(Value::as_str) {
        fs::write(context.path(path)?, process::id().to_string())
            .map_err(|error| format!("write_pid {path}: {error}"))?;
    } else if step.contains_key("remove_executable") {
        // Only a copy laid out for discovery, never the shared fake binary.
        if scenario::sidecar().is_none() {
            return Err("remove_executable needs a sidecar copy".to_owned());
        }
        std::env::current_exe()
            .and_then(fs::remove_file)
            .map_err(|error| format!("remove_executable: {error}"))?;
    } else if let Some(spawn) = step.get("spawn") {
        let steps = spawn.get("steps").cloned().unwrap_or(json!([]));
        spawn_grandchild(&context.base, &steps)?;
    } else if let Some(output) = step.get("record_env_names") {
        let names = output["names"]
            .as_array()
            .ok_or("expected environment names")?;
        let present: Vec<_> = names
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| std::env::var_os(name).is_some())
            .collect();
        let path = output["file"]
            .as_str()
            .ok_or("expected environment output file")?;
        fs::write(context.path(path)?, json!(present).to_string())
            .map_err(|error| error.to_string())?;
    } else {
        return Err(format!("unknown step {}", Value::Object(step.clone())));
    }
    Ok(None)
}

#[cfg(unix)]
fn change_terminal_mode() -> Result<(), String> {
    // SAFETY: tcgetattr initializes the settings on success.
    unsafe {
        let mut settings = std::mem::MaybeUninit::uninit();
        if libc::tcgetattr(0, settings.as_mut_ptr()) == 0 {
            let mut settings = settings.assume_init();
            settings.c_lflag ^= libc::ECHO;
            if libc::tcsetattr(0, libc::TCSANOW, &settings) == 0 {
                return Ok(());
            }
        }
    }
    Err(io::Error::last_os_error().to_string())
}

#[cfg(windows)]
fn change_terminal_mode() -> Result<(), String> {
    use windows_sys::Win32::System::Console::{
        ENABLE_WINDOW_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };
    let mut mode = 0;
    // SAFETY: GetConsoleMode writes to a valid mode slot.
    unsafe {
        let input = GetStdHandle(STD_INPUT_HANDLE);
        if GetConsoleMode(input, &mut mode) != 0
            && SetConsoleMode(input, mode ^ ENABLE_WINDOW_INPUT) != 0
        {
            return Ok(());
        }
    }
    Err(io::Error::last_os_error().to_string())
}

/// True when this process has file descriptor `descriptor` open. POSIX only;
/// Windows reports false.
fn descriptor_open(descriptor: u64) -> bool {
    // Linux links /dev/fd to /proc/self/fd; macOS serves it from fdesc.
    cfg!(unix) && fs::symlink_metadata(format!("/dev/fd/{descriptor}")).is_ok()
}

fn read_stdin(context: &Context) -> Result<String, String> {
    let mut data = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_STDIN_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|error| format!("reading stdin failed: {error}"))?;
    if data.len() as u64 > MAX_STDIN_BYTES {
        return Err(format!("stdin exceeds {MAX_STDIN_BYTES} bytes"));
    }
    let text = String::from_utf8(data).map_err(|_| "stdin was not valid UTF-8".to_owned())?;
    context.record(json!({ "stdin": text }))?;
    Ok(text)
}

fn read_optional_message(input: &mut impl BufRead) -> Result<Option<Value>, String> {
    let mut line = String::new();
    let size = input
        .by_ref()
        .take(MAX_MESSAGE_BYTES + 1)
        .read_line(&mut line)
        .map_err(|error| format!("reading stdin failed: {error}"))?;
    if size == 0 {
        return Ok(None);
    }
    if size as u64 > MAX_MESSAGE_BYTES {
        return Err(format!("a stdin message exceeds {MAX_MESSAGE_BYTES} bytes"));
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(|error| format!("stdin line is not JSON: {error}"))
}

fn read_message(input: &mut impl BufRead) -> Result<Value, String> {
    read_optional_message(input)?
        .ok_or_else(|| "stdin closed before an expected message".to_owned())
}

fn expect_eof(input: &mut impl Read) -> Result<(), String> {
    let mut rest = Vec::new();
    input
        .by_ref()
        .take(MAX_MESSAGE_BYTES)
        .read_to_end(&mut rest)
        .map_err(|error| format!("reading stdin failed: {error}"))?;
    if rest.is_empty() {
        Ok(())
    } else {
        Err("stdin carried data after the last expected message".to_owned())
    }
}

fn expect_field(message: &Value, field: &str, expected: &Value) -> Result<(), String> {
    expect_equal(field, message.get(field).unwrap_or(&Value::Null), expected)
}

fn expect_equal(what: &str, actual: &Value, expected: &Value) -> Result<(), String> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!("{what} was {actual}, expected {expected}"))
    }
}

/// Check received arguments against an `expect_argv` object.
fn check_argv(spec: Option<&Value>, args: &[String]) -> Result<(), String> {
    let Some(spec) = spec else {
        return Ok(());
    };
    let strings = |key: &str| -> Vec<&str> {
        spec.get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if spec.get("equals").is_some() {
        let cwd = std::env::current_dir().map_err(|error| format!("current directory: {error}"))?;
        let cwd = cwd.to_string_lossy();
        // As a JSON string, quotes included, the way the core writes TOML keys.
        let cwd_json = Value::String(cwd.to_string()).to_string();
        let placeholders = [("{cwd_json}", cwd_json.as_str()), ("{cwd}", &cwd)];
        let expected: Vec<String> = strings("equals")
            .into_iter()
            .map(|item| expand(item, &placeholders))
            .collect();
        if args != expected {
            return Err(format!("argv {args:?} differs from the expected list"));
        }
    }
    if !args.starts_with(&strings("prefix")) {
        return Err(format!("argv {args:?} lacks the expected prefix"));
    }
    if !args.ends_with(&strings("suffix")) {
        return Err(format!("argv {args:?} lacks the expected suffix"));
    }
    for item in strings("contains") {
        if !args.contains(&item) {
            return Err(format!("argv lacks {item:?}"));
        }
    }
    for item in strings("absent") {
        if args.contains(&item) {
            return Err(format!("argv contains {item:?}"));
        }
    }
    for item in strings("absent_prefix") {
        if args.iter().any(|arg| arg.starts_with(item)) {
            return Err(format!("an argument starts with {item:?}"));
        }
    }
    for item in strings("contains_substring") {
        if !args.iter().any(|arg| arg.contains(item)) {
            return Err(format!("no argument contains {item:?}"));
        }
    }
    for item in strings("absent_substring") {
        if args.iter().any(|arg| arg.contains(item)) {
            return Err(format!("an argument contains {item:?}"));
        }
    }
    if let Some(options) = spec.get("options").and_then(Value::as_object) {
        for (flag, expected) in options {
            let actual = args
                .iter()
                .position(|arg| arg == flag)
                .and_then(|index| args.get(index + 1));
            if actual.copied() != expected.as_str() {
                return Err(format!("option {flag} was {actual:?}, expected {expected}"));
            }
        }
    }
    Ok(())
}

/// Replace each placeholder in one pass over `template`, so text a
/// replacement inserts is never scanned again.
fn expand(template: &str, placeholders: &[(&str, &str)]) -> String {
    let mut output = String::new();
    let mut rest = template;
    while !rest.is_empty() {
        match placeholders.iter().find(|(name, _)| rest.starts_with(name)) {
            Some((name, value)) => {
                output.push_str(value);
                rest = &rest[name.len()..];
            }
            None => {
                let next = rest.chars().next().unwrap_or_default();
                output.push(next);
                rest = &rest[next.len_utf8()..];
            }
        }
    }
    output
}

fn hold_lock(path: &Path) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| format!("open lock {}: {error}", path.display()))?;
    file.lock()
        .map_err(|error| format!("lock {}: {error}", path.display()))?;
    // The lock must last as long as this process, so its handle is never closed.
    std::mem::forget(file);
    Ok(())
}

#[cfg(unix)]
fn ignore_sigterm() {
    // Declared here to avoid a libc dependency. SIGTERM is 15 on Linux and macOS.
    unsafe extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIGTERM: i32 = 15;
    const SIG_IGN: usize = 1;
    // SAFETY: installs the predefined ignore disposition; no Rust handler runs.
    unsafe {
        signal(SIGTERM, SIG_IGN);
    }
}

/// Start a new session, which also leaves the provider's process group.
#[cfg(unix)]
fn start_session() -> Result<(), String> {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    // SAFETY: setsid only changes this process's session and group.
    if unsafe { setsid() } < 0 {
        return Err(format!("setsid: {}", io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(unix))]
fn start_session() -> Result<(), String> {
    Err("setsid is POSIX only".to_owned())
}

/// End only the main thread while another thread keeps the process alive,
/// so the process shows as a zombie leader with a live thread. Linux only.
///
/// The raw `exit` system call ends the calling thread without unwinding,
/// so no Rust frame is skipped; the process's descriptors and locks stay.
#[cfg(target_os = "linux")]
fn exit_main_thread() -> Result<(), String> {
    unsafe extern "C" {
        fn syscall(number: i64, ...) -> i64;
    }
    #[cfg(target_arch = "x86_64")]
    const SYS_EXIT: i64 = 60;
    #[cfg(target_arch = "aarch64")]
    const SYS_EXIT: i64 = 93;
    thread::spawn(|| {
        loop {
            thread::sleep(Duration::from_secs(3600));
        }
    });
    // SAFETY: ends this thread only; nothing on its stack is used again.
    unsafe {
        syscall(SYS_EXIT, 0i64);
    }
    Err("the main thread did not exit".to_owned())
}

#[cfg(not(target_os = "linux"))]
fn exit_main_thread() -> Result<(), String> {
    Err("exit_main_thread is Linux only".to_owned())
}

/// Make this process non-dumpable, which hides it under `hidepid` and
/// denies its `/proc` files to its own user.
#[cfg(target_os = "linux")]
fn non_dumpable() -> Result<(), String> {
    unsafe extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }
    const PR_SET_DUMPABLE: i32 = 4;
    // SAFETY: prctl with an integer flag changes only this process.
    if unsafe { prctl(PR_SET_DUMPABLE, 0u64, 0u64, 0u64, 0u64) } == 0 {
        Ok(())
    } else {
        Err(format!("prctl failed: {}", io::Error::last_os_error()))
    }
}

#[cfg(not(target_os = "linux"))]
fn non_dumpable() -> Result<(), String> {
    Err("non_dumpable is Linux only".to_owned())
}

#[cfg(not(unix))]
fn ignore_sigterm() {
    // Windows ends job members without a signal, so there is nothing to ignore.
}
