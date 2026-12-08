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

use serde_json::{Map, Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Exit code for a failed scenario assertion. Observations name the cause.
const ASSERTION_EXIT: i32 = 99;
/// Synthetic help by the exact subcommand whose help is probed.
const HELP: [(&[&str], &str); 4] = [
    (
        &["exec"],
        include_str!("../../../../protocol/conformance/help/codex-exec.txt"),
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
        &["auth", "status"],
        include_str!("../../../../protocol/conformance/help/claude-auth-status.txt"),
    ),
];
/// Exit code when the scenario has no answer for this invocation.
const UNCONFIGURED_EXIT: i32 = 3;
const GRANDCHILD_FLAG: &str = "--fake-cli-grandchild";
const DEFAULT_OBSERVATIONS: &str = "observations.jsonl";
const DEFAULT_WAIT_MS: u64 = 10_000;
const SIDECAR_SUFFIX: &str = ".scenario.json";

// Limits keep a mistaken scenario from exhausting memory. Each stays well
// above the deliberate overflow fixtures (1.2 MB records, 4 MiB+ answers).
const MAX_SCENARIO_BYTES: u64 = 4 * 1024 * 1024;
/// Prompts are capped at 1 MiB by the library; this leaves room for a bug report.
const MAX_STDIN_BYTES: u64 = 2 * 1024 * 1024;
const MAX_MESSAGE_BYTES: u64 = 1024 * 1024;
/// Largest single generated string or raw write.
const MAX_GENERATED_BYTES: usize = 16 * 1024 * 1024;
/// Total text one `emit` payload may expand to.
const MAX_EXPANSION_BYTES: usize = 64 * 1024 * 1024;
const MAX_REPEAT: u64 = 100_000;

type Outcome = Result<i32, String>;

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if args.first().map(String::as_str) == Some(GRANDCHILD_FLAG) {
        process::exit(grandchild(&args[1..]));
    }
    let (scenario_path, cli_args) = match sidecar() {
        Some(path) => (path, &args[..]),
        None => match args.first() {
            Some(path) => (absolute(Path::new(path)), &args[1..]),
            None => {
                eprintln!("fake-cli: usage: fake-cli <scenario.json> [provider arguments...]");
                process::exit(2);
            }
        },
    };
    let scenario = match load_scenario(&scenario_path) {
        Ok(scenario) => scenario,
        Err(message) => {
            eprintln!("fake-cli: {message}");
            process::exit(2);
        }
    };
    let base = scenario_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let kind = classify(cli_args);
    let observe = scenario
        .get("observe")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_OBSERVATIONS);
    let observer = Observer {
        path: base.join(observe),
        kind,
    };
    observer.record(json!({
        "argv": cli_args,
        "cwd": std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).ok(),
        "ppid": parent_pid(),
        "env": declared_env(&scenario),
    }));
    let context = Context {
        base,
        observer: Some(&observer),
    };
    let outcome = match kind {
        "version" => version(&scenario),
        "help" => help(&scenario, cli_args),
        "account" if cli_args.first().map(String::as_str) == Some("app-server") => {
            codex_account(&context, &scenario, cli_args)
        }
        "account" => claude_account(&context, &scenario, cli_args),
        "usage" => claude_usage(&context, &scenario, cli_args),
        _ => run(&context, &scenario, cli_args),
    };
    match outcome {
        Ok(code) => process::exit(code),
        Err(message) => {
            observer.record(json!({ "assertion_failed": message }));
            eprintln!("fake-cli: assertion failed: {message}");
            process::exit(ASSERTION_EXIT);
        }
    }
}

/// Where relative scenario paths resolve, and where observations go.
struct Context<'a> {
    base: PathBuf,
    observer: Option<&'a Observer>,
}

impl Context<'_> {
    fn path(&self, value: &str) -> PathBuf {
        self.base.join(value)
    }

    fn record(&self, entry: Value) {
        if let Some(observer) = self.observer {
            observer.record(entry);
        }
    }
}

/// Appends one JSON object per line, tagged with the invocation kind and PID.
struct Observer {
    path: PathBuf,
    kind: &'static str,
}

