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
[install guide](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/versioning.md#install-from-source)
describes. The [project README](https://github.com/jannikjordan/agent-subprocess#readme)
has a quick start, and the
[session contract](https://github.com/jannikjordan/agent-subprocess/blob/main/docs/session-contract.md)
describes the API behavior.


Requests for structured output, task reports or explicit answer deltas can
raise `RunSettingError` at operation entry, before a handle, event or core
process exists. Catch around `await client.run(...)` or the
`async with client.start(...)` block.
The error names the feature, why it is excluded and the settings or build
that enables it. `ProviderInfo.feature_status(...)` checks static schema,
report and delta eligibility for a selected permission and session mode without
a subprocess.
Use `list_providers(operation="run")` or `operation="interactive"` for
operation-specific discovery, then pass the same `operation` to `feature_status()`.
Installation and runtime checks still happen when a run starts.
`RunRequest.answer_deltas` defaults to `False`. Explicit `True` works for the
Claude routes with live evidence (macOS `prompt_only` and `workspace_read`,
Linux and Windows `prompt_only`) and for both providers' configured ephemeral
`user_cli` runs on macOS, Linux and Windows. Clean Codex supplies snapshots and
refuses explicit deltas. Default Claude streaming is unchanged.
[Delta contract](../../docs/session-contract.md#answer-deltas)

See the [structured output](../../docs/session-contract.md#structured-output)
and [task report](../../docs/session-contract.md#task-reports) contracts for
combinations and limits. Claude task reports do not work and remain refused
on every route ([#142](https://github.com/jannikjordan/agent-subprocess/issues/142)).
Codex reports are available only on verified fresh ephemeral `prompt_only`
routes and are absent from provider inventory; use `feature_status()`.

Python 3.11 or newer, no Python dependencies. Release wheels cover macOS
(Apple Silicon), Linux (x64 and arm64), and Windows (x64 and arm64). The
[MIT license](LICENSE) applies.

Version 0.7.0 enables configured ephemeral one-turn runs for Claude and Codex
on macOS, Linux and Windows, including native deltas, manual approvals through
`Session.reply()` and `approval_policy="auto_deny"`. Set
`permissions="user_cli"` and `workspace_trusted=True` after acknowledging the
workspace and its native CLI setup. This profile adds no isolation.
`auto_approve` remains disabled for [Codex (#173)](https://github.com/jannikjordan/agent-subprocess/issues/173)
and [Claude (#174)](https://github.com/jannikjordan/agent-subprocess/issues/174).
Codex must [already trust the workspace (#175)](https://github.com/jannikjordan/agent-subprocess/issues/175);
the library writes no trust entry. Configured persistent runs, resume, schemas
and task reports remain refused. See [configured runs](../../docs/configured-runs.md)
for consent, discovery, receipts and refusal remedies.
