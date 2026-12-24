# App tools

Configure app-owned MCP servers for Claude runs.

The Claude app tools profile is available on macOS arm64, Linux x86-64 and Windows x64.
Other platforms refuse it until their [live rows](../evidence/tools-and-images.md#claude-app-tools) pass.

### Run profile

- `permissions="app_tools"` selects a fresh ephemeral Claude run with app-owned stdio
  MCP servers.
- An `AppToolsConfig` registers one server named `app`.
- Supply an absolute worker-local executable, literal argv and 1-32 unique app tool
  names matching `[a-z][a-z0-9_]{0,63}`.
- The config accepts at most 64 arguments and 8 KiB of UTF-8 across the command,
  arguments and tool names, measured before JSON escaping.
- The optional native allowlist accepts only distinct `Read`, `Grep` and `Glob`.
- These tools can read paths accessible to the worker, including absolute paths and
  symlink targets.
- Apply OS-level confinement where the app needs a filesystem boundary.
- The profile supports usage and SDK-local tags.

### Named servers

- Use `AppToolsServers({"catalog": catalog, "lookup": lookup})` to name 1-8 servers,
  each configured with an `AppToolsConfig`.
- Names contain 1-32 lowercase ASCII letters or digits, with optional single hyphens or
  underscores between them.
- Claude Code reserves `workspace`, `claude-in-chrome` and `computer-use` ([MCP
  reference](https://code.claude.com/docs/en/mcp)), and `widgets` in cloud sessions and
  on self-hosted runners ([changelog](https://code.claude.com/docs/en/changelog)).
- A request with one of these names returns `invalid_request`.
- The 8 KiB budget applies across all servers and counts the server name once per server
  and once per allowed tool.
- Set the native read allowlist on the wrapper for a run.
- Leave each nested `native_tools` empty.
- Named servers are available on macOS arm64, Linux x86-64 and Windows x64 with Claude
  Code 2.1.357 or newer.
- Check them with `feature_status(..., selected=("app_tools_multi_server",))`, which
  returns this entry after the one for the profile.

### System prompt

- Set `system_prompt` on the request to give Claude the app's own instructions.
- It works with both server configurations and only with `permissions="app_tools"`;
  other profiles refuse it with `unsupported_setting`.
- Supply 1 byte to 16 KiB of UTF-8 text.
- Blank text and NUL characters return `invalid_request`.

- The text replaces Claude's default system prompt. The CLI still adds a
  line of its own that identifies the agent, and managed settings still apply.
- The core writes the text to a private temporary file that only the worker
  account can access and passes its path with `--system-prompt-file`. It
  removes the file after Claude exits.
- The text stays out of the process arguments, events, errors and `repr`.
  The model reads it and can repeat it in an answer, so keep secrets out.
- Claude Code treats a line containing only
  `__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__` as a cache marker
  ([CLI reference](https://code.claude.com/docs/en/cli-reference)).

- The prompt is guidance for the model.
- The tool allowlists and the app's own checks remain the permission boundary.
- Check availability with `feature_status(..., selected=("app_tools_system_prompt",))`.
- It is available on the same platforms and from the same version as named servers.
- A request with named servers and a system prompt needs both.

The core guarantees this boundary:

- The core forwards only allowlisted app tools.
- Built-in tools are switched off by CLI flags and confirmed absent in
  `init`, just after the prompt; any deviation stops the CLI. Selected
  native read tools are the explicit exception.
- Managed (admin) settings, including managed hooks, apply as in the CLI and
  run outside the relay.

Two limits remain. A CLI that ignores its flags could act before the core
detects it. An app action already handed over may finish after a cancel.

### MCP startup

- The core starts each app server in the restricted environment used for CLI launches,
  completes its MCP handshake and reads its tool list once.
- A server that does not start or lacks an allowlisted tool ends the run with
  `app_server_startup` before Claude starts.
- Claude sees only the allowlisted definitions.
- The list stays fixed for the run: change notices are ignored, and server requests such
  as sampling, roots and elicitation are refused.

### Account and permission checks

- The core checks subscription authentication and the credential store before the
  launch, and the store again before the prompt.
- The prompt also waits until Claude has completed its MCP handshake with the core and
  `mcp_status` shows every requested server connected with exactly its requested tools.
- An incomplete inventory can finish within the shared startup deadline.
- On `system/init`, the core checks the complete tool inventory, server, `dontAsk` mode,
  workspace, subscription authentication, model, session ID and any reported explicit
  effort.
- It also refuses loaded skills and slash commands.
- Assistant output and tool calls require a valid init.

### Control messages

- Claude also sends records that only inform a user interface, such as status and
  lifecycle notices, before, during and after the turn.
- The core ignores them, including types it does not know, and publishes nothing about
  them.
- An unknown control request, a background task or a record of any type that names a
  different permission mode still ends the run.
- More than 65,536 ignored records end it too.
- `keep_alive` lines do not count toward that limit.

### Call authorization

- A call reaches the app only while the turn is open, between a valid init and the
  turn's result.
- Its tool-use ID must come from an earlier Claude record of the same turn, name the
  same tool and be unused.
- Any other call gets an MCP error and the turn continues.
- The core checks this again when it writes the first byte to the app server.
- From that byte on, the call counts as handed over.
- When Claude withdraws a call, the core drops it if the app has seen nothing of it.
- Otherwise the core finishes writing it and sends `notifications/cancelled`.
- Claude's final answer, cancellation, timeout and failure end all writes to the app.
- They drop the waiting calls, and a partly written call is never completed.
- On Windows one exception remains: if the core already gave the last bytes of a call to
  the system, the call can still arrive.
- As on every run, a cancel that arrives after the core has settled the result does not
  change it.

### Server lifetime

- The app server has to run until Claude has finished, also after the final answer.
- If it exits, or sends a frame that is larger than 4 MiB or violates MCP, the run ends
  with `app_server_lost`.
- If Claude failed first, the run reports Claude's failure.
- If Claude does not answer a status request within 30 seconds while the app servers
  still run, the run ends with `app_mcp_timeout`, even if its result has arrived.
- During a turn the core asks again 250 milliseconds after each reply, but not after the
  result, so it can miss a server change since the last reply.
- The core does not restart the server.
- A tool result can contain `text`, `image`, `audio`, `resource_link` and `resource`
  blocks with their required fields.
- These are all types of MCP 2025-11-25, and the core accepts them for every supported
  revision.
- Any other type violates MCP.
- The core discards a reply whose valid ID matches no open call.
- The allowlisted tool definitions together can also take up to 4 MiB.
- At most 32 calls can wait for one app server at a time, and at most 128 for all
  servers of a request together.
- The core refuses more.
- The run also fails if Claude reports success for a call the app did not complete.

The core sets no time limit for a single call. The run deadline or the
session's turn deadline ends it, or Claude's own
[tool time limit](https://code.claude.com/docs/en/mcp), about 28 hours by default.

The app still authorizes each call for its user and validates the arguments.
A cancelled or failed run can have committed an action. Use app-owned
idempotency before retrying.

### Run events

- App calls emit `app_tool` events with the unqualified name, call ID and `call`,
  `result` or `denied` phase.
- `call` means the core started to write the call to the app.
- `result` follows the server's reply, with `is_error=True` for a tool or protocol error
  or a cancelled call.
- `denied` means the core or Claude refused the call, or it was withdrawn before the app
  saw it.
- Native read calls use ordinary activity events.
- Events carry no tool arguments, results or provider diagnostics.

The provider guide lists [what can remain after a core kill](app-tool-support.md#app-tool-runs).
