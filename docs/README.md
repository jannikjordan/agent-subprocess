# Agent Subprocess documentation

The Rust core runs the provider CLIs through language SDKs: Python ships
today; C# and Node.js are planned.

Start with the [offline example](../examples/python/analysis_job/README.md).
It loads a file, starts a fake CLI and prints the result. Use it to check
your Python SDK and core setup before signing in to a provider.

The subscription usage guard and image input are unavailable in this
release. They are deferred to 0.13.0.

| Task | Guide |
| --- | --- |
| Call the library from a script, personal assistant or job worker | [Integration guide](integration.md) |
| Install or upgrade a provider CLI | [CLI installation](integration.md#install-the-provider-cli) |
| Sign in to Codex or Claude Code, check account status or sign out | [Host authentication](session-contract.md#host-authentication) |
| Inspect or manage native workspace trust | [Workspace trust operations](session-contract.md#workspace-trust-operations) |
| Request a validated final object | [Structured output](session-contract.md#structured-output) |
| Display model-reported milestones | [Task reports and route limits](session-contract.md#task-reports) |
| Check whether a CLI uses a subscription or API key | [Authentication source](providers.md#authentication-source) |
| Read one-shot run accounting or carry local job metadata | [Run usage and tags](session-contract.md#run-usage-and-tags) |
| Read token counts for one chat turn | [Interactive turn usage](session-contract.md#interactive-turn-usage) |
| Check subscription usage before inference | [Subscription usage guard](integration.md#guard-a-subscription-run) |
| Attach PNG or JPEG input to a starting prompt | [Image input](integration.md#attach-an-image) |
| Request a native run turn limit | [Native turn limit](session-contract.md#native-turn-limit) |
| Continue a chat in the native CLI | [Handoff contract](session-contract.md#closing-titles-and-resume) |
| Check one-shot native tool eligibility | [Native tools](providers.md#native-tools) |
| Configure app-owned tools and observe loaded tools | [App-owned tools](integration.md#run-with-app-owned-tools) |
| Require native live text | [Answer deltas and current refusals](session-contract.md#answer-deltas) |
| Look up request fields, events and error codes | [Python session contract](session-contract.md) |
| Check CLI versions, installation paths or permission modes | [Provider compatibility](providers.md) |
| Run one turn with native CLI settings or choose an approval policy | [Configured runs](configured-runs.md) and [configuration screening](configuration-screening.md) |
| Test a change or a consuming project | [Verification](verification.md) |
| Pin a revision, report a bug or prepare a release | [Versions and issues](versioning.md) |
| Embed Claude Code or Codex as an interactive chat | [Embedding guide](integration.md#embed-an-interactive-chat) and [offline console example](../examples/python/assistant_sidebar/README.md) |
| Choose permission modes, persistent chat or ephemeral chat | [Interactive session contract](session-contract.md#interactive-sessions) |
| Inspect, grant or revoke native trust | [Workspace trust](integration.md#maintain-native-workspace-trust) |
| Read the design of the Rust core and the roadmap for more SDKs | [Architecture plan](architecture.md) |
| Read the core wire protocol or add a conformance case | [Core protocol](protocol.md) |
| Write or extend an SDK conformance runner | [SDK runner contract](sdk-conformance.md) |

## For integration agents

1. Read the host project's instructions and check the
   [personal-use scope](integration.md#personal-use).
2. Pin a reviewed revision and use the public imports from
   `agent_subprocess`. Match the provider executable to the compatibility
   table before writing live checks.
3. Start with `Client.run()` and the default `prompt_only` profile. Add
   streaming or workspace access only when the host project needs it.
   Catch `RunSettingError` around schema, report or explicit delta operation entry; check static eligibility
   with `ProviderInfo.feature_status()`.
   The host chooses the workspace and owns job scheduling and rendering.
4. For interactive chat, use `Client.open_session()`. Check the provider's
   interactive features and get the user's workspace approval before opening.
5. For account setup, use the [host authentication API](integration.md#sign-in-to-the-provider-cli)
   and check route availability with an auth inventory. For Claude GUI sign-in
   on Linux, macOS and Windows desktops, check `gui_sign_in` with
   `ProviderInfo.feature_status(operation="auth")`.
6. Test with fixture processes and synthetic data first. Check the terminal
   result before using the answer and keep account data out of logs and issues.

[Project vision](../VISION.md) · [Maintenance instructions](../AGENTS.md)