impl Observer {
    fn record(&self, entry: Value) {
        let mut entry = match entry {
            Value::Object(map) => map,
            other => Map::from_iter([("value".to_owned(), other)]),
        };
        entry.insert("kind".to_owned(), json!(self.kind));
        entry.insert("pid".to_owned(), json!(process::id()));
        let mut line = Value::Object(entry).to_string();
        line.push('\n');
        // One write per line keeps entries whole when processes append concurrently.
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The sidecar scenario of this executable, when one exists.
fn sidecar() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let mut name = executable.file_name()?.to_os_string();
    name.push(SIDECAR_SUFFIX);
    let path = executable.with_file_name(name);
    path.is_file().then_some(path)
}

/// Values of the variables the scenario names, null when unset. Nothing else
/// from the environment is written to disk.
fn declared_env(scenario: &Value) -> Map<String, Value> {
    scenario
        .get("record_env")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|name| {
            let value = std::env::var_os(name)
                .map(|value| Value::String(value.to_string_lossy().into_owned()));
            (name.to_owned(), value.unwrap_or(Value::Null))
        })
        .collect()
}

fn load_scenario(path: &Path) -> Result<Value, String> {
    let file = File::open(path).map_err(|error| format!("cannot read scenario: {error}"))?;
    let mut text = String::new();
    file.take(MAX_SCENARIO_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("cannot read scenario: {error}"))?;
    if text.len() as u64 > MAX_SCENARIO_BYTES {
        return Err(format!("the scenario exceeds {MAX_SCENARIO_BYTES} bytes"));
    }
    let value: Value =
        serde_json::from_str(&text).map_err(|error| format!("invalid scenario JSON: {error}"))?;
    if !value.is_object() {
        return Err("the scenario must be a JSON object".to_owned());
    }
    Ok(value)
}

/// Name the invocation the way the library issues it.
fn classify(args: &[String]) -> &'static str {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args == ["--version"] {
        "version"
    } else if args.last() == Some(&"--help") {
        "help"
    } else if args.first() == Some(&"app-server") || args.ends_with(&["auth", "status", "--json"]) {
        "account"
    } else if args
        .windows(2)
        .any(|pair| pair == ["--input-format", "stream-json"])
    {
        "usage"
    } else {
        "run"
    }
}

