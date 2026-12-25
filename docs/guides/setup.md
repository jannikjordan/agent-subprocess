# Set up a worker

Prepare the library, the provider CLI and trusted application settings.

Run the [offline example](../../examples/python/analysis_job/README.md) to see a
complete request before connecting your own script, local web app or job
worker. These examples use the [public Python API](../reference/requests.md#request).
Follow the [personal-use scope](#personal-use) for
subscription-backed runs.

## Personal use

- Subscription-backed runs are for personal, non-commercial automation.
- Use your own account and documented CLI interfaces for runs or chat.
- ⚠️ Keep customer data out of both.
- ⚠️ Provider terms prohibit sharing subscriptions or credentials, including routing others' requests through your account.

[Codex CLI docs](https://learn.chatgpt.com/docs/non-interactive-mode) ·
[Claude Code CLI docs](https://code.claude.com/docs/en/headless) ·
[OpenAI terms](https://openai.com/policies/eu-terms-of-use/) ·
[Anthropic terms](https://www.anthropic.com/legal/consumer-terms)

## Set up the worker

1. Install the library with its core: the
   [platform wheel](../guides/install-and-pin.md#install-a-release-wheel), or a
   [source install](../guides/install-and-pin.md#install-from-source) with
   `AGENT_SUBPROCESS_CORE_PATH` set by your deployment.
2. Use a supported host with an official CLI authorized for the workload.
3. Check OS, permission profile and scope of checks in the [compatibility record](../reference/support-table.md#feature-support).
4. On Windows, install the native executable and use Python's default Proactor event loop.
5. Resolve provider, model, effort, deadline and workspace from trusted app settings.
6. Validate model and provider against the app's allowlist and paths against the job's configured root.

### Choose a prompt source

| Task | API |
| --- | --- |
| Inline instructions | `Prompt.text(...)` |
| Load trusted file in Python and send contents as starting prompt | `Prompt.from_file(...)` |
| CLI opens file relative to cwd | `Prompt.text("Read task.md and follow its instructions.")` with `workspace_read` |

Python-side file loading uses the application's own permissions.

## Install the provider CLI

1. Call `list_providers(operation="auth")`.
2. Check `ProviderInfo.installer` separately from CLI detection. A missing CLI can have an available installer.
3. Show provider and `installer.source` before asking for confirmation.
4. After confirmation, call `await client.install_cli(provider)` on a supported host.

Older cores may omit installer availability.

| Host | Installation |
| --- | --- |
| Linux x86-64, macOS arm64, Windows | Official installer as worker's OS user |
| Intel macOS | Manual setup at `installer.setup_url` |

On Windows, run the worker without elevation. Codex uses PowerShell with `-ExecutionPolicy ByPass`
for that process only, so tell the user before asking. Claude Code adds no `PATH` entry: to run it
in a terminal, add `%USERPROFILE%\.local\bin` to the user `PATH`.
[Windows details](../reference/installers.md#windows-installers)

If `installer.reason` or the install error reason is `package_managed_installation`,
direct the user to the existing package manager. Update custom executable
overrides externally or change the path in the client.

### Installation errors

| Error | What happened |
| --- | --- |
| `installer_no_change` | Destination absent or binary content unchanged |
| `installer_selection_mismatch` | Destination changed and verified; discovery selects another CLI or none |

For a mismatch, use `result.destination.executable` as an explicit override if the user wants that installation.
Recheck inventory after failure, timeout or cancellation before retrying.

[Installer details](../reference/installers.md#official-cli-installers)

## Update a provider CLI

1. Call `check = await client.check_cli_update(provider)`.
2. If `check.update_available`, show both versions and ask for confirmation.
3. After confirmation, call `await client.update_cli(provider)`.

A `check.reason` of `package_managed_installation` means the user updates with that package
manager. [Update details](../reference/installers.md#check-and-update-a-cli)

## Next steps

- [Sign in](sign-in.md)
- [Choose a model](model-catalog.md)
- [Run one prompt](one-shot.md)
- [Stream a response](streaming.md)
- [Embed a chat](chat.md)
- [Connect a job queue](job-queue.md)
- [Use your own CLI setup](configured-runs.md)
