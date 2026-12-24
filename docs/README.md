# Agent Subprocess documentation

Find the page for your task. The library runs the Claude Code and Codex CLIs
through a Rust core. The Python SDK ships today; C# and Node.js are planned.

## Try it first, without an account

The [offline example](../examples/python/analysis_job/README.md) loads a file,
starts a fake CLI and prints the result. Run it to check your SDK and core setup
before you sign in to a provider.

```console
$ python examples/python/analysis_job/minimal.py
18 tickets closed. Wednesday had the highest count with 9.
```

## Pick your path

| You are ... | Start with | Then |
| --- | --- | --- |
| [App developer](#app-developer): you use the library in your app | [Integration guide](integration.md) | [Python session contract](session-contract.md) |
| [SDK author](#sdk-author): you write an SDK in another language | [Core protocol](protocol.md) | [SDK runner contract](sdk-conformance.md) |
| [Maintainer](#maintainer): you change this repository | [Architecture plan](architecture.md) | [Verification](verification.md) |
| [Coding agent](#for-integration-agents): you add the library to a project | [Checklist](#for-integration-agents) | [Integration guide](integration.md) |

## App developer

### Set up

| I want to ... | Page |
| --- | --- |
| Call the library from a script, assistant or job worker | [Integration guide](integration.md) |
| Install or upgrade a provider CLI | [CLI installation](integration.md#install-the-provider-cli) |
| Sign in, check the account or sign out | [Host authentication](session-contract.md#host-authentication) |
| See if a CLI uses a subscription or an API key | [Authentication source](providers.md#authentication-source) |
| Learn how native workspace trust works | [Workspace trust guide](integration.md#maintain-native-workspace-trust) |
| Inspect, grant or revoke trust from Python | [Trust operations](session-contract.md#workspace-trust-operations) |
| Check CLI versions, install paths or permission modes | [Provider compatibility](providers.md) |

### Run one prompt

| I want to ... | Page |
| --- | --- |
| Get a JSON object checked against my schema | [Structured output](session-contract.md#structured-output) |
| Show milestones the model reports | [Task reports](session-contract.md#task-reports) |
| Require live text while the model writes | [Answer deltas](session-contract.md#answer-deltas) |
| Attach a PNG or JPEG | [Image input](integration.md#attach-an-image) |
| Let Claude use only my app's tools, and see which loaded | [App-owned tools](integration.md#run-with-app-owned-tools) |
| Check which built-in CLI tools a run may use | [Native tools](providers.md#native-tools) |
| Use my own CLI setup, or an approval policy | [Configured runs](configured-runs.md) |
| Know which CLI settings are checked first | [Configuration screening](configuration-screening.md) |

### Control cost and limits

| I want to ... | Page |
| --- | --- |
| Read token counts of a run, or attach job tags | [Run usage and tags](session-contract.md#run-usage-and-tags) |
| Read token counts of a chat turn | [Interactive turn usage](session-contract.md#interactive-turn-usage) |
| Stop before the subscription limit is used up | [Usage guard](integration.md#guard-a-subscription-run) |
| Limit the number of turns | [Native turn limit](session-contract.md#native-turn-limit) |

### Build a chat

| I want to ... | Page |
| --- | --- |
| Put Claude Code or Codex into my app | [Embedding guide](integration.md#embed-an-interactive-chat) |
| Try a chat offline | [Console example](../examples/python/assistant_sidebar/README.md) |
| Choose a permission mode, persistent or ephemeral chat | [Interactive sessions](session-contract.md#interactive-sessions) |
| Continue the chat in the native CLI | [Handoff](session-contract.md#closing-titles-and-resume) |

### Look something up

| I want to ... | Page |
| --- | --- |
| Look up request fields, events and error codes | [Python session contract](session-contract.md) |
| Pin a version or report a bug | [Versions and issues](versioning.md) |

## SDK author

| I want to ... | Page |
| --- | --- |
| Read the wire protocol or add a conformance case | [Core protocol](protocol.md) |
| Write or extend a conformance runner | [SDK runner contract](sdk-conformance.md) |
| Read the core design and the plan for more SDKs | [Architecture plan](architecture.md) |

## Maintainer

| I want to ... | Page |
| --- | --- |
| Test a change or a project that uses the library | [Verification](verification.md) |
| Prepare a release | [Versions and issues](versioning.md#release-notes) |
| Know the goals and boundaries | [Project vision](../VISION.md) |
| Write or move a docs page | [Write docs](maintain/writing-docs.md) |
| Follow the repository rules | [Maintenance instructions](../AGENTS.md) |

## For integration agents

A checklist for coding agents that add this library to a project.

**Before you write code**

1. Read the host project's instructions.
2. Check the [personal-use scope](integration.md#personal-use).
3. Pin a reviewed revision. Import only from the public `agent_subprocess` package.
4. Compare the provider executable with the
   [compatibility table](providers.md) before you write live checks.

**One-shot runs**

1. Start with `Client.run()` and the default `prompt_only` profile.
2. Add streaming or workspace access only when the host project needs it.
3. Check static eligibility with `ProviderInfo.feature_status()`.
4. Catch `RunSettingError` where a run with a schema, reports or explicit deltas
   starts.
5. Leave the workspace choice, job scheduling and rendering to the host.

**Chat**

1. Use `Client.open_session()`.
2. Check the provider's interactive features first.
3. Get the user's approval of the workspace before you open the session.

**Account setup**

1. Use the [host authentication API](integration.md#sign-in-to-the-provider-cli).
2. Check which sign-in routes are available with an auth inventory.
3. For Claude GUI sign-in on Linux, macOS and Windows desktops, check
   `gui_sign_in` with `ProviderInfo.feature_status(operation="auth")`.

**Tests**

1. Test with fixture processes and synthetic data first.
2. Check the terminal result before you use the answer.
3. ⚠️ Keep account data out of logs and issues.