#[cfg(unix)]
fn parent_pid() -> Value {
    json!(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
fn parent_pid() -> Value {
    Value::Null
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
fn help(scenario: &Value, args: &[String]) -> Outcome {
    let scope: Vec<&str> = args[..args.len() - 1].iter().map(String::as_str).collect();
    let Some((_, default)) = HELP.iter().find(|(known, _)| *known == scope) else {
        eprintln!("fake-cli: no help for {scope:?}");
        return Ok(UNCONFIGURED_EXIT);
    };
    let spec = section(scenario, "help");
    let field = |name: &str| spec.and_then(|spec| spec.get(name));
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
        let count = padding.get("repeat").and_then(Value::as_u64).unwrap_or(1);
        let count = usize::try_from(count).map_err(|_| "repeat is too large")?;
        text.push_str(&repeated(chunk, count)?);
    }
    write_bytes(&mut io::stdout(), text.as_bytes(), None);
    Ok(field("exit_code")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())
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
    answer_account(
        &mut output,
        account,
        |result| json!({ "id": read["id"], "result": result }),
    );

    if let Some(request) = read_optional_message(&mut input)? {
        expect_field(&request, "method", &json!("account/rateLimits/read"))?;
        context.record(json!({ "usage_requested": true }));
        let response = match section(scenario, "usage").and_then(|usage| usage.get("result")) {
            Some(result) => json!({ "id": request["id"], "result": result }),
            None => json!({ "id": request["id"], "error": { "message": usage_error(scenario) } }),
        };
        write_json(&mut output, &response);
        expect_eof(&mut input)?;
    }
    context.record(json!({ "control_eof": true }));
    Ok(exit_code(account, 0))
}

/// Answer `claude auth status --json`.
fn claude_account(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let Some(account) = section(scenario, "account") else {
        eprintln!("fake-cli: no account configured");
        return Ok(UNCONFIGURED_EXIT);
    };
    check_argv(account.get("expect_argv"), args)?;
    if let Some(code) = run_before(context, account)? {
        return Ok(code);
    }
    let stdin = read_stdin(context)?;
    if !stdin.is_empty() {
        return Err("the account status probe received stdin".to_owned());
    }
    let mut output = io::stdout();
    answer_account(&mut output, account, |result| {
        // Pretty output checks that the reader accepts a multi-line document.
        Value::String(serde_json::to_string_pretty(&result).unwrap_or_default())
    });
    let signed_out = account
        .get("result")
        .and_then(|result| result.get("loggedIn"))
        == Some(&Value::Bool(false));
    Ok(exit_code(account, i32::from(signed_out)))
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
    context.record(json!({ "usage_requested": true }));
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
    context.record(json!({ "control_eof": true }));
    Ok(usage.map_or(0, |usage| exit_code(usage, 0)))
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
fn answer_account(
    output: &mut impl Write,
    account: &Map<String, Value>,
    wrap: impl FnOnce(Value) -> Value,
) {
    let line = match account.get("raw").and_then(Value::as_str) {
        Some(raw) => raw.to_owned(),
        None => match wrap(account.get("result").cloned().unwrap_or(Value::Null)) {
            Value::String(text) => text,
            message => message.to_string(),
        },
    };
    write_bytes(output, format!("{line}\n").as_bytes(), None);
}

fn exit_code(section: &Map<String, Value>, default: i32) -> i32 {
    section
        .get("exit_code")
        .and_then(Value::as_i64)
        .map_or(default, |code| code as i32)
}

fn run(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let Some(run) = section(scenario, "run") else {
        eprintln!("fake-cli: no run configured");
        return Ok(UNCONFIGURED_EXIT);
    };
    check_argv(run.get("expect_argv"), args)?;
    let steps = run
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    run_steps(context, &steps)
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
fn run_step(context: &Context, step: &Map<String, Value>) -> Result<Option<i32>, String> {
    let repeat = step.get("repeat").and_then(Value::as_u64).unwrap_or(1);
    if step.contains_key("emit") && repeat > MAX_REPEAT {
        return Err(format!("repeat {repeat} exceeds {MAX_REPEAT} lines"));
    }
    let repeat = usize::try_from(repeat).map_err(|_| "repeat is too large")?;
    let chunk = step
        .get("chunk_bytes")
        .and_then(Value::as_u64)
        .map(|size| size.max(1) as usize);
    if let Some(value) = step.get("emit") {
        let mut budget = MAX_EXPANSION_BYTES;
        let mut line = expand(value, &mut budget)?.to_string();
        line.push('\n');
        let mut output = io::stdout();
        for _ in 0..repeat {
            if !write_bytes(&mut output, line.as_bytes(), chunk) {
                break;
            }
        }
    } else if let Some(text) = step.get("stdout").and_then(Value::as_str) {
        write_bytes(&mut io::stdout(), repeated(text, repeat)?.as_bytes(), chunk);
    } else if let Some(text) = step.get("stderr").and_then(Value::as_str) {
        write_bytes(&mut io::stderr(), repeated(text, repeat)?.as_bytes(), chunk);
    } else if let Some(expectation) = step.get("read_stdin") {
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
    } else if let Some(millis) = step.get("sleep_ms").and_then(Value::as_u64) {
        thread::sleep(Duration::from_millis(millis));
    } else if step.contains_key("ignore_sigterm") {
        ignore_sigterm();
    } else if step.contains_key("close_stdio") {
        close_stdio();
    } else if step.contains_key("setsid") {
        start_session()?;
    } else if step.contains_key("exit_main_thread") {
        exit_main_thread()?;
    } else if step.contains_key("non_dumpable") {
        non_dumpable()?;
    } else if let Some(path) = step.get("hold_lock").and_then(Value::as_str) {
        hold_lock(&context.path(path))?;
    } else if let Some(descriptor) = step.get("record_descriptor").and_then(Value::as_u64) {
        context.record(json!({
            "descriptor": descriptor,
            "open": descriptor_open(descriptor),
        }));
    } else if let Some(path) = step.get("write_pid").and_then(Value::as_str) {
        fs::write(context.path(path), process::id().to_string())
            .map_err(|error| format!("write_pid {path}: {error}"))?;
    } else if let Some(path) = step.get("touch").and_then(Value::as_str) {
        File::create(context.path(path)).map_err(|error| format!("touch {path}: {error}"))?;
    } else if step.contains_key("remove_executable") {
        // Only a copy laid out for discovery, never the shared fake binary.
        if sidecar().is_none() {
            return Err("remove_executable needs a sidecar copy".to_owned());
        }
        std::env::current_exe()
            .and_then(fs::remove_file)
            .map_err(|error| format!("remove_executable: {error}"))?;
    } else if let Some(path) = step.get("wait_for_file").and_then(Value::as_str) {
        let limit = step
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_WAIT_MS);
        wait_for_file(&context.path(path), Duration::from_millis(limit))?;
    } else if let Some(spawn) = step.get("spawn") {
        let steps = spawn.get("steps").cloned().unwrap_or(json!([]));
        spawn_grandchild(&context.base, &steps)?;
    } else if let Some(code) = step.get("exit").and_then(Value::as_i64) {
        return Ok(Some(code as i32));
    } else {
        return Err(format!("unknown step {}", Value::Object(step.clone())));
    }
    Ok(None)
}

/// True when this process has file descriptor `descriptor` open. POSIX only;
/// Windows reports false.
fn descriptor_open(descriptor: u64) -> bool {
    // Linux links /dev/fd to /proc/self/fd; macOS serves it from fdesc.
    cfg!(unix) && fs::symlink_metadata(format!("/dev/fd/{descriptor}")).is_ok()
}

/// Repeat text after checking the result size, so nothing large is allocated first.
fn repeated(text: &str, count: usize) -> Result<String, String> {
    match text.len().checked_mul(count) {
        Some(size) if size <= MAX_GENERATED_BYTES => Ok(text.repeat(count)),
        _ => Err(format!(
            "generated text would exceed {MAX_GENERATED_BYTES} bytes"
        )),
    }
}

/// Replace `{"$repeat": text, "count": n}` objects with the repeated text,
/// charging each expansion against `budget`.
fn expand(value: &Value, budget: &mut usize) -> Result<Value, String> {
    Ok(match value {
        Value::Object(map) => {
            if map.len() == 2
                && let (Some(text), Some(count)) = (
                    map.get("$repeat").and_then(Value::as_str),
                    map.get("count").and_then(Value::as_u64),
                )
            {
                let count = usize::try_from(count).map_err(|_| "count is too large")?;
                let size = text.len().saturating_mul(count);
                if size > *budget {
                    return Err(format!(
                        "expansion would exceed {MAX_EXPANSION_BYTES} bytes"
                    ));
                }
                *budget -= size;
                return repeated(text, count).map(Value::String);
            }
            Value::Object(
                map.iter()
                    .map(|(key, item)| Ok((key.clone(), expand(item, budget)?)))
                    .collect::<Result<_, String>>()?,
            )
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| expand(item, budget))
                .collect::<Result<_, _>>()?,
        ),
        other => other.clone(),
    })
}

/// Write and flush, optionally in chunks. Returns false once the reader is gone.
fn write_bytes(output: &mut impl Write, data: &[u8], chunk: Option<usize>) -> bool {
    let size = chunk.unwrap_or(data.len().max(1));
    for part in data.chunks(size) {
        if output
            .write_all(part)
            .and_then(|()| output.flush())
            .is_err()
        {
            return false;
        }
    }
    true
}

fn write_json(output: &mut impl Write, value: &Value) {
    write_bytes(output, format!("{value}\n").as_bytes(), None);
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
    context.record(json!({ "stdin": text }));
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
    if spec.get("equals").is_some() && args != strings("equals") {
        return Err(format!("argv {args:?} differs from the expected list"));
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

fn wait_for_file(path: &Path, limit: Duration) -> Result<(), String> {
    let started = Instant::now();
    while !path.exists() {
        if started.elapsed() > limit {
            return Err(format!("{} did not appear", path.display()));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Start a copy of this binary that shares stdout and stderr, as a CLI's helper would.
fn spawn_grandchild(base: &Path, steps: &Value) -> Result<(), String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("locate fake-cli: {error}"))?;
    Command::new(executable)
        .arg(GRANDCHILD_FLAG)
        .arg(base)
        .arg(steps.to_string())
        .stdin(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|error| format!("spawn grandchild: {error}"))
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

#[cfg(unix)]
fn close_stdio() {
    use std::os::fd::{FromRawFd, OwnedFd};
    for fd in 0..3 {
        // SAFETY: the standard descriptors are open and nothing else owns them.
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
    }
}

#[cfg(windows)]
fn close_stdio() {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    let handles = [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ];
    for handle in handles {
        if !handle.is_null() {
            // SAFETY: the standard handles are open and nothing else closes them.
            drop(unsafe { OwnedHandle::from_raw_handle(handle) });
        }
    }
}
