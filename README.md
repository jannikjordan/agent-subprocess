<p align="center">
  <img src="assets/readme/agent-subprocess.png" width="900" alt="Ink-and-paper illustration of a terminal receiving a prompt and returning output.">
</p>

# Agent Subprocess

Run installed AI CLIs from Python. Send a prompt, follow the session as it
runs, or wait for the final result. The first two providers are
[Codex](https://learn.chatgpt.com/docs/non-interactive-mode) and
[Claude Code](https://code.claude.com/docs/en/headless). A core written in
Rust does the work, and Python is the one SDK that ships today.

[Quick start](#quick-start) · [Example project](examples/python/analysis_job/README.md) ·
[Docs](docs/README.md) · [Changelog](CHANGELOG.md) ·
[MIT license](LICENSE)

## What you can do

- Find supported CLIs installed through Homebrew, WinGet, npm, native installers
  and known macOS desktop bundles.
- Check CLI compatibility, subscription sign-in and available usage windows before
  running a prompt.
- Set the provider, model, effort, workspace and permission profile per run.
  Stop a run yourself or give it a deadline.
- Pass instructions from a string or a UTF-8 file. Consume live events, or use
  one final result with a stable error code on failure.
- Open an interactive Claude Code or Codex chat with multiple turns,
  streamed answers, tool and diff events, and approval requests. Resume
  by native session ID. [Embedding guide](docs/integration.md#embed-an-interactive-chat)

✅ Python 3.11+ on macOS (Apple Silicon), Linux and Windows with no Python dependencies.
CI and release smoke tests use macOS 26. Older macOS versions from 11.0
may work without test coverage.
Check the [provider guide](docs/providers.md) for compatibility checks and
platform-specific permissions.

## How a run works

```mermaid
flowchart LR
    App["Python app"] --> Core["Python SDK starts the core"]
    Core --> Check["Find CLI and verify sign-in"]
    Check --> CLI["Start the local CLI"]
    CLI --> Events["Read events and final result"]
    Events --> App
    Check --> Error["Return a typed error"]
    Error --> App
```

## Personal use

⚠️ The subscription-backed integration is for personal, non-commercial
automation. Sign in to the installed CLI with your own account and use its
documented non-interactive mode. Keep customer data out of these runs. The
providers' account terms prohibit sharing your subscription or credentials,
including routing other people's requests through your account.
[Codex CLI docs](https://learn.chatgpt.com/docs/non-interactive-mode) ·
[Claude Code CLI docs](https://code.claude.com/docs/en/headless) ·
[OpenAI terms](https://openai.com/policies/eu-terms-of-use/) ·
[Anthropic terms](https://www.anthropic.com/legal/consumer-terms)

The [MIT license](LICENSE) covers the project code and documentation.
Each provider's terms govern access to its service.

## Quick start

Activate a Python 3.11+ virtual environment. From version 0.4.0, each
[GitHub release](https://github.com/jannikjordan/agent-subprocess/releases)
has one wheel per platform that includes the core. Download yours, check it
against `SHA256SUMS` and install the file. The
[install guide](docs/versioning.md#install-a-release-wheel) lists the
platforms.

```sh
python -m pip install ./agent_subprocess-X.Y.Z-py3-none-macosx_11_0_arm64.whl
```

To work from a checkout, you also need a
[Rust toolchain](https://rustup.rs/). A source install has no core, so build
one and point the library at it. Check out a release tag (`v0.4.0` or later)
or a commit SHA you have reviewed. These commands are for macOS and Linux. The
[example project](examples/python/analysis_job/README.md#set-up-a-checkout)
has the PowerShell version.

```sh
git clone https://github.com/jannikjordan/agent-subprocess.git
cd agent-subprocess
git checkout v0.5.1
python -m pip install ./sdks/python
cargo build --release --locked --manifest-path core/Cargo.toml -p agent-subprocess-core
export AGENT_SUBPROCESS_CORE_PATH="$PWD/core/target/release/agent-subprocess-core"
```

Without a core, operations that need it return `core_error` and start no
provider. Invalid requests keep their
[documented errors](docs/session-contract.md).

Install the official [provider CLI](docs/providers.md) and sign in through the
CLI. Save the script below as `hello_agent.py` and run
`python hello_agent.py` from a trusted directory.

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

💡 Use `Prompt.from_file("task.md")` to load instructions from a trusted
file in Python. The [integration guide](docs/integration.md#stream-an-assistant-response)
shows how to stream the same run. On Windows, use a native provider `.exe`
and the default Proactor event loop.

## Try the example offline

Run this from the repository root of a checkout, with the package installed
and a core available.

```sh
python examples/python/analysis_job/minimal.py
```

The script loads a synthetic ticket report and prints the answer returned
by a fake CLI. It needs no provider account. The
[example project](examples/python/analysis_job/README.md) also shows streaming with
both providers, PowerShell setup and how to opt into a live run. The
[streaming example](examples/python/stream_run/README.md) prints each event
as it arrives and handles Ctrl-C. The
[console chat](examples/python/assistant_sidebar/README.md) shows approvals
and resume against a fake Codex App Server.

## Repository layout

| Path | Content |
| --- | --- |
| `core/` | The Rust core, `agent-subprocess-core`, and its test fakes |
| `protocol/` | Message schemas and conformance cases |
| `sdks/python/` | The `agent_subprocess` Python package |
| `examples/python/` | Python example projects |

## Roadmap

1. Version 0.4.0 ships the Rust core and the Python SDK.
2. Version 0.5.0 adds explicit resume and interactive sessions with
   approvals in Python. Version 0.5.1 adds the `auto_review` and
   `full_access` permission modes. JSON Schema output,
   opt-in live task reports and live Codex text deltas for restricted runs follow
   after 0.5.0.
3. The C# SDK is planned after that, then Node.js.
4. Tool integrations follow.

The [architecture plan](docs/architecture.md#delivery-order) has the details.

## Documentation

- [Integration guide](docs/integration.md) for embedded chat, file-backed jobs, streaming and queues.
- [Python API](docs/session-contract.md) for request fields, events and errors.
- [Provider guide](docs/providers.md) for discovery, permissions and compatibility.
- [Versions and issues](docs/versioning.md) for release pins and how to report bugs.
