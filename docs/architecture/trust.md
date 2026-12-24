# Trust boundary

The security acceptance criteria for the core.

## Trust boundary

These checks from the Python package are acceptance criteria for the core,
each with conformance cases:

- The SDK starts the core from its own installed package by absolute path,
  never through `PATH`. A caller can set an explicit absolute core path in
  deployment configuration for development builds.
- Arguments go to the core as a list, never through a shell. Prompt text
  travels in the `run` message, never on a command line.
- `Prompt.from_file` stays in the SDK: a regular file, a read of at most
  1 MiB plus one byte that rejects any overflow, strict UTF-8, using the application's own access. The core
  never opens prompt files.
- Discovery reads a trusted environment (PATH, HOME, platform install
  roots) that is kept separate from the sanitized environment given to
  every probe and run. Discovery fixtures cover the search order.
- The CLI's help must declare every option about to be passed, and the
  subscription sign-in is checked, before the prompt is sent.
- `workspace_read` stays limited to macOS. Linux and Windows refuse it
  ("Workspace reads require macOS."). The Codex project-config refusal and
  the Claude capability checks on init carry over unchanged.
- Prompts, provider output and tool output are data. Raw provider records
  and stderr stay out of protocol errors and default logs.
- The project never signs its binaries with an Apple or Microsoft
  identity. The only signature is the ad hoc one the Rust linker adds on
  macOS arm64, which the OS requires to launch native code.
- Gatekeeper can block a
  quarantined download and Windows Smart App Control can block unsigned
  executables. The install guide documents both and how to check for them.
