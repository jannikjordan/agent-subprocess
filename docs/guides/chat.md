# Embed a chat

Open a session and render turns in your own application.

## Embed an interactive chat

1. Check `ProviderInfo.features` for `interactive`.
2. Open one `AssistantSession` per chat with `await client.open_session(SessionRequest(...))`.
3. Read `events()` immediately. The handle can arrive before provider readiness.
4. End the startup indicator on readiness or a terminal result.

The app owns the UI, transcript and chat access. Try the
[console example](../examples/python/assistant_sidebar/README.md) with a fake Codex App Server.

## Choose the workspace

- Resolve the workspace against directories this user may use.
- Set `workspace_trusted=True` after the user trusts it.
- ⚠️ `user_cli` loads applicable user and workspace settings, instructions, skills, hooks, MCP servers and plugins.
- The selected mode and worker's OS permissions govern access. Use an independent host boundary if isolation is needed.
- Telemetry is off. The core forwards an environment allowlist plus names in `env_passthrough`.
  Include the names needed by trusted hooks or servers.

### Native trust

- Claude starts without a workspace trust dialog, and the project's hooks and MCP servers run.
  `workspace_trusted` is the only gate. `trust_workspace` writes nothing.
- Codex checks the exact working directory, then the Git root.
  It refuses an explicitly untrusted workspace, and an undecided one unless `trust_workspace=True`.

Codex refusal is `unsupported_setting` with reason `workspace_untrusted`.

⚠️ Ask before setting `trust_workspace=True`. Codex can persist a trust entry.
The core rechecks trust after the thread opens.

### Choose permissions

Both providers offer `ask`, `accept_edits` and `plan`.
From 0.5.1 they also offer elevated modes:

| Mode | Feature to check in `ProviderInfo.features` | Codex sandbox |
| --- | --- | --- |
| `auto_review` | `interactive_auto_review` | `workspace-write` |
| `full_access` | `interactive_full_access` | Disabled |

⚠️ The library adds no isolation in either elevated mode.
For each `full_access` request, obtain consent and pass `acknowledge_unrestricted=True`.

| Startup checks | Behavior |
| --- | --- |
| Codex | Checks workspace and permissions before the first prompt |
| Claude | Holds approvals until its startup report passes checks |

- ⚠️ Codex `ask` and `accept_edits` allow ordinary workspace writes without prompting.
- ⚠️ Claude's first prompt and hooks can run before the final startup check.

[Workspace and mode contract](../reference/chat-modes.md#workspace-and-modes)

## Run turns and render events

```mermaid
sequenceDiagram
    participant App
    participant Session
    Session-->>App: SessionState
    App->>Session: send(text)
    Session-->>App: TurnStarted
    Session-->>App: answer and tool events
    Session-->>App: TurnFinished
    App->>Session: close()
    Session-->>App: SessionFinished
```

Keep one `events()` iterator until `SessionFinished`, which carries the terminal result.

| Startup event | What to do |
| --- | --- |
| Ready `SessionState` | Start accepting messages |
| Claude `SessionState` with `awaiting_attestation` | Normal before the first turn. Send the first message; do not wait for `attested` |
| `SessionFinished` without `SessionState` | Read `result.error` for startup refusal |

### Send a message

1. Send plain text with `await session.send(text)`.
2. Check `CommandResult` for acceptance. Catch `SessionError` for local or transport failures.
3. Match `TurnStarted.command_id` to the accepted send and its `turn_id`.
4. Wait for `TurnFinished` before sending again or switching modes.

To stop a turn, call `interrupt()` and wait for its outcome.
Follow-up messages during a turn return `turn_active`.

⚠️ In a `user_cli` chat Claude runs commands from text that starts with `/`, so send only trusted input.
`/clear` starts a new native session: save the ID of the new `SessionState`. See [text that starts with "/"](../reference/claude.md#text-that-starts-with-).

### Keep a long chat small

Between turns, `await session.compact()` shortens the context and `ContextUpdate` shows how full it is. `SessionRequest(context_window=...)` sets when the CLI compacts by itself. [Rules and limits](../reference/chat-events.md#compact-now)

### Render updates

| Event or data | UI action |
| --- | --- |
| Answer delta | Append |
| Completed snapshot | Replace completed message |
| Tool updates | Correlate by `call_id` |
| Diffs, plans, titles | Display as data |

Escape provider text for the rendering surface. Deltas and progress updates
can be dropped under load. Reconcile with completed snapshots and tool events.

### Close the chat

Leave the async context or call `close()`.
The core denies pending approvals while the provider channel is writable and cleans up the process.
Use the terminal result to report how it ended.

## Continue

- [Answer approvals](chat-approvals.md)
- [Resume and hand off](chat-resume.md)
