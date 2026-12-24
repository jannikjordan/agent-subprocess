# Embed a chat

Open a session and render turns in your own application.

## Embed an interactive chat

Open one `AssistantSession` per chat with
`await client.open_session(SessionRequest(...))`. The app owns the UI, the
transcript and who can use the chat. Check `ProviderInfo.features` for
`interactive`. The handle can arrive before provider readiness. Start
reading `events()` immediately and let either readiness or a terminal
result end the app's startup indicator.
Use the [console example](../../examples/python/assistant_sidebar/README.md)
to exercise the flow with a fake Codex App Server.

## Choose the workspace

Resolve the workspace against directories this user may use, then set
`workspace_trusted=True` after the user trusts it. The `user_cli` profile
loads applicable user and workspace settings, instructions, skills, hooks,
MCP servers and plugins. The selected mode and the worker's OS permissions
govern what the provider can do. Use an independent host boundary if your
app needs isolation. Telemetry is off. The core forwards an environment
allowlist plus the variable names you pass in `env_passthrough`. Include
the names a trusted hook or server needs to work.

Claude starts without a workspace trust dialog. Codex also applies its own
trust decision, checking the exact working directory before the Git root.
An explicitly untrusted workspace returns `unsupported_setting` with
reason `workspace_untrusted`. An undecided workspace returns the same
refusal unless `trust_workspace=True`. Ask the user before setting it
because Codex can persist a trust entry in its configuration. The core
rechecks the decision after the thread opens.

Choose `ask`, `accept_edits` or `plan`. From 0.5.1, both providers also
offer `auto_review` and `full_access`. Check `ProviderInfo.features` for
`interactive_auto_review` or `interactive_full_access` before offering the
mode. For each `full_access` request, pass `acknowledge_unrestricted=True`
after getting the user's consent. The library adds no isolation in either
elevated mode. Codex `auto_review` keeps Codex's `workspace-write` sandbox.
Codex `full_access` disables Codex's sandbox.

In Codex, both `ask` and `accept_edits` allow ordinary workspace writes
without prompting. The core checks Codex workspace and permissions before
the first prompt. It holds Claude approvals until it has checked Claude's
startup report. Claude's first prompt and hooks can run before the final
startup check.
[Workspace and mode contract](../session-contract.md#workspace-and-modes)

## Run turns and render events

A successful open yields a ready `SessionState`, then turn events after
the app sends a message. The stream ends with `SessionFinished`. A refused
open can yield `SessionFinished` as its first event, with no
`SessionState`. Read `SessionFinished.result.error` for startup refusals.
For example, Codex workspace refusal has `error.code == "unsupported_setting"`
and `error.reason == "workspace_untrusted"`.

1. Keep one `events()` iterator for the entire session. Read it through
   `SessionFinished`, which carries the terminal result. Start accepting
   messages after `SessionState` reports readiness. Claude can report
   `awaiting_attestation` before the first turn.
2. Send plain text with `await session.send(text)`. Check the
   `CommandResult` for acceptance and catch `SessionError` for local or
   transport failures. Use `TurnStarted.command_id` to associate the
   accepted send with its `turn_id`. Wait for `TurnFinished` before
   sending again or switching modes. To stop the current turn, call
   `interrupt()` and wait for its outcome. Follow-up messages during a
   turn return `turn_active`.
3. Append answer deltas as they arrive and replace the completed message
   with its snapshot. Correlate tool updates by `call_id`. Display
   available diffs, plans and titles as data. Escape provider text for
   the rendering surface. Deltas and progress updates can be dropped
   under load, so use completed snapshots and tool events to reconcile
   the display.
4. To end the chat, leave the async context or call `close()`. The core
   denies pending approvals while the provider channel is writable and
   cleans up the process. Use the terminal result to report how it ended.

## Continue

- [Answer approvals](chat-approvals.md)
- [Resume and hand off](chat-resume.md)
