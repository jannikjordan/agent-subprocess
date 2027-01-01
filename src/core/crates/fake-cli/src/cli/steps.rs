//! Running the scripted steps of `fake-cli`, also in a grandchild.

use super::input::{read_line, read_stdin};
use super::system::{
    change_terminal_mode, descriptor_open, exit_main_thread, hold_lock, ignore_sigterm,
    non_dumpable, start_session,
};
use super::{Context, Outcome};
use fake_cli::scenario;
use fake_cli::stdio::{self, Stream};
use fake_cli::steps::{ASSERTION_EXIT, StepResult, common_step, count, spawn_grandchild};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::PathBuf;

/// Run the section's `before` steps. `Some(code)` ends the process.
pub(crate) fn run_before(
    context: &Context,
    section: &Map<String, Value>,
) -> Result<Option<i32>, String> {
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

/// Run a grandchild started by a `spawn` step: `--fake-cli-grandchild <base> <steps>`.
pub(crate) fn grandchild(args: &[String]) -> i32 {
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

pub(crate) fn run_steps(context: &Context, steps: &[Value]) -> Outcome {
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
    } else if let Some(expectation) = step.get("read_line") {
        let line = read_line(context)?;
        if let Some(expected) = expectation.get("expect").and_then(Value::as_str)
            && line != expected
        {
            return Err("stdin carried another line".to_owned());
        }
    } else if step.contains_key("expect_anthropic_profiles") {
        check_anthropic_profiles()?;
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
    } else if step.contains_key("remove_executable") {
        // Only a copy laid out for discovery, never the shared fake binary.
        if scenario::sidecar().is_none() {
            return Err("remove_executable needs a sidecar copy".to_owned());
        }
        std::env::current_exe()
            .and_then(fs::remove_file)
            .map_err(|error| format!("remove_executable: {error}"))?;
    } else if let Some(command) = step.get("run_program") {
        run_program(command)?;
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

/// Run a program that `PATH` resolves, as an installer does. It has to succeed.
fn run_program(command: &Value) -> Result<(), String> {
    let words: Vec<_> = command.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let (program, arguments) = words.split_first().ok_or("run_program needs a program")?;
    let status = std::process::Command::new(program)
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|error| format!("run {program}: {error}"))?;
    status.success().then_some(()).ok_or_else(|| format!("{program} failed"))
}

/// The Claude profile directory a run must see: an empty override under
/// `--restricted`, the synthetic selectors in the default place otherwise.
fn check_anthropic_profiles() -> Result<(), String> {
    let root = std::env::var_os("ANTHROPIC_CONFIG_DIR").map(PathBuf::from);
    if std::env::args_os().any(|arg| arg == "--restricted") {
        let root = root.ok_or("missing Anthropic profile directory override")?;
        if !root.is_absolute()
            || fs::read_dir(root)
                .map_err(|error| error.to_string())?
                .next()
                .is_some()
        {
            return Err("isolated Anthropic profile directory must be absolute and empty".into());
        }
    } else {
        let root = root
            .or_else(|| {
                if cfg!(windows) {
                    std::env::var_os("APPDATA").map(|base| PathBuf::from(base).join("Anthropic"))
                } else {
                    std::env::var_os("XDG_CONFIG_HOME")
                        .map(PathBuf::from)
                        .or_else(|| {
                            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
                        })
                        .map(|base| base.join("anthropic"))
                }
            })
            .ok_or("missing default Anthropic profile directory")?;
        if !root.join("active_config").is_file() || !root.join("configs/default.json").is_file() {
            return Err("expected synthetic Anthropic selectors".into());
        }
    }
    Ok(())
}
