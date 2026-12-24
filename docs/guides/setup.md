# Set up a worker

Prepare the library, the provider CLI and trusted application settings.

Run the [offline example](../../examples/python/analysis_job/README.md) to see a
complete request before connecting your own script, local web app or job
worker. These examples use the [public Python API](../session-contract.md).
Follow the [personal-use scope](#personal-use) for
subscription-backed runs.

## Personal use

The subscription-backed integration is for personal, non-commercial
automation. Sign in to the installed CLI with your own account and use its
documented interfaces for one-shot runs or interactive chat. Keep customer
data out of both. The providers' account terms prohibit sharing your
subscription or credentials, including routing other people's requests
through your account.
[Codex CLI docs](https://learn.chatgpt.com/docs/non-interactive-mode) ·
[Claude Code CLI docs](https://code.claude.com/docs/en/headless) ·
[OpenAI terms](https://openai.com/policies/eu-terms-of-use/) ·
[Anthropic terms](https://www.anthropic.com/legal/consumer-terms)

## Set up the worker

1. Install the library with its core: the
   [platform wheel](../versioning.md#install-a-release-wheel), or a
   [source install](../versioning.md#install-from-source) with
   `AGENT_SUBPROCESS_CORE_PATH` set by your deployment.
2. Use a supported host with the official provider CLI installed and
   authorized for the intended workload. Check the [compatibility record](../providers.md)
   for the OS and permission profile, and what the compatibility checks cover. On Windows, install
   the native executable and run with Python's default Proactor event loop.
3. Resolve the provider, model, effort, deadline and workspace from trusted
   application settings. Validate model and provider choices against the
   app's allowlist. Resolve workspace paths against the configured root for
   the job.
4. Choose the prompt source in the application. Use `Prompt.text(...)` for
   inline instructions. Use `Prompt.from_file(...)` to load a trusted file
   in Python and send its contents as the starting prompt. Use a text prompt
   such as `Read task.md and follow its instructions.` with `workspace_read`
   when the CLI itself should open a file relative to its working directory.
   Python-side file loading uses the application's own permissions.

## Install the provider CLI

1. Call `list_providers(operation="auth")` and check `ProviderInfo.installer`
   separately from CLI detection. A missing CLI can have an available installer.
   An older core may omit installer availability.
2. Show the provider and `installer.source` before asking for confirmation.
3. After confirmation, call `await client.install_cli(provider)` on a supported host.

| Host | Installation |
| --- | --- |
| Linux x86-64, macOS arm64 | Official installer as worker's OS user |
| Intel macOS, Windows | Manual setup at `installer.setup_url` |

If `installer.reason` or the install error reason is `package_managed_installation`,
direct the user to the existing package manager. Update custom executable
overrides externally or change the path in the client.

### Installation errors

On `installer_no_change`, the destination was absent or its binary content
stayed the same. On `installer_selection_mismatch`, the installer changed
and verified the destination but ordinary discovery would select a different
CLI or no CLI. Use `result.destination.executable` as an explicit override
if the user wants that installation. Recheck inventory after failures,
timeouts or cancellation before retrying. [Installer details](../providers.md#official-cli-installers)

## Next steps

- [Sign in](sign-in.md)
- [Choose a model](model-catalog.md)
- [Run one prompt](one-shot.md)
- [Stream a response](streaming.md)
- [Embed a chat](chat.md)
- [Connect a job queue](job-queue.md)
- [Use your own CLI setup](configured-runs.md)
