# Agent Subprocess documentation

Find the page for your task. The library runs the Claude Code and Codex CLIs
through a Rust core. The Python SDK ships today; C# and Node.js are planned.

## Try it first, without an account

The [Ticket-count analysis job](examples/python/analysis_job/README.md) loads a file,
starts a fake CLI and prints the result. Run it to check your SDK and core setup
before you sign in to a provider.

```console
$ python docs/examples/python/analysis_job/minimal.py
18 tickets closed. Wednesday had the highest count with 9.
```

## Pick your path

| You are ... | Start with | Then |
| --- | --- | --- |
| [App developer](#app-developer): you use the library in your app | [Set up](#set-up) | [Look something up](#look-something-up) |
| [SDK author](#sdk-author): you write an SDK in another language | [Protocol and SDK pages](#sdk-author) | [Architecture](architecture/README.md) |
| [Maintainer](#maintainer): you change this repository | [Architecture and testing](#maintainer) | [Live test evidence](#live-test-evidence) |
| [Coding agent](#for-integration-agents): you add the library to a project | [Checklist](#for-integration-agents) | [Set up](#set-up) |

## App developer

### Set up

| I want to ... | Page |
| --- | --- |
| Set up the library and install or upgrade a provider CLI | [Set up a worker](guides/setup.md) |
| Sign in, check the account or sign out | [Sign in to a provider](guides/sign-in.md) |
| Select a model or read the CLI catalog | [Choose a model](guides/model-catalog.md) |
| Learn how native workspace trust works | [Maintain workspace trust](guides/workspace-trust.md#maintain-native-workspace-trust) |
| Check native trust stores, limits and trust operations | [Native trust stores](reference/workspace-trust.md) |
| Check feature support by provider and OS | [Support table](reference/support-table.md) |
| Check official installer requirements | [Installers](reference/installers.md) |
| Check for a CLI update and run it | [Check and update a CLI](reference/installers.md#check-and-update-a-cli) |
| Test that the features my app uses work here | [Self test](reference/self-test.md) |
| Delete or archive a saved chat | [Delete and archive](reference/delete-chats.md) |
| Keep every operation on this computer | [Local calls only](reference/local-only.md) |
| Run Claude with your own API key | [Claude with an API key](reference/api-key.md) |
| Check account status, authentication methods and subscription or API key use | [Host authentication](reference/host-auth.md) |
| Check CLI versions and discovery paths | [Discovery and versions](reference/discovery-and-versions.md) |

### Run one prompt

| I want to ... | Page |
| --- | --- |
| Wait for a result | [Run one prompt](guides/one-shot.md) |
| Stream a response | [Stream a response](guides/streaming.md) |
| Connect a durable job queue | [Run from a job queue](guides/job-queue.md) |
| Get a JSON object checked against my schema | [Structured output](reference/structured-output.md#structured-output) |
| Show milestones the model reports | [Reports](reference/reports.md#task-reports) |
| Attach a PNG or JPEG | [Attach images](guides/images.md#attach-an-image) |
| Create images with Codex | [Codex image generation](reference/native-tools.md#codex-image-generation) |
| Let Claude use only my app's tools, and see which loaded | [Use app-owned tools](guides/app-tools.md#run-with-app-owned-tools) |
| Check app tool server contracts | [App tools](reference/app-tools.md) · [App tool support](reference/app-tool-support.md) |
| Check image validation and cleanup | [Images](reference/images.md) |
| Check which built-in CLI tools a run may use | [Native tools](reference/native-tools.md#native-tools) |
| Use my own CLI setup, or an approval policy | [Configured one-turn runs](guides/configured-runs.md) |
| Check approvals and file scope | [Approval policies and file scope](reference/auto-approve-scope.md) |
| Look up configured results and refusals | [Configured run behavior](reference/configured-run-behavior.md) |
| Know which CLI settings are checked first | [Configured-run screening](reference/configuration-screening.md) |

### Control cost and limits

| I want to ... | Page |
| --- | --- |
| Read token counts of runs and chat turns, attach job tags or limit turns | [Usage](reference/usage.md) |
| Stop before the subscription limit is used up | [Guard subscription usage](guides/usage-guard.md#guard-a-subscription-run) |
| Look up quota guard behavior | [Usage guard reference](reference/usage-guard.md) |

### Build a chat

| I want to ... | Page |
| --- | --- |
| Put Claude Code or Codex into my app | [Embed a chat](guides/chat.md#embed-an-interactive-chat) |
| Try a chat offline | [Interactive console chat](examples/python/assistant_sidebar/README.md) |
| Choose persistent or ephemeral chat | [Chat sessions](reference/chat-sessions.md#interactive-sessions) |
| Check mode and trust attestation | [Chat modes](reference/chat-modes.md) |
| Check approval policy qualification | [Approval policy availability](reference/auto-approve-scope.md#policy-availability) |
| Look up chat events and receipts | [Chat events](reference/chat-events.md) |
| Use app-owned tools in chat | [App tool sessions](reference/app-tool-sessions.md) |
| Answer approval cards | [Answer chat approvals](guides/chat-approvals.md) |
| Continue the chat in the native CLI | [Resume a chat](guides/chat-resume.md) |

### Look something up

| I want to ... | Page |
| --- | --- |
| Look up request fields | [Requests](reference/requests.md) |
| Look up events, results and answer deltas | [Results and events](reference/results-and-events.md) |
| Check compatibility before a run | [Feature checks](reference/feature-checks.md) |
| Look up provider adapter behavior | [Codex](reference/codex.md) · [Claude Code](reference/claude.md) |
| Look up request cancellation and deadlines | [Run lifecycle](reference/run-lifecycle.md) |
| Look up errors and remedies | [Errors](reference/errors.md) |
| Pin a version or report a bug | [Install and pin a version](guides/install-and-pin.md) |


## SDK author

| I want to ... | Page |
| --- | --- |
| Understand which process starts which operation | [Core protocol](protocol/overview.md) |
| Discover providers, models and installers | [Provider inventory and model selection](protocol/inventory.md) |
| Encode frames and validate the handshake | [Transport and handshake](protocol/transport.md) |
| Check protocol versions and negotiate features | [Version negotiation](protocol/versioning.md) |
| Send a run and parse its result | [Run messages](protocol/run.md) |
| Validate structured output and reports | [Structured output and task reports](protocol/structured-output.md) |
| Coordinate native session writers | [Session writer claims](protocol/claims.md) |
| Implement host sign-in and status | [Host authentication](protocol/auth.md) |
| Inspect and mutate workspace trust | [Workspace trust operations](protocol/workspace-trust.md) |
| Deliver run events and usage | [Run events and ordering](protocol/events.md) |
| Implement deadlines, cancellation and watchdog | [Deadlines and cancellation](protocol/deadlines.md) |
| Open and drive interactive sessions | [Interactive sessions](protocol/sessions.md) |
| Check store location and mode attestation | [Session attestation](protocol/session-attestation.md) |
| Decode interactive event kinds | [Interactive events](protocol/session-events.md) |
| Handle approval requests and replies | [Approval messages](protocol/approvals.md) |
| Bound session queues and drain safely | [Session flow control](protocol/flow-control.md) |
| Map error codes and reasons | [Error codes and reasons](protocol/errors.md) |
| Find shared conformance cases | [Conformance cases](protocol/conformance.md) |
| Script a fake provider | [Fake CLI](protocol/fake-cli.md) |
| Script a fake core | [Fake core](protocol/fake-core.md) |
| Run shared cases and account for skips | [Conformance runners](protocol/runners.md) |
| Test the SDK transport and public API | [SDK cases](protocol/sdk-cases.md) |
| Negotiate event credit and terminal barriers | [Negotiated event credit](protocol/event-credit.md) |
| Select native CLI tools | [Native tool selections](protocol/native-tools.md) |
| Relay app MCP tools and inventory | [App tools and tool inventory](protocol/app-tools.md) |
| Enforce image and usage guard contracts | [Subscription headroom and image input](protocol/run-limits.md) |
| Implement the SDK runner contract | [SDK runner contract](protocol/runner-contract.md) |
| Run codec vectors | [Codec vectors](protocol/codec.md) |
| Test session lifecycle and map APIs | [Session vectors and lifecycle checks](protocol/session-vectors.md) |
| Implement scripted interactive cases | [Interactive case format](protocol/session-cases.md) |
| Check SDK queue and reserve behavior | [SDK session queue rules](protocol/session-queue.md) |

## Maintainer

| I want to ... | Page |
| --- | --- |
| Read the architecture overview | [Architecture](architecture/README.md) |
| Understand component responsibilities and decisions | [Core design](architecture/design.md) |
| Understand the operation and session protocol design | [Protocol and interactive sessions](architecture/protocol.md) |
| Understand settlement and failure handling | [Deadlines and failure handling](architecture/lifecycle.md) |
| Understand the OS cleanup design | [Process containment design](architecture/containment.md) |
| Check security acceptance criteria | [Trust boundary](architecture/trust.md) |
| Understand package layout and core discovery | [Packaging and core resolution](architecture/packaging.md) |
| Understand the test strategy | [Architecture testing](architecture/testing.md) |
| Read the delivery plan and planned SDKs | [Delivery plan](architecture/delivery-plan.md) |
| Test a change or a project that uses the library | [Test the library](maintain/testing.md) |
| Check process cleanup across operating systems | [Process containment](reference/process-containment.md) |
| Inspect private configured adapter checks | [Configured adapters](maintain/configured-adapters.md) |
| Qualify configured runs | [Configured run checks](maintain/configured-run-checks.md) |
| Prepare a release | [Prepare a release](maintain/release.md) |
| Recover a release | [Recover a failed release](maintain/release-recovery.md) |
| Check CI, assets and dependency updates | [CI and dependencies](maintain/ci-and-dependencies.md) |
| Qualify a live provider route | [Qualify live routes](maintain/live-checks.md) |
| Know the goals and boundaries | [Project vision](../VISION.md) |
| Write or move a docs page | [Write docs](maintain/writing-docs.md) |
| Follow the repository rules | [Maintaining agent-subprocess](../AGENTS.md) |

## Live test evidence

| Topic | Page |
| --- | --- |
| Accounts and installers | [Accounts evidence](evidence/accounts.md) |
| Approval policies and file changes | [Approvals evidence](evidence/approvals.md) |
| Interactive sessions | [Interactive evidence](evidence/interactive.md) |
| Catalog, structured output and reports | [Output evidence](evidence/output.md) |
| Lifecycle, adapters and Windows timing | [Platform evidence](evidence/platform.md) |
| Native workspace trust | [Trust evidence](evidence/trust.md) |
| Usage, limits and guard | [Usage evidence](evidence/usage.md) |
| App tools and images | [Tools and images evidence](evidence/tools-and-images.md) |

## For integration agents

A checklist for coding agents that add this library to a project.

**Before you write code**

1. Read the host project's instructions.
2. Check the [personal-use scope](guides/setup.md#personal-use).
3. Pin a reviewed revision. Import only from the public `agent_subprocess` package.
4. Compare the provider executable with the
   [compatibility table](reference/support-table.md#feature-support) before you write live checks.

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

1. Use the [host authentication API](guides/sign-in.md#sign-in-to-the-provider-cli).
2. Check which sign-in routes are available with an auth inventory.
3. For Claude GUI sign-in on Linux, macOS and Windows desktops, check
   `gui_sign_in` with `ProviderInfo.feature_status(operation="auth")`.
4. For servers without a desktop, check `code_sign_in` the same way and use
   `method="code"`. A real code is tested on Linux only.

**Tests**

1. Test with fixture processes and synthetic data first.
2. Check the terminal result before you use the answer.
3. ⚠️ Keep account data out of logs and issues.
