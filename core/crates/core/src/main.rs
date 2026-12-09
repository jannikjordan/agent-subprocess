//! Entry point of the `agent-subprocess-core` executable.

/// Exit status when the core is started with arguments it does not take.
const ARGUMENTS_EXIT: i32 = 2;

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if !arguments.is_empty() {
        std::process::exit(command_line(&arguments));
    }
    agent_subprocess_core::main_entry()
}

/// Serve a command line. The SDKs start the core without arguments, so a
/// release build refuses any before it says hello, reads stdin or starts a
/// provider; only a debug build knows the discovery probe.
#[cfg_attr(not(debug_assertions), allow(unused_variables))]
fn command_line(arguments: &[String]) -> i32 {
    #[cfg(debug_assertions)]
    if let [flag, provider] = arguments
        && flag == "--test-discover"
        && let Some(provider) = agent_subprocess_core::providers::Provider::parse(provider)
        && let Some(platform) = agent_subprocess_core::platform::current()
    {
        println!(
            "{}",
            agent_subprocess_core::discovery::probe(provider, platform)
        );
        return 0;
    }
    eprintln!("agent-subprocess-core takes no arguments; the SDK starts it.");
    ARGUMENTS_EXIT
}
