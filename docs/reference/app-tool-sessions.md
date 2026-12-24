# App tool sessions

App-owned tools in chat and provider tool inventory.

## App tools in interactive sessions

### Session request

- Use `SessionRequest(permissions="app_tools", session="ephemeral", app_tools=...)` with
  Claude and the same server configuration as the run profile.
- Omit workspace trust, approval, environment passthrough, title, resume and native tool
  settings.
- The session reports `approval_mode="ask"` and emits no approval requests.
- App servers live across turns, and a `system_prompt` applies to every turn.
- Check `feature_status(operation="interactive", permissions="app_tools",
  session="ephemeral")` on the worker's Claude inventory before opening.
- The profile is available on macOS arm64, Linux x86-64 and Windows x64.
- Every other OS and architecture needs its own [passing live session
  checks](../evidence/tools-and-images.md#claude-app-tool-sessions) first.

### Permission boundary

- The core forwards only allowlisted app tools.
- Built-in tools are switched off by CLI flags and confirmed absent in `init`, just
  after each prompt.
- Any deviation stops the CLI.
- A CLI that ignores its flags could act before the core detects it.
- Managed (admin) settings, including managed hooks, apply as in the CLI and run outside
  the relay.

### Startup checks

- Before releasing the first prompt, the core checks the subscription and credential
  store, completes both MCP handshakes and checks the connected tool inventory.
- The inventory stays fixed for the session.
- A call needs an unused tool-use ID registered for that server and tool in the current
  turn after a valid `system/init`.
- A refusal returns an MCP error to Claude.
- The core drops late replies and refuses calls it can attribute to earlier turns.

A delayed record that names no earlier prompt, message, call or result cannot be told apart from the open turn, so its call can reach the app once, for an allowlisted tool only.

### Interrupt and cancellation

- An interrupt revokes the turn's app calls and lets the session take a new turn after
  Claude acknowledges the interrupt and finishes the old turn.
- An interrupt before the turn starts can end that turn as `failed`.
- The interrupted prompt stays in Claude's conversation, so a later turn can still act
  on it and call allowlisted tools.
- Open a new session to rule that out.
- The core drops calls it has not started writing to the server.
- It completes a started write and sends MCP cancellation for an interrupted turn.
- Close, cancel and terminal failure instead close the pipe and stop the app server.
- An app action already handed over may still finish.
- On Windows, a write already handed to the operating system can still arrive.
- The app authorizes each call, validates arguments and owns idempotency.

### Session events and failures

- `ToolCall` events carry the unqualified tool name in `tool`, an opaque `call_id`,
  category `mcp`, and status `started`, `completed`, `failed` or `declined`.
- Arguments and results are absent.
- A server that cannot start fails the session with `provider_error` and reason
  `app_server_startup`.
- Loss of any server ends the session with `app_server_lost` and stops the remaining
  servers.
- An MCP timeout or a missing status report from Claude ends it with `app_mcp_timeout`.
- The core never restarts a server during the session.
- The [App tool support](app-tool-support.md#app-tool-runs) describes what can remain if
  the core itself is killed.

## Tool inventory

- Read `RunEvent.tool_inventory` on a `tool_inventory` event and
  `RunResult.tool_inventory` for the latest usable observation.
- The `ToolInventory` contains native tool names and typed `McpServer` entries with
  name, status, source and tool names.
- `None` means unavailable.
- An empty tuple means the provider reported an empty list.
- Claude `app_tools` runs report MCP inventory from `mcp_status` before the prompt, with
  `native_tools=None` until init.
- Other Claude runs use the inventory in `system/init` for reporting only, just after
  the prompt.
- An MCP server can also have unknown provenance or tool names.
