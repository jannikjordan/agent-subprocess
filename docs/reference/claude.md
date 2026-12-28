# Claude

How the core launches Claude Code and checks its permissions.

## Claude Code

Print mode takes text input, `--model` and `--effort`. Available effort levels depend on model and CLI version. Inspect the final `result` event alongside the process exit status.

### Restricted profiles
- In `prompt_only` and `workspace_read`, Claude starts in safe and restricted modes with
  MCP and approval prompts disabled.
- The adapter checks the capability report at session startup.
- With Claude Code 2.1.351 (2026-12-18), `--restricted` also skipped `CLAUDE.md`.
- When a clean run needs instructions from a trusted file, include them in the request
  prompt.

| Profile | Native tools |
| --- | --- |
| `prompt_only` | No built-in tools |
| `workspace_read` | `Read`, `Glob`, `Grep` within the working directory |

- The live fixture read returned only the approved workspace marker and a fixture
  project hook did not run.
- The live CLI reported `claude-haiku-5-5` for the `haiku` alias.

### Interactive launch and events

- Stream-json output can contain `keep_alive` lines, which both decoders
  ignore.
- Interactive `user_cli` sessions use `--print` with `stream-json` for both
  input and output, `--include-partial-messages`, and the selected
  `--permission-mode`. The core routes approvals over stdio with
  `--permission-prompts host --permission-prompt-tool stdio`.
  The CLI loads normal settings and workspace configuration.
- In interactive sessions, Claude ends an interrupted turn with
  `aborted_streaming` during text generation or `aborted_tools` during tool
  execution. Both map to `interrupted`.
  [Claude Agent SDK result fields](https://code.claude.com/docs/en/agent-sdk/typescript#sdkresultmessage)
- Chats follow sub-agents from `local_agent` task records. Their approvals reach the app; see [sub-agents](chat-events.md#sub-agents).
- With `sub_agents`, Claude runs with `--forward-subagent-text` and without `Workflow`; `False` also removes `Agent`. See [watching sub-agents](chat-events.md#watching-sub-agents).

### Text that starts with "/"

Claude reads such text as a command.

- In interactive `user_cli` sessions and configured runs, commands run as in the
  CLI, with the user's setup. ⚠️ Treat text sent there as trusted input.
- `/clear` in a `user_cli` chat works as in the CLI. The chat goes on in a new
  native session and sends a second `SessionState` with the new
  `native_session_id`. Save that ID to resume the chat.
- Nothing of the old session counts after it: its approval cards end, its
  sub-agents can no longer ask or report, and a turn Claude started itself ends
  as `interrupted`.
- Its open tool calls end as `failed` under the `turn_id` that started them, also
  after that turn's end. They are marked `truncated` when some calls were beyond
  the tracking limit and get no end.
- Nothing of the new session shows before it is attested and claimed. Until then
  the result of a chat that ends has no `native_session_id`.
- The chat follows a new ID only when Claude names your `/clear` message in its
  reset. Any other change of ID ends the chat.
- The new ID is claimed before the old one is released. If another writer holds
  it, the chat ends with `session_busy`.
- When Claude does not run the command here, the run or turn fails with
  `invalid_request`. The model did not see the text.
- A chat stays usable. Answer text sent before the refusal cannot be taken back.
  Restricted routes refuse known commands this way.
- The core reads Claude's structured mark, not its sentence. A CLI without the
  mark behaves as before.
- An unknown command name reaches the model. The library never changes the
  prompt, so put a word before the slash to send a known name as text.
- Codex takes such text as plain text.

### Retention

| Session | Native flags |
| --- | --- |
| Ephemeral | `--no-session-persistence` |
| Persistent | Omit `--no-session-persistence`, add `--system-prompt-snapshot off` |
| Resume | Add `--resume <id>` with the same restrictions |

Each persistent turn uses the system prompt of its own launch.

- Claude finds a session from any project directory and emits no record naming the
  original directory before the prompt, so the library does not check the workspace of a
  resumed session.
- An unknown ID gives one `result` record with `No conversation found with session ID`.
- Leave login with the official binary. For hosted use, check the intended
  authentication and deployment model against Anthropic's terms.

[Programmatic Claude Code](https://code.claude.com/docs/en/headless)
[CLI reference](https://code.claude.com/docs/en/cli-reference)
[Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance)
