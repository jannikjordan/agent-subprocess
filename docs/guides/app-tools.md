# Use app-owned tools

Expose only the app tools you authorize to Claude Code.

## Run with app-owned tools

Check the selected worker before opening a run or granting app authority.
Await `Client.list_providers(operation="run")` and inspect the Claude
entry's `feature_status(operation="run", permissions="app_tools")`. The
profile is available on macOS arm64, Linux x86-64 and Windows x64. Other platforms refuse it until their
[live rows](../verification.md#claude-app-tools) pass. The transport support in
the core handshake is independent of route availability.

The core starts the app server and forwards only the tools you list. Give
the server an executable that speaks MCP over stdio and exits when its stdin
closes. The server runs with the worker's rights, so it must check for each
call which user it acts for. Pass a reference to that authorization in argv,
never a secret, because other local processes can read argv.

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

The example opts into `Read`. Use the default empty native list for an
app-only inventory. The app server authorizes each lookup before effects.
See the [app tools contract](../session-contract.md#app-tools) for the exact
guarantee, its limits and the reach of native read tools.

For any run, check `result.tool_inventory` before displaying the loaded
tools. A value of `None` means the provider did not supply a usable
inventory. If streaming, update the display on each `tool_inventory` event.
Claude `app_tools` runs report MCP inventory before the prompt. Other
Claude runs use the inventory in `system/init` for reporting only, just
after the prompt.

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

For multi-turn chat, send the next message after `turn_finished` and close
when the user leaves. Invalid app tool settings raise `RunSettingError`
before the SDK launches the core. The stream delivers worker and provider
failures in `SessionFinished`. See the [app-only session contract](../session-contract.md#app-tools-in-interactive-sessions).
