# agent-subprocess for Python

Run the installed Codex and Claude Code CLIs from Python with one
asynchronous client. The package is the `agent_subprocess` import of the
`agent-subprocess` distribution.

Run one prompt, stream its output or open a multi-turn chat with tool
activity and approvals. Interactive chat can use native session history
or run as an ephemeral session.

Every operation runs on `agent-subprocess-core`, a program written in Rust.
Install the platform wheel from a
[GitHub release](https://github.com/jannikjordan/agent-subprocess/releases),
which includes it. A source or Git install has no core, so operations that need it return
`core_error`. Build one and set
`AGENT_SUBPROCESS_CORE_PATH` to its absolute path, as the
[install guide](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/guides/install-and-pin.md#install-from-source)
describes. The [project README](https://github.com/jannikjordan/agent-subprocess#readme)
has a quick start, and the
[session contract](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/requests.md#request)
describes the API behavior.

Use the client to check account status and sign out. Codex supports device
code sign-in. Claude Code supports browser sign-in on qualified Linux,
macOS and Windows desktops. Check `gui_sign_in` with
`ProviderInfo.feature_status(operation="auth")` before offering the Claude
browser flow. Claude also supports terminal sign-in. On Linux x86-64 and
macOS arm64, `Client.install_cli()` runs the official installer.
[CLI installation](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/guides/setup.md#install-the-provider-cli)
Native workspace trust inspection, grant and revoke are available for both
providers on Linux, macOS and Windows.
[Host authentication](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/host-auth.md#host-authentication)
[Workspace trust](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/workspace-trust.md#workspace-trust-operations)

Claude can run with only the app's own MCP tools, in one-shot runs and in
sessions, with an app supplied system prompt.
[App tools](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/app-tools.md#app-tools)
Chat turns report typed token usage, restricted runs accept PNG and JPEG
images, and a usage guard can refuse a run when the subscription limit
is nearly used up.
[Feature support](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/reference/support-table.md#feature-support)

Requests for structured output, task reports or explicit answer deltas can
raise `RunSettingError` at operation entry, before a handle, event or core
process exists. Catch around `await client.run(...)` or the
`async with client.start(...)` block.
The error names the feature, why it is excluded and the settings or build
that enables it. `ProviderInfo.feature_status(...)` checks static schema,
report and delta eligibility for a selected permission and session mode without a subprocess.
Installation and runtime checks still happen when a run starts.
`RunRequest.answer_deltas` defaults to `False`. Explicit `True` works for the
Claude routes with live evidence (macOS `prompt_only` and `workspace_read`,
Linux and Windows `prompt_only`) and is unavailable for clean Codex. Default Claude
streaming is unchanged. [Delta contract](../../docs/reference/results-and-events.md#answer-deltas)

See the [structured output](../../docs/reference/structured-output.md#structured-output)
and [task report](../../docs/reference/reports.md#task-reports) contracts for
combinations and limits. Claude task reports are available on macOS for
fresh ephemeral, fresh persistent and resumed `prompt_only` runs. Codex
reports are available on fresh ephemeral `prompt_only` runs. Check a
selection with `feature_status()`.

Python 3.11 or newer, no Python dependencies. Release wheels cover macOS
(Apple Silicon), Linux (x64 and arm64), and Windows (x64 and arm64). The
[MIT license](LICENSE) applies.

Configured ephemeral runs support manual approvals, native answer deltas and
`auto_deny` for Claude and Codex on macOS, Linux and Windows. Claude also
supports `auto_approve` for eligible workspace file tools, Codex for new files and
edits inside the workspace. Codex requires a workspace the CLI already trusts.
Check eligibility with `list_providers(operation="run")` and
`ProviderInfo.feature_status(operation="run", permissions="user_cli")`.
[Configured run requirements](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/guides/configured-runs.md)
