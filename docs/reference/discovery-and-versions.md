# Discovery and versions

Binary discovery, model selection and compatibility probes.

## Binary discovery

The default client searches absolute PATH entries first, then known
locations for native installers and package managers. It uses the first
compatible binary. Set an absolute `executables` override to select a specific
installation.

| OS | Known layouts |
| --- | --- |
| macOS (Apple Silicon) | Native user installs, Homebrew, standard npm prefixes, common binary directories, and known Codex desktop application bundles |
| Linux | Native user installs, Linuxbrew, standard npm prefixes and standard system and user binary locations |
| Windows | Native installer locations, WinGet links and recognized packages, and native payloads under standard npm prefixes |

From version 0.5.1, macOS cores and wheels cover Apple Silicon only. On
Intel macOS, the core no longer discovers native Codex binaries from the
npm package. With a source-built core, use an absolute `executables`
override to select the binary.

The full Codex CLI provides `codex app-server` for account probes and
interactive sessions.
[Interactive sessions](chat-sessions.md#interactive-sessions)

[Codex installation](https://learn.chatgpt.com/docs/cli)
[Claude Code installation](https://code.claude.com/docs/en/setup)

## Windows setup

- Use the native `codex.exe` or `claude.exe` from the provider.
- If the CLI was installed using a command shim, point the client at the native
  executable with the `executables` setting.
- The process runner uses Win32 Job Objects for cancellation and cleanup, and requires
  the default Python Proactor event loop.
- Hosted or embedded applications using a Selector event loop can run the library in a
  dedicated worker process.
- If the Python host has no console, the SDK starts the core without opening one.

- Codex's elevated Windows sandbox can fail to start shell commands when Codex runs
  inside an SSH session: its command runner does not connect and the command times out.
- `codex exec` and a direct App Server client fail the same way without this library.
- Run tool turns from a signed-in desktop session.
- [Evidence](../evidence/usage.md#run-usage-qualification)

Restricted Claude runs can use a shared temporary base with grants to
other accounts if those grants cannot replace entries or change permissions.

[Codex release binaries](https://github.com/openai/codex/releases)
[Claude Code setup on Windows](https://code.claude.com/docs/en/setup#setup-on-windows)
[Python subprocess support](https://docs.python.org/3/library/asyncio-subprocess.html)

The Corduno reference app has separate runtime evidence for older versions.
[Corduno provider evidence](https://github.com/getcorduno/documentation/blob/59f041cd0061105c63e58772fa54e1b0d82bbb71/evidence/providers.md)

## Model catalog

- Run inventory can ask the installed CLIs for their picker entries without a prompt.
- The core names each entry from the shape of its ID. No model table or version is
  built in. [Entry rules](../protocol/inventory.md#model-catalog-extensions)
- Claude entries use the CLI's resolved ID when it supplies one, else its selector.
- The current catalog replies omit numeric context windows.

- Observed on macOS, Codex CLI `0.179.0` returned nine visible entries through App
  Server's stdio `model/list`.
- Claude Code `2.1.353` returned five entries from the `initialize` response of a
  restricted ephemeral stream-JSON process started with Haiku and no prompt.
- Inventory through the SDK and a configured `luna` run at low effort also passed on
  macOS, Linux and Windows.
- [Evidence](../evidence/output.md#model-catalog-qualification)

### Family selectors

- A bare lowercase word such as `luna` selects a Codex family in runs and chats.
- The core checks the newest numeric version against the CLI's order and validates any
  explicit effort. Configured runs and chats also verify the effective thread model
  before sending the prompt.
- Catalog contents depend on the worker's CLI and account.
- Restricted Codex runs use `codex exec --json`, whose answer events are completed
  snapshots.
- Configured runs and [chat](chat-sessions.md#interactive-compatibility) can
  stream deltas.
- See [configured runs](../guides/configured-runs.md) and the [integration
  guide](../guides/model-catalog.md#model-catalog-and-family-selectors).

## Compatibility checks

### Version checks

Before the account check and the prompt, each operation probes the binary:

Restricted runs check CLI help. Inventory reads `--version` after its other checks.

| Probe | Deadline | Unusable output |
| --- | --- | --- |
| Inventory | At most 5 seconds | `ProviderInfo.version` is null for timeout or unrecognized banner |
| Configured runs and ephemeral chat | Remaining operation or startup deadline, including CLI startup | `unsupported_setting` for unusable output or below floor |

Inventory accepts prerelease and build suffixes. Required version checks preserve timeout, cancellation and launch errors. A slow launch is outside the five-second inventory budget.

Optional inventory evaluates configured floors from the same metadata reply, even when missing, without another probe. Successful version output is shared by full command arguments within one operation.

A failed probe is never cached for later required checks. Only the `max_turns` check reuses it so inventory does not probe twice. Ephemeral chat checks version before opening a session.

[Minimum versions and banner requirements](chat-sessions.md#interactive-sessions)

### Option checks

- Every option the operation is about to pass must be declared in the `Options:`
  block of the matching `--help` output. An option that is only mentioned in a
  description does not count. Help is read from stdout, up to 256 KiB.
- A candidate that fails returns `unsupported_setting`, naming the missing
  options. Without an override, discovery tries the next candidate.
- Results are not cached across operations.

`ProviderInfo.compatible` means the account check and a `prompt_only` run can
be launched. A run also checks the options of its own profile, model and
effort. If only the usage read needs a missing option, usage is `unavailable`.

## What this does not detect

- Permissions are set through CLI flags and configuration that the installed CLI is
  trusted to honour.
- `codex exec` runs with `--strict-config`, which rejects unknown top-level and
  `features.*` settings, not unknown nested settings such as those under
  `permissions.*`.
- A future CLI that silently ignores a renamed nested setting, or changes what a flag or
  setting means, is not detected yet.
- Claude Code ignores unknown `--settings` keys.
- Administrator-managed configuration, including its hooks, is trusted and is the
  administrator's responsibility.

- The library refuses `workspace_read` on Windows and Linux before inference ("Workspace
  reads require macOS.").
- The `prompt_only` runner supports both.
- Use `Prompt.from_file(...)` on either OS to send the contents of a trusted task file.
- Live inference checks cover the [verified
  routes](structured-output.md#provider-schema-support) on macOS, Linux x64 and Windows 11.
- Separate fixture runs check OS-specific startup, pipes and process cleanup.

## Model, permissions and metadata

- The wrapper forwards model and effort.
- `actual_model` is present when the provider reports it.
- The tested Codex transport omitted it.
- Missing login, exhausted usage and an unsupported model are separate outcomes when the
  adapter can recognize them.
- Account and extra-usage settings stay with the provider CLI and the account owner.

- The child inherits a small set of process environment variables, and the
  [account folder](#account-folder).
- Use a dedicated trusted host with trusted system and administrator configuration.
- Managed configuration can take precedence over CLI options.
- For separate users or untrusted workloads, apply an independent OS or container
  boundary and validate it before sharing the worker.

## Account folder

`CLAUDE_CONFIG_DIR` and `CODEX_HOME` name the folder that holds an account's
login, settings and sessions. Every call reads them from your app's environment
when it starts: sign-in, sign-out, status, the inventory, runs and chats.

- Unset means the CLI's default folder under the home directory. For Claude Code
  the library then adds no variable.
- An empty value counts as unset for sign-in, status, the inventory, restricted
  runs and chats. Configured runs and [workspace trust](workspace-trust.md)
  refuse it.
- A relative folder counts from the working directory of your app.
- Restricted runs and chats give the CLI the folder as sign-in does: an absolute
  path with links followed. A configured run refuses a relative folder or a link.
- Restricted runs, sign-in and status refuse a folder that is not valid Unicode
  or cannot be resolved. Chats and configured runs refuse a `CODEX_HOME`
  that is not valid Unicode. A Codex folder must exist, Claude Code creates
  its own.
- With a variable set, a restricted run or check needs the CLI to report the
  folder: Claude Code as `configDirectory`, Codex as `codexHome`. It fails if the
  CLI reports another folder or none, and no prompt is sent.
- The flags that restrict a run are the same with any folder. Files in the folder
  count as the files of the default folder do.
- The MCP servers of [app tools](app-tools.md) do not get the variables.

With `CLAUDE_CONFIG_DIR` set, Claude Code keeps its state file `.claude.json`
inside the folder, without it in the home directory. The
[usage guard](usage-guard.md) reads it there.

## List providers and usage

`await Client().list_providers()` returns one `ProviderInfo` per provider.
Each entry describes the detected executable, its version, whether the
CLI is compatible, sign-in status, and the plan when available.

- `features` includes `output_schema` and, for Claude, `answer_deltas` when the
  displayed executable has the required help for the verified fresh ephemeral
  `prompt_only` route.
- Claude also lists `reports` when the selected executable meets the help checks for the
  verified macOS route.
- Codex inventory omits `reports` because its instruction key requires inference to
  verify.
- Use `feature_status()` for static Codex report eligibility, then let launch perform
  the deferred checks.
- Interactive discovery can select another compatible installation.
- A direct run checks the installation it selects.

```python
async def show_providers(client):
    for provider in await client.list_providers(include_usage=True):
        print(provider.provider, provider.version, provider.auth_status)
        for window in provider.limits:
            reset = window.resets_at.isoformat() if window.resets_at else None
            print(window.kind, window.used_percent, reset)
```

- Usage is opt-in.
- `limits` contains reported session or weekly windows, with usage as a percentage and a
  UTC reset time when supplied.
- A reported zero is a real reading.
- Use `usage_status` to distinguish a skipped check from unavailable quota data.
- A signed-in account can have unavailable limits.

- Codex uses App Server's `account/rateLimits/read`.
- Claude uses a read-only `get_usage` control request when supported.
- These checks can contact provider status services.
- They start no inference session and expose no account email, account ID or raw status
  response.

[Codex rate limits](https://learn.chatgpt.com/docs/app-server#6-rate-limits-chatgpt)
[Claude usage control](https://github.com/anthropics/claude-agent-sdk-typescript/blob/main/CHANGELOG.md#03169)

### Provider inventory

- Use `await client.list_providers(include_usage=False, deadline_seconds=15)` to inspect
  availability without a prompt.
- The result contains `ProviderInfo` entries for both providers, including missing or
  incompatible CLIs.
- Inspect `auth_status` and `error` to decide what the user should do next.
- Ask for usage explicitly to get `RateLimitWindow` entries where reported.
- The `output_schema` feature describes the selected executable's verified fresh
  ephemeral `prompt_only` run.
- See [provider inventory](#list-providers-and-usage).

- `info.feature_status(permissions="prompt_only", session="ephemeral", resume=False,
  selected=())` returns an immutable tuple of `FeatureStatus` records for
  `output_schema`, `reports` and `answer_deltas`, in that order.
- Each record has `name`, `available`, `code`, `message`, `minimum_version` and
  `deferred_checks`.
- Each query checks one feature with any `selected` features against the same packaged
  rules as preflight.
- It starts no process.
- Availability describes static eligibility in this build.
- Installation, capability, account, workspace and runtime checks remain deferred to the
  core.
- This projection does not use or change the inventory's flat positive `features` tuple
  and cannot authorize a run.
- Codex reports defer the `developer_instructions` check until launch.
- Interactive discovery and future run options are outside this projection.
