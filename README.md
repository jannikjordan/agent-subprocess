<p align="center">
  <img src="assets/readme/agent-subprocess.png" width="900" alt="Ink-and-paper illustration of a terminal receiving a prompt and returning output.">
</p>

# Agent Subprocess

[Quick start](#quick-start) · [Example project](examples/python/analysis_job/README.md) ·
[Docs](docs/README.md) · [Changelog](CHANGELOG.md) ·
[MIT license](LICENSE)

A Rust core that runs the Claude Code and Codex CLIs you already have
installed and signed in, without API keys, with SDKs on top: Python today,
C# and Node.js planned.
Your app sends requests through an SDK; the core starts the CLI with the
requested permissions.

## Why

- Use one API for Claude Code and Codex, with provider and model per request.
- Consume typed events and handle stable error codes.
- Get JSON output validated against your schema, and structured task reports
  from Codex, on the [verified routes](docs/providers.md#feature-support).
- Continue a saved session in the CLI's own terminal UI and back.
- Check installation, CLI compatibility and sign-in before sending a prompt.

Version 0.7.0 adds [configured one-turn runs](docs/configured-runs.md) using
`permissions="user_cli"` and the user's own CLI setup. Ordinary runs, native
answer deltas and `auto_deny` work for both providers on macOS, Linux and Windows.
`auto_approve` remains disabled for [Codex (#173)](https://github.com/jannikjordan/agent-subprocess/issues/173)
and [Claude (#174)](https://github.com/jannikjordan/agent-subprocess/issues/174).
Configured Codex requires an [already trusted workspace (#175)](https://github.com/jannikjordan/agent-subprocess/issues/175).
The application must acknowledge workspace trust; this profile adds no isolation.

## Run a prompt with Python

```python
import asyncio
from pathlib import Path

from agent_subprocess import Client, Prompt, RunRequest

request = RunRequest(
    provider="codex",
    cwd=Path.cwd(),
    prompt=Prompt.text("Explain in one sentence what a job queue does."),
    deadline_seconds=60,
)
result = asyncio.run(Client().run(request))
if result.error:
    raise SystemExit(f"{result.error.code}: {result.error.message}")
print(result.text)
```

Example answer (wording varies):

```text
A job queue holds tasks until a worker is ready to process them.
```

## At a glance

The Rust core is bundled with each Python platform wheel. The Python SDK
requires Python 3.11+ and has no Python runtime dependencies.

Claude Code and Codex on every platform; features differ per route.

| Platform | Release wheels |
| --- | --- |
| macOS | Apple Silicon |
| Linux | x64, arm64 |
| Windows | x64, arm64 |

Support varies by feature and run mode. See the
[feature support table](docs/providers.md#feature-support) for live-verified
routes, refusals and unverified combinations, and the
[platform notes](docs/versioning.md#install-a-release-wheel) for OS limits.

## Install

To use the Python SDK, download the wheel for your platform from
[GitHub Releases](https://github.com/jannikjordan/agent-subprocess/releases),
check it against the release's `SHA256SUMS`, then install it in a Python
virtual environment. For example, on macOS Apple Silicon:

```sh
python -m pip install ./agent_subprocess-X.Y.Z-py3-none-macosx_11_0_arm64.whl
```

A [source install](docs/versioning.md#install-from-source) also needs a
Rust build of the core from the same revision.

## Quick start

1. Install an official [provider CLI](docs/providers.md#binary-discovery)
   and sign in through that CLI with your own account.
2. Save the Python example above as `hello_agent.py`.
3. Run `python hello_agent.py` from a trusted directory. Use
   `provider="claude"` to select Claude Code instead.

Follow the [personal-use scope](docs/integration.md#personal-use).
For a check without provider access, try the
[offline analysis example](examples/python/analysis_job/README.md).

## Documentation

- [Integration guide](docs/integration.md): file prompts, streams and workers.
- [Python API](docs/session-contract.md): requests, events, errors and preflight.
- [Provider guide](docs/providers.md): feature support, permissions and sign-in.
- [Console chat](examples/python/assistant_sidebar/README.md): approvals and resume.
- [Streaming example](examples/python/stream_run/README.md): events and Ctrl-C.
- [Versions and issues](docs/versioning.md): install, release pins and bug reports.
- [Architecture](docs/architecture.md): Rust core, protocol and SDK layout.

## Roadmap

1. Add the C# SDK.
2. Add the Node.js SDK.
3. Build tool integrations. See the [delivery plan](docs/architecture.md#delivery-order).

## License

[MIT](LICENSE) covers the project code and documentation.
Each provider's terms govern access to its service:
[personal use and terms](docs/integration.md#personal-use).
