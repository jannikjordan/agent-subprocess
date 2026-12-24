# Resume a chat

Save the native session ID and hand off to the provider CLI.

## Resume and hand off

Interactive chats are persistent by default. To keep a chat out of native
session history, pass `session="ephemeral"` in `SessionRequest` with a
[supported CLI version](../session-contract.md#interactive-sessions). Choose
the approval mode at open. Ephemeral chat cannot resume, set a title or
change approval modes. The app manages its own transcript in either case.

For a persistent chat, save the native UUID from
`SessionState.native_session_id` alongside the provider, workspace, store
and the app's authorization for that chat.
Use the same account, workspace and store on resume. Pass the saved UUID
in `SessionRequest.resume_session_id`, or accept an authorized ID the
user supplies from the native CLI. A fresh Codex thread can report an ID
before its first turn creates a saved rollout. For a new Codex chat,
wait for `TurnFinished.outcome == "completed"` before offering Resume.
If `SessionFinished.result.error.code` is `session_not_found` on resume,
show that the native history is unavailable and offer to start a new chat.
Keep the app's transcript available. The SDK has no history listing or
transcript restore. On a successful resume, show the app's stored
transcript or identify the session that continued. Inline selections
as text. The SDK accepts text messages and has no attachment input.

Pass `title` when opening or use `set_title()` between turns if the CLI
supports it. A resumed Claude session may have an unknown title.
The core holds one library writer claim per OS user, provider store and
native ID until cleanup. On `session_busy`, close the other writer
before retrying. Codex also enforces its native writer lock. Claude's
check is advisory, so close the app session before opening it in the
terminal and close the terminal session before reopening it in the app.

Linux writer claims live at `<account-home>/.agent-subprocess/claims`, with
0700 directories and empty 0600 files. The OS account database selects the home;
`HOME` and XDG overrides do not move claims. Unsafe ownership, writable home
ancestry or symlinks cause `core_error`; stop operations before repairing them.
For upgrade or rollback from the old Linux layout (0.5.0 and 0.5.1), stop all
library operations for the account, including fresh interactive sessions,
then switch all callers together. No lock transfer is needed; native IDs and
provider stores are unchanged. NFS homes require trusted administration and
working `flock`, with no cross-host guarantee.
[Claim validation and recovery](../protocol.md#session-writer-claims)

Use the native resume command with the ID to hand off a persistent session.
Close the current writer before opening the other app. A Claude TUI handoff
requires accepting workspace trust before continuing the conversation.
[macOS checks](../verification.md#interactive-release-evidence)
and [Linux and Windows checks](../verification.md#interactive-rows-on-linux-and-windows-2026-12-18)
[Titles and handoff contract](../session-contract.md#closing-titles-and-resume)
