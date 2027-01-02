<p align="center">
  <img src="docs/assets/readme/agent-subprocess.png" width="900" alt="Ink-and-paper illustration of a terminal receiving a prompt and returning output.">
</p>

# Agent Subprocess

Run the Claude Code and Codex CLIs you already have installed and signed in,
from your own Python code. No API keys.

[Quick start](#quick-start) · [What works](#what-works) ·
[Docs](docs/README.md) · [Changelog](CHANGELOG.md) · [MIT license](LICENSE)

```mermaid
flowchart LR
    app["Your app"] --> sdk["Python SDK"]
    sdk --> core["Rust core"]
    core --> claude["Claude Code CLI"]
    core --> codex["Codex CLI"]
```

One API covers both CLIs. You choose the provider and model per request.
The core starts the CLI with the permissions you asked for.

## Quick start

**1. Install a provider CLI** and sign in through it with your own account.
[Where the CLIs are found](docs/reference/discovery-and-versions.md#binary-discovery)

**2. Install the SDK.** Download the wheel for your platform from
[GitHub Releases](https://github.com/jannikjordan/agent-subprocess/releases)
and check it against `SHA256SUMS`. Then install it in a virtual environment.
Example for macOS on Apple Silicon:

```sh
python -m pip install ./agent_subprocess-X.Y.Z-py3-none-macosx_11_0_arm64.whl
```

**3. Save this as `hello_agent.py`:**

```python
import asyncio
from pathlib import Path

from agent_subprocess import Client, Prompt, RunRequest

request = RunRequest(
    provider="codex",  # or "claude"
    cwd=Path.cwd(),
    prompt=Prompt.text("Explain in one sentence what a job queue does."),
    deadline_seconds=60,
)
result = asyncio.run(Client().run(request))
if result.error:
    raise SystemExit(f"{result.error.code}: {result.error.message}")
print(result.text)
```

**4. Run it** from a directory you trust:

```console
$ python hello_agent.py
A job queue holds tasks until a worker is ready to process them.
```

The wording of the answer varies.

> 💡 No account at hand? The
> [offline example](docs/examples/python/analysis_job/README.md) uses a fake CLI.

## What works

✅ yes · ❌ no · ⚠️ with limits · 💡 tip

| Feature | Claude Code | Codex |
| --- | :---: | :---: |
| [One-shot runs](docs/guides/one-shot.md#wait-for-a-one-shot-result) with typed events and stable error codes | ✅ | ✅ |
| [Interactive chat](docs/guides/chat.md#embed-an-interactive-chat) with approvals | ✅ | ✅ |
| [Context use and compactions](docs/reference/chat-events.md#context-use-and-compaction) in chats, [compaction on request](docs/reference/chat-events.md#compact-now) and an own [window size](docs/reference/chat-events.md#context-window), fake-CLI coverage | ⚠️ | ⚠️ |
| [Continue a persistent session](docs/guides/chat-resume.md#resume-and-hand-off) in the native CLI and back | ✅ | ✅ |
| [JSON output](docs/reference/structured-output.md#structured-output) checked against your schema on `prompt_only` runs | ✅ | ✅ |
| [Self test](docs/reference/self-test.md) of `prompt_only`, JSON output and persistent chats on your computer | ✅ | ⚠️ closure shown with local calls only |
| [Delete and archive](docs/reference/delete-chats.md) a saved chat | ⚠️ changes the files itself, archive seen only by programs that read it | ⚠️ tested with a fake CLI and live |
| [Task reports](docs/reference/reports.md#task-reports) with typed milestones on `prompt_only` runs | ⚠️ macOS only | ⚠️ fresh ephemeral `prompt_only` |
| [Live answer text](docs/reference/results-and-events.md#provider-delta-support) in default runs | ✅ | ❌ |
| [Configured runs](docs/guides/configured-runs.md) with your own CLI setup, ephemeral only | ✅ | ✅ |
| [App tools](docs/guides/app-tools.md#run-with-app-owned-tools) in runs and chats: only the tools your app allows | ⚠️ fresh ephemeral only | ❌ |
| [Image input](docs/guides/images.md#attach-an-image) (PNG, JPEG) | ⚠️ fresh ephemeral `prompt_only` | ⚠️ fresh ephemeral `prompt_only` |
| [Image generation](docs/reference/native-tools.md#codex-image-generation) from a prompt, with optional template images | ❌ | ⚠️ fresh ephemeral `prompt_only` |
| [Token usage](docs/reference/usage.md#provider-run-accounting) for runs and qualified chat turns | ✅ | ⚠️ Windows chat excluded |
| [Usage guard](docs/guides/usage-guard.md#guard-a-subscription-run): check subscription thresholds before inference | ⚠️ fresh ephemeral `prompt_only` | ⚠️ fresh ephemeral `prompt_only` |
| [Sign-in and sign-out](docs/reference/host-auth.md#host-authentication) from Python | ✅ | ✅ |
| [Sign-in with a link and a pasted code](docs/guides/sign-in.md#claude-sign-in-with-a-link-and-a-code) for servers | ⚠️ real code tested on Linux only | ❌ device code |
| [Browser sign-in for GUI apps](docs/guides/sign-in.md#claude-code-sign-in) on qualified desktops | ✅ | ❌ device code |
| [Workspace trust](docs/guides/workspace-trust.md#maintain-native-workspace-trust) from Python | ✅ | ✅ |
| [CLI installation](docs/guides/setup.md#install-the-provider-cli) on Linux x86-64, macOS arm64 and Windows | ⚠️ | ⚠️ |
| [CLI update check and update](docs/guides/setup.md#update-a-provider-cli) of official installs on macOS, Linux and Windows | ⚠️ | ⚠️ |

- ⚠️ Support depends on the platform and the run mode. The
  [full support table](docs/reference/support-table.md#feature-support) lists what was tested
  live, what is refused and what is unverified.
- The core checks CLI compatibility before it sends a prompt.
- Configured runs support manual approvals, live text and `auto_deny` for both
  CLIs on macOS, Linux and Windows.
- `auto_approve` covers eligible workspace file tools in Claude. In Codex it
  covers new files and edits inside the workspace.
  [Requirements](docs/guides/configured-runs.md)

## Install

| Platform | Release wheels |
| --- | --- |
| macOS | Apple Silicon |
| Linux | x64, arm64 |
| Windows | x64, arm64 |

- Python 3.11 or newer. No Python runtime dependencies.
- Each wheel includes the Rust core.
- ❌ The package is not on PyPI. Use the GitHub release files.
- [Platform notes](docs/guides/install-and-pin.md#install-a-release-wheel) list the OS limits.
- A [source install](docs/guides/install-and-pin.md#install-from-source) also needs a Rust
  build of the core from the same revision.

## Where to go next

| I want to ... | Page |
| --- | --- |
| Find the right page for a task | [Docs start page](docs/README.md) |
| Set up a worker | [Setup](docs/guides/setup.md) |
| Use file prompts, streams or workers | [One-shot runs](docs/guides/one-shot.md) · [Streaming](docs/guides/streaming.md) · [Job queue](docs/guides/job-queue.md) |
| Look up request fields, events and errors | [Requests](docs/reference/requests.md) · [Events](docs/reference/results-and-events.md) · [Errors](docs/reference/errors.md) |
| Check features, permissions and sign-in per provider | [Provider guide](docs/reference/support-table.md#feature-support) |
| Build a chat with approvals and resume | [Console chat example](docs/examples/python/assistant_sidebar/README.md) |
| Stream events and handle Ctrl-C | [Streaming example](docs/examples/python/stream_run/README.md) |
| Pin a release or report a bug | [Install and pin](docs/guides/install-and-pin.md) |
| Understand the core, protocol and SDK layout | [Architecture](docs/architecture/README.md) |

**Roadmap:** the C# SDK, then the Node.js SDK, then tool integrations.
[Delivery plan](docs/architecture/delivery-plan.md#delivery-order)

## Personal use and license

- ⚠️ Runs on your subscription are for personal use. Read the
  [scope and provider terms](docs/guides/setup.md#personal-use) first.
- Each provider's terms govern access to its service.
- [MIT](LICENSE) covers the code and documentation of this project.
