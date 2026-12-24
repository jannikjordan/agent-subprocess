# App tool support

Provider and platform qualification for app-owned tools.

## App tool runs

- Claude's `app_tools` route uses fresh ephemeral print mode with stream JSON on stdin
  and stdout.
- The core starts the app MCP servers and registers each as an `sdk` server.
- Claude reaches them through `mcp_message` requests on the CLI control channel.
- The app supplies an exact tool allowlist per server.
- The optional native allowlist accepts `Read`, `Grep` and `Glob` and defaults to empty.

The Claude route is available on macOS arm64, Linux x86-64 and Windows x64 and has the
same code on every platform. Elsewhere it returns `unsupported_setting` before launch until its
[live rows](../evidence/tools-and-images.md#claude-app-tools) pass on that platform. Codex
has no app tools route.

| Request | Run inventory flag | Interactive inventory flag |
| --- | --- | --- |
| Named servers via `AppToolsServers` | `app_tools_multi_server`, available on macOS arm64, Linux x86-64 and Windows x64 | `app_tools_multi_server`, available on macOS arm64, Linux x86-64 and Windows x64 |
| App system prompt via `system_prompt` | `app_tools_system_prompt`, available on macOS arm64, Linux x86-64 and Windows x64 | `app_tools_system_prompt`, available on macOS arm64, Linux x86-64 and Windows x64 |

- The base profile requires Claude Code 2.1.354 or newer on macOS and 2.1.353 or newer
  on Linux and Windows.
- Both additions require 2.1.357 or newer.
- Every other OS and architecture needs its own [live
  evidence](../evidence/tools-and-images.md#claude-app-tools) per operation first.
- Before opening the route, pass the flag in `selected` to `feature_status` with
  `permissions="app_tools"` and `session="ephemeral"`.

- The launch uses `--restricted`, strict MCP configuration, empty setting sources and
  explicit settings for disabling hooks, connectors, fast mode and auto memory.
- A Haiku spike on Claude Code 2.1.353 observed `--safe-mode` suppressing the app
  server.
- The app launch omits that flag.
- Managed (admin) settings, including managed hooks, apply as in the CLI and run outside
  the relay.
- If the CLI reports that a managed setting blocks its MCP launch, the run fails with
  `managed_mcp_conflict`, `mcp_sideload_disabled` or `mcp_server_filtered`.

- With `system_prompt`, the launch adds `--system-prompt-file` and the path of a private
  temporary file.
- The CLI documents the flag, but its help names it only in prose.
- The core therefore looks for the declared `--system-prompt` option.
- A CLI without the file flag exits on the unknown option.
- Nothing at runtime notices a CLI that accepts the flag and ignores it: Claude reports
  no system prompt that the core could check.
- Only the [live rows](../evidence/tools-and-images.md#claude-app-tools) prove that the
  text takes effect.

- The prompt waits for a completed MCP handshake through the core and a connected
  `mcp_status` reply with the exact tool list for every server.
- The core also polls during the turn.
- `system/init` supplies the full inventory and effective mode.
- See the [permission boundary](app-tools.md#app-tools).

The core stops every app server and its process group when the run ends. If the
core itself is killed, the operating system decides what remains:

| Platform | After the core is killed |
| --- | --- |
| Windows | The job object ends the app server and its descendants. |
| Linux | The parent-death signal kills the app server. Its descendants can remain. |
| macOS | Nothing is killed. The app server sees its stdin close. A server that ignores EOF remains, and so can its descendants. |

Let the app server exit when stdin closes.

A killed core also leaves the private system prompt file in the temporary
directory. Only the worker account can read it.

## Run tool inventory

- Claude `app_tools` runs report MCP inventory from `mcp_status` before the prompt.
- Native tools become known at `system/init`.
- Other Claude runs use the inventory in `system/init` for reporting only, just after
  the prompt.
- The inventory includes only names, server status, provenance and known tool lists.

Codex run adapters currently have no MCP inventory RPC. The SDK reports
inventory as unavailable for Codex and for Claude runs without usable
metadata. An observed empty inventory is represented by empty lists.
