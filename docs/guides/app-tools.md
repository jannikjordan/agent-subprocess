# Use app-owned tools

Expose only the app tools you authorize to Claude Code.

## Run with app-owned tools

1. Await `Client.list_providers(operation="run")` for the selected worker.
2. Check Claude's `feature_status(operation="run", permissions="app_tools")` before opening a run or granting app authority.

| Platform | Availability |
| --- | --- |
| macOS arm64, Linux x86-64, Windows x64 | ✅ |
| Other platforms | ❌ until [live checks](../evidence/tools-and-images.md#claude-app-tools) pass |

Transport support in the core handshake is independent of route availability.

### Server requirements

- The core starts the app server and forwards only listed tools.
- Supply an executable speaking MCP over stdio that exits when stdin closes.
- ⚠️ The server runs with worker rights. Authorize the user on every call.
- Pass an authorization reference in argv. Never pass a secret there, because other local processes can read argv.

After a cancel, no new call reaches the server. An action it already started
may still finish, so make actions idempotent. Managed (admin) Claude settings
apply as in the CLI.

This example assumes the application has a store of short-lived grants.

```python
from agent_subprocess import AppToolsConfig, Prompt, RunRequest

providers = await client.list_providers(operation="run")
claude = next(info for info in providers if info.provider == "claude")
profile, = claude.feature_status(operation="run", permissions="app_tools")
if profile.available:
    app_names = ("lookup",)
    grant = await grants.create(caller=caller, allowed_tools=app_names)
    try:
        request = RunRequest(
            "claude", worker.workspace, Prompt.text("Look up the requested record."),
            permissions="app_tools", model="haiku",
            app_tools=AppToolsConfig(
                worker.server_executable, ("--run-ref", grant.reference),
                allowed_tools=app_names, native_tools=("Read",),
            ),
        )
        async with client.start(request) as run:
            async for event in run.events():
                if event.tool_inventory is not None:
                    show_inventory(event.tool_inventory)
                if event.app_tool is not None:
                    show_tool_status(event.app_tool)
            result = await run.wait()
    finally:
        await grants.revoke(grant)
```

### Choose native tools

- The example opts into `Read`. Use the default empty native list for an app-only inventory.
- The app server authorizes each lookup before effects.

[App tools contract](../reference/app-tools.md#app-tools) covers exact guarantees, limits and native read-tool reach.

### Show the loaded tools

| Source | Meaning or action |
| --- | --- |
| `result.tool_inventory` | Check before display |
| `None` | No usable provider inventory |
| `tool_inventory` event | Update display |
| Claude `app_tools` | MCP inventory before prompt |
| Other Claude runs | `system/init` inventory after prompt, reporting only |

## Open a session with app-owned tools

Check the interactive inventory for the worker that will run the session.
Use a fresh ephemeral Claude session with one stdio MCP server, or several
through `AppToolsServers`. The allowlists and grants apply for the whole
session.

```python
from agent_subprocess import AppToolsConfig, SessionRequest, ToolCall

providers = await client.list_providers(operation="interactive")
claude = next(info for info in providers if info.provider == "claude")
profile, = claude.feature_status(
    operation="interactive", permissions="app_tools", session="ephemeral",
)
if profile.available:
    app_names = ("lookup",)
    grant = await grants.create(caller=caller, allowed_tools=app_names)
    try:
        request = SessionRequest(
            "claude", worker.workspace, model="haiku",
            permissions="app_tools", session="ephemeral",
            app_tools=AppToolsConfig(
                worker.server_executable, ("--grant-ref", grant.reference),
                allowed_tools=app_names,
            ),
        )
        async with await client.open_session(request) as session:
            await session.send("Look up the requested record.")
            async for event in session.events():
                if isinstance(event, ToolCall):
                    show_tool_status(event.tool, event.call_id, event.status)
                elif event.kind == "turn_finished":
                    await session.close()
    finally:
        await grants.revoke(grant)
```

### Continue or close

- Send the next message after `turn_finished`.
- Close when the user leaves.

| Failure | Result |
| --- | --- |
| Invalid app tool settings | `RunSettingError`; no provider starts |
| Worker or provider failure | `SessionFinished` on stream |

[App-only session contract](../reference/app-tool-sessions.md#app-tools-in-interactive-sessions).
