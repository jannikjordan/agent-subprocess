//! Entry point of the `agent-subprocess-core` executable.

use std::ffi::OsString;

#[global_allocator]
static ALLOCATOR: agent_subprocess_core::DecoderAllocator = agent_subprocess_core::DecoderAllocator;

/// Exit status when the core is started with an unknown argument.
const ARGUMENTS_EXIT: i32 = 2;

fn main() {
    // `args_os`: an argument that is not Unicode must reach the gate, not panic.
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    if matches!(arguments.as_slice(), [flag] if flag == agent_subprocess_core::VALIDATOR_FLAG) {
        std::process::exit(agent_subprocess_core::validator_entry());
    }
    if matches!(arguments.as_slice(), [flag] if flag == agent_subprocess_core::TEMPLATE_VALIDATOR_FLAG) {
        std::process::exit(agent_subprocess_core::template_validator_entry());
    }
    if matches!(arguments.as_slice(), [flag] if flag == agent_subprocess_core::OUTPUT_VALIDATOR_FLAG) {
        std::process::exit(agent_subprocess_core::output_validator_entry());
    }
    if !arguments.is_empty() {
        std::process::exit(command_line(&arguments));
    }
    agent_subprocess_core::main_entry()
}

/// Refuse unknown arguments before sending hello or starting a provider.
/// The internal image validator is dispatched separately. Discovery and
/// close diagnostics are debug harness modes.
#[cfg_attr(not(debug_assertions), allow(unused_variables))]
fn command_line(arguments: &[OsString]) -> i32 {
    #[cfg(all(debug_assertions, unix))]
    if let [flag] = arguments {
        match flag.to_str() {
            Some("--observe-codex-close=native") => agent_subprocess_core::observe_codex_close(false),
            Some("--observe-codex-close=wrapped") => agent_subprocess_core::observe_codex_close(true),
            _ => {}
        }
    }
    #[cfg(debug_assertions)]
    if let [flag, provider] = arguments
        && flag == "--test-discover"
        && let Some(provider) = provider
            .to_str()
            .and_then(agent_subprocess_core::providers::Provider::parse)
        && let Some(platform) = agent_subprocess_core::platform::current()
    {
        println!(
            "{}",
            agent_subprocess_core::discovery::probe(provider, platform)
        );
        return 0;
    }
    eprintln!("{REFUSAL}");
    ARGUMENTS_EXIT
}

/// The one line a refused command line gets on stderr.
const REFUSAL: &str = "agent-subprocess-core takes no arguments; the SDK starts it.";
