# Chat sessions

Open, close, rename and resume interactive sessions.

## Interactive sessions

- Use `await client.open_session(SessionRequest(...))` for a conversation with more than
  one turn.
- Pass the provider, workspace and optional model and effort as you would for a run.
- Check `ProviderInfo.features` for `interactive`.
- Packaged cores advertise it for compatible Claude Code and Codex CLI installations.
- A disabled provider or an older core without interactive support returns
  `unsupported_setting` before CLI launch.

### Retention

- Interactive sessions are persistent by default.
- Since 0.5.1, select `SessionRequest(session="ephemeral", ...)` to keep the
  conversation out of native session history.
- An older core without this option refuses the request before launching a provider.
- Ephemeral sessions require Claude Code 2.1.346 or newer, or Codex CLI 0.177.4 or
  newer.
- The core returns `unsupported_setting` if the version is older or the banner is
  invalid.
- The banner must be exactly `X.Y.Z (Claude Code)` or `codex-cli X.Y.Z`, with an
  optional final LF or CRLF.
- Each component is a decimal unsigned 32-bit integer without leading zeros.
- Suffixes, surrounding whitespace and extra lines make the banner invalid.

An ephemeral request with `resume_session_id` or `title` fails with
`invalid_request`. During the chat,
`set_title()` and `set_approval_mode()` return a rejected command result
with `unsupported_operation`. Codex verifies any requested effort before
accepting a turn in an ephemeral session.

```python
from agent_subprocess import (
    AnswerSnapshot, ApprovalRequest, Client, SessionError, SessionFinished, SessionRequest,
    SessionState, TurnFinished,
)


async def converse(trusted_workspace, prompts):
    request = SessionRequest(
        "claude", trusted_workspace, model="haiku", workspace_trusted=True,
        approval_mode="ask",
    )
    async with await Client().open_session(request) as session:
        events = session.events()
        async for event in events:
            if isinstance(event, SessionFinished):
                return event.result
            if isinstance(event, SessionState):
                break
        try:
            for prompt in prompts:
                receipt = await session.send(prompt)
                if receipt.outcome == "rejected":
                    break
                async for event in events:
                    if isinstance(event, ApprovalRequest) and "deny" in event.decisions:
                        await session.reply(event.request_id, "deny")
                    elif isinstance(event, AnswerSnapshot):
                        print(event.text)
                    elif isinstance(event, TurnFinished):
                        break
                    elif isinstance(event, SessionFinished):
                        return event.result
        except SessionError as error:
            print(error.code)
        try:
            await session.close()
        except SessionError:
            # Startup or another terminal failure may have closed it already.
            pass
        async for event in events:
            if isinstance(event, SessionFinished):
                return event.result
```

## Closing, titles and resume

- `interrupt()` waits for the provider's acknowledgement of an interruption.

| Optional setting | Behavior |
| --- | --- |
| `turn_deadline_seconds` | Interrupt an overdue turn |
| `idle_close_seconds` | Close an idle session |
| `startup_timeout_seconds` | Bound readiness |
| `approval_timeout_seconds` | Bound an unanswered approval |

- `close()` ends the session and waits for cleanup.
- It works without a running event consumer.
- Under backpressure, an `events_discarded` notice reports discarded updates before
  `SessionFinished`.
- Leaving the async context settles the session, including on task cancellation.

### Titles and native resume

- For a persistent chat, pass `title` at open or call `set_title` between turns.
- Mid-session renaming requires Claude's connected `/rename` command.
- Resumed Claude sessions report unknown titles until a title is set.
- Keep the provider's lowercase canonical UUID from `SessionState.native_session_id` or
  `SessionFinished.result.native_session_id` and pass it as `resume_session_id` when
  reopening a saved session.
- A fresh Codex thread can report an ID before its first turn creates a saved rollout.
- Wait for a completed turn before offering Resume for a new Codex thread.
- On resume, `SessionFinished.result.error.code == "session_not_found"` means the native
  CLI could not find the saved session.
- Offer a new chat and keep the app's transcript available.

- Use the same account, workspace and store on resume.
- The application owns its transcript and any authorization to resume.
- Codex sets names through App Server and reports the native thread name when available.
- See the [resume policy above](requests.md#sessions).

### Writer ownership

- The library allows one writer per provider session ID and store for an OS user.
- It checks for a native Claude writer at resume when `claude agents` is available.
- A native writer started later can still overlap, so close one app before opening the
  other.
- The verified handoff command varies by platform and provider.
- [macOS Claude steps](../evidence/interactive.md#claude-code-terminal-handoff) and
  [Linux and Windows
  results](../evidence/interactive.md#interactive-rows-on-linux-and-windows-2026-12-18)

## Interactive compatibility

- Compatible Claude Code and Codex installations advertise `interactive`.
- Version 0.5.0 supports `ask`, `accept_edits` and `plan`.
- Version 0.5.1 adds `auto_review` and `full_access` for both providers.
- Live checks cover macOS, Linux x64 and Windows 11.
- The table below records macOS checks.
- [Linux and Windows
  results](../evidence/interactive.md#interactive-rows-on-linux-and-windows-2026-12-18)

| Provider | Tested CLI version | Live coverage |
| --- | --- | --- |
| Claude Code | `2.1.340` | Multiple turns, mode reports, tool and question replies, interrupt and persistent resume with Haiku. |
| Claude Code | `2.1.348` | Bidirectional terminal UI handoff, [evidence and trust precondition](../evidence/interactive.md#claude-code-terminal-handoff) |
| Codex | `0.177.0` | App Server startup, command and file approvals, and cold `ask` resume with a same-connection locality check before the first turn. [Live and fake resume evidence](../evidence/interactive.md#interactive-release-evidence) |
| Claude Code | `2.1.346` | One file-writing turn each in `auto_review` and `full_access`, in an ephemeral chat, with Haiku. |
| Codex | `0.177.4` | One file-writing turn each in `auto_review` and `full_access`, in an ephemeral chat, with `gpt-6-luna` at low effort. |

Ephemeral interactive sessions require a stable CLI version at or above
the minimum for each provider. Elevated modes use the usual help and
runtime checks.
[Retention contract](#interactive-sessions)

- Claude maps `auto_review` to `auto` and `full_access` to `bypassPermissions`.
- Codex uses its `auto_review` reviewer with `workspace-write` and uses
  `danger-full-access` for `full_access`, which disables Codex's sandbox.
- The library adds no isolation in either elevated mode.
- Supply an independent host boundary if your app needs isolation.
- Both modes return `unsupported_setting` in 0.5.0.
- [Live evidence](../evidence/interactive.md#interactive-release-evidence) [Claude
  permission modes](https://code.claude.com/docs/en/permissions#permission-modes) [Codex
  configuration](https://learn.chatgpt.com/docs/config-file/config-reference)
