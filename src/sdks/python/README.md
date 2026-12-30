# agent-subprocess for Python

Run the installed Codex and Claude Code CLIs from Python with one
asynchronous client. The package is the `agent_subprocess` import of the
`agent-subprocess` distribution.

Run one prompt, stream its output or open a multi-turn chat with tool activity and approvals.
Interactive chat can use native session history or run as an ephemeral session.

## Install and run

Python 3.11 or newer, no Python dependencies.

| Platform | Release wheels |
| --- | --- |
| macOS | Apple Silicon |
| Linux | x64 and arm64 |
| Windows | x64 and arm64 |

1. Install the matching wheel from a [GitHub release](https://github.com/jannikjordan/agent-subprocess/releases).
   It bundles `agent-subprocess-core`, written in Rust, which runs every operation.
   Example for macOS on Apple Silicon:

   ```sh
   python -m pip install ./agent_subprocess-X.Y.Z-py3-none-macosx_11_0_arm64.whl
   ```

2. [Install and sign in to a provider CLI](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/guides/setup.md).
3. Save this example as `hello_agent.py`:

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

Run it from a trusted directory:

```console
$ python hello_agent.py
A job queue holds tasks until a worker is ready to process them.
```

The answer wording varies.

A source or Git install has no core. Operations that need it return `core_error`.

1. Build the core.
2. Set `AGENT_SUBPROCESS_CORE_PATH` to its absolute path.

See the [install guide](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/guides/install-and-pin.md#install-from-source).

The [project README](https://github.com/jannikjordan/agent-subprocess#readme) has a quick start.
The [request contract](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/requests.md#request) describes API behavior.

## Account and host operations

| Operation | Support |
| --- | --- |
| Account status and sign-out | Client operations |
| Codex sign-in | Device code |
| Claude Code sign-in | Link and pasted code, terminal, or browser on qualified Linux, macOS and Windows desktops |
| `Client.install_cli()` | Official installer on Linux x86-64, macOS arm64 and Windows |
| `Client.check_cli_update()`, `Client.update_cli()` | Official installs on Linux, macOS and Windows |
| Native workspace trust inspection, grant and revoke | Both providers on Linux, macOS and Windows |

Before offering Claude browser sign-in, check `gui_sign_in` with
`ProviderInfo.feature_status(operation="auth")`.

- [CLI installation](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/guides/setup.md#install-the-provider-cli)
- [CLI updates](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/installers.md#check-and-update-a-cli)
- [Host authentication](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/host-auth.md#host-authentication)
- [Workspace trust](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/workspace-trust.md#workspace-trust-operations)

## Tools, usage and images

| Feature | Behavior |
| --- | --- |
| [App tools](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/app-tools.md#app-tools) | Claude one-shot runs and sessions with only the app's own MCP tools and an app-supplied system prompt |
| Chat turns | Typed token usage |
| [Chat context](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/chat-events.md#context-use-and-compaction) | Events for context use and compactions, `compact()` on request, own window size |
| Restricted runs | PNG and JPEG input |
| [Codex image generation](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/native-tools.md#codex-image-generation) | PNG files from a prompt, with optional template images, in fresh ephemeral `prompt_only` runs |
| Usage guard | Can refuse a run when the subscription limit is nearly used up |

[Feature support](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/support-table.md#feature-support)

## Output and reports

Structured output, task reports and explicit answer deltas can raise
`RunSettingError` at operation entry, before a handle, an event or a provider CLI exists. The core decides it.

1. Check eligibility with `ProviderInfo.feature_status(...)` for the selected permission and session mode.
   It starts no provider CLI, but can briefly block to start the core.
2. Catch `RunSettingError` around `await client.run(...)` or the whole `async with client.start(...)` block.

At run start, installation and runtime checks still happen.

The error names the feature, why it is excluded and the settings or build that enables it.

| Selection | Support |
| --- | --- |
| `RunRequest.answer_deltas=False` (default) | Default Claude streaming is unchanged |
| Explicit `True`, macOS Claude | Live evidence for `prompt_only` and `workspace_read` |
| Explicit `True`, Linux and Windows Claude | Live evidence for `prompt_only` |
| Explicit `True`, clean Codex | Unavailable |
| Claude task reports | macOS, fresh ephemeral, fresh persistent and resumed `prompt_only` |
| Codex task reports | Fresh ephemeral `prompt_only` |

Check a selection with `feature_status()`. For combinations and limits:

- [Delta contract](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/results-and-events.md#answer-deltas)
- [Structured output](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/structured-output.md#structured-output)
- [Task reports](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/reports.md#task-reports)

The [MIT license](LICENSE) applies.

## Configured runs

Configured ephemeral runs support manual approvals, native answer deltas and
`auto_deny` for both providers on macOS, Linux and Windows.

⚠️ Every Codex configured run requires a workspace the CLI already trusts.

| Provider | `auto_approve` scope |
| --- | --- |
| Claude | Eligible workspace file tools |
| Codex | New files and edits inside the workspace. |

Check eligibility:

1. Call `list_providers(operation="run")`.
2. Check `ProviderInfo.feature_status(operation="run", permissions="user_cli")`.

[Configured run requirements](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/guides/configured-runs.md)
