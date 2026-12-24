# App tools and tool inventory

Implement the app-owned MCP tool profile and tool inventory on the wire.

```jsonl
{"type":"run","run_id":"synthetic","provider":"claude","cwd":"/w","prompt":"Fixture","permissions":"app_tools","deadline_seconds":1,"app_tools":{"command":"/synthetic/server","allowed_tools":["ping"]}}
```

| Feature bit | Field | Limit or scope |
| --- | --- | --- |
| `app_tools` | `app_tools` | 64 KiB serialized; ephemeral Claude runs |
| `app_tools_multi_server` | `app_tools.servers` | Ordered server configurations |
| `app_tools_system_prompt` | `system_prompt` | 1 byte to 16 KiB UTF-8 |
| `interactive_app_tools` | `open_session` with `app_tools` | Requires `interactive` and `interactive_ephemeral` |
| `tool_inventory` | `tool_inventory: true` | Run event and optional result inventory |

- A core that implements the app profile advertises `app_tools` in `hello.features`.
- Require it before sending a run with `permissions: "app_tools"` and `app_tools: {command, args, allowed_tools, native_tools}`.
- The latter two lists refer to the unqualified app MCP tool names and exact native tool
  names respectively.
- `args` and the native list default to empty.
- The serialized `app_tools` value can take up to 64 KiB.
- A run with the removed `host_policy_attested` field fails with `unsupported_setting`.
- The profile accepts ephemeral Claude runs only.

## Named servers

- With `app_tools_multi_server` in hello, the alternative payload is `app_tools: {servers: [[name, server_config], ...], native_tools?}`.
- The array preserves startup order.
- The top-level native allowlist applies only to runs.
- Each server config supplies its own command, args and tool allowlist.
- Run and interactive inventory report a separate `app_tools_multi_server` eligibility
  entry.

## System prompt

- With `app_tools_system_prompt` in hello, `run` and `open_session` accept
  `system_prompt` beside `app_tools`: 1 byte to 16 KiB of UTF-8 text that is not blank
  and contains no NUL.
- A malformed value returns `invalid_request`.
- Any other permission profile returns `unsupported_setting`.
- The field replaces Claude's default system prompt, and no frame repeats it.
- Run and interactive inventory report a separate `app_tools_system_prompt` eligibility
  entry.

## Tool events

- The core starts the named MCP servers itself and relays authorized calls over Claude's
  control channel.
- It checks same-process `initialize` and `mcp_status` replies and the MCP handshake
  before writing the user frame.
- The profile opts into `event(kind="app_tool")` with `app_tool: {name, call_id, phase, is_error?, server?}`.
- Result phases include `is_error`.
- Call and denial phases omit it.

## Interactive app-only sessions

- An interactive app-only session requires `interactive_app_tools` in hello, plus
  `interactive` and `interactive_ephemeral`.
- The feature bit describes the wire contract.
- The worker's live evidence and runtime checks determine whether the request can start.
- Send `provider: "claude"`, `permissions: "app_tools"`, `session: "ephemeral"` and
  `app_tools: {command, args, allowed_tools}` on `open_session`.
- The model, effort, executable, startup timeout, turn deadline and idle close timeout
  are optional.
- Omit trust, approval, environment, title, resume and native tool fields.
- An unavailable route or incompatible setting returns `unsupported_setting`.
- A malformed app configuration returns `invalid_request`.
- Worker permissions, subscription checks and inconsistent provider records can end the
  session with `permission_denied`, `subscription_required` and `protocol_error`,
  respectively.

## Session event data

- App-only sessions emit `tool_call` on the turn with `data: {call_id, category: "mcp", tool, status}`.
- The name is unqualified and the status is `started`, `completed`, `failed` or
  `declined`.
- Session state reports `approval_mode: "ask"`.
- No approval frames are emitted.
- The run `app_tool` event and the session `tool_call` event include `server` for named configurations.
- The single `AppToolsConfig` form omits it and registers its server as `app`.
- An interactive provider inventory reports the eligibility of this profile in
  `feature_checks.interactive.app_tools` with `problem` and `minimum_version`.
- Run eligibility lives separately in `feature_checks.run.app_tools`.

## Tool inventory

- When hello lists `tool_inventory`, the SDK sends `tool_inventory: true` to receive
  `event(kind="tool_inventory")`.
- The event's `tool_inventory` object carries `native_tools` and `mcp_servers`.
- Each server has `name`, `status`, `source` and `tools`.
- An unknown native or server tool list or unknown source is `null`.
- The latest usable observation is available on the result when known and requested.
- An absent result member means unavailable.
- The SDK can use an older core with the inventory unavailable.
- Claude `app_tools` runs report MCP inventory from `mcp_status` before the prompt.
- Other Claude runs use the inventory in `system/init` for reporting only, just after
  the prompt.
- `app_tool` and `tool_inventory` events use the ordinary run event sequence and truncation rules.
