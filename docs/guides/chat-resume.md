# Resume a chat

Save the native session ID and hand off to the provider CLI.

## Resume and hand off

| Session type | History | Resume, title and mode changes |
| --- | --- | --- |
| Persistent (default) | Native history | Supported, subject to CLI support |
| Ephemeral | No native session history | ❌ |

For ephemeral chat, pass `session="ephemeral"` in `SessionRequest` with a
[supported CLI version](../reference/chat-sessions.md#interactive-sessions). Choose the approval mode at open.
The app manages its transcript in either case.

### Save and resume

1. Save `SessionState.native_session_id` alongside provider, workspace, store and app authorization.
2. For a new Codex chat, wait for `TurnFinished.outcome == "completed"` before offering Resume.
   A fresh thread can have an ID before it has a saved rollout.
3. Resume with the same account, workspace and store. Pass the saved UUID in
   `SessionRequest.resume_session_id`, or accept an authorized ID from the native CLI.
4. Show the app's stored transcript or identify the continued session.

If `SessionFinished.result.error.code` is `session_not_found`, show that native history
is unavailable. Offer a new chat and keep the app transcript available.

- Chats that the library started are missing in Claude Code's own `/resume` list and for
  `claude --continue`. `claude --resume <id>` continues them, and a chat from the terminal can be
  continued in the library by its ID.
- The SDK has no history listing or transcript restore. [Delete and archive](../reference/delete-chats.md)
  removes or marks a saved chat.
- Inline selections as text. Chat accepts text messages and has no attachment input.
- Pass `title` at open or call `set_title()` between turns if supported.
  A resumed Claude session may have an unknown title.

### Hand off to the terminal

1. Close the current writer.
2. Open the other app with the native resume command and ID.
3. In a Claude TUI, accept workspace trust before continuing.
4. Close the terminal before reopening the app session.

The core holds one library writer claim per OS user, provider store and native ID until cleanup.
On `session_busy`, close the other writer before retrying.

⚠️ Claude's check is advisory. Codex also enforces its native writer lock.

[macOS checks](../evidence/interactive.md#interactive-release-evidence) ·
[Linux and Windows checks](../evidence/interactive.md#interactive-rows-on-linux-and-windows-2026-12-18) ·
[Titles and handoff contract](../reference/chat-sessions.md#closing-titles-and-resume)

### Linux writer claims

| Property | Value |
| --- | --- |
| Location | `<account-home>/.agent-subprocess/claims` |
| Directories | 0700 |
| Files | Empty, 0600 |
| Home selection | OS account database; unaffected by `HOME` or XDG overrides |

⚠️ Unsafe ownership, writable home ancestry or symlinks cause `core_error`.
Stop operations before repairing them.

For upgrade or rollback from 0.5.0 or 0.5.1:

1. Stop all library operations for the account, including fresh interactive sessions.
2. Switch all callers together.

No lock transfer is needed. Native IDs and provider stores remain unchanged.
NFS homes require trusted administration and working `flock`, with no cross-host guarantee.

[Claim validation and recovery](../protocol/claims.md#session-writer-claims)
