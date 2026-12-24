# Agent Subprocess

A Rust core for running Codex and Claude Code from an existing application
or script through language SDKs. Python ships today; C# and Node.js are
planned, in that order. A caller selects the provider, model, effort,
permissions and working directory, then gives the CLI a starting prompt.
The caller can wait for a result or follow the run as it happens. The core
uses the official, installed provider CLIs on the worker host and does the
work for every language. Each SDK is a thin, idiomatic layer over that core,
so all languages behave the same and a provider change is made in one place.

## Who uses it

- A personal web app, in Node.js or Python, sends page context and the
  owner's question to an installed CLI. The app streams updates and owns
  chat history and rendering.
- A script asks a CLI to read and follow `task.md`, or supplies the prompt
  directly. It waits for the final answer and a status it can handle in code.
- A coding studio embeds the real CLIs as a chat side bar. The user
  talks to Claude Code or Codex in a workspace, the CLI edits files and runs
  commands, and the app shows each approval the CLI asks for. The app owns
  the window, the transcript and the decision. The same session continues in
  the CLI's own terminal.
- A .NET service or background worker runs a data analysis job in a
  specified workspace. It forwards progress to the calling app and returns
  text or a validated object for the next step. The app owns scheduling, concurrency and retries.

## One session contract

| Part | What the caller gets in every language |
| --- | --- |
| Request | Provider, model, effort, working directory, permission settings and a prompt source. Pass literal text, load a trusted prompt file into the request, or send `Read task.md and follow its instructions.` when the CLI should open the file itself. That last form needs permission to read the workspace. |
| Lifecycle | Start a local process, wait for its result, stream its events, or cancel it. A deadline also ends a run. Durable background execution belongs to the caller's worker system. |
| Events | Started, available activity or tool status, user-visible answer updates, optional task reports and a terminal outcome. Advertise whether the provider emits text deltas or complete messages. |
| Result | Terminal status, final text on success, validated structured output when requested, and available metadata such as the native session ID, actual model and usage. Keep diagnostic output distinct from answer text. |

An interactive session is the second shape of the contract. It
stays open for many turns instead of ending with one result. The app sends
one message at a time and receives answer updates, tool calls with diffs and
command output, plans, usage, the native session ID and a title. When the CLI
needs a human decision (a tool, a command, a file change, a question or a
plan exit), the app gets one request with the exact action and answers it.
Interactive sessions use the CLI's own history. A fresh Codex thread can
have an ID before its first turn creates a saved rollout. Offer resume
after a completed turn and handle `session_not_found` if the native record
is missing. A saved session can resume by ID in the CLI or through the
library. The library does not list or read either CLI's history.

Waiting and streaming observe the same run. The event stream ends with one
terminal outcome, including on timeout or cancellation. Success requires
provider completion and a usable result. Callers can
distinguish missing CLIs, unsupported settings, login or quota failures,
provider or protocol errors, timeouts and cancellation. A session ID is
opaque and provider-specific. Resuming later requires a persistent native
session and an explicit ID. Each job starts fresh by default.

Task reports describe milestones the caller cares about, such as `data_loaded`
or `checks_finished`. They are model-reported and may be absent. The caller
defines the allowed names and fields. Expose validated reports through an
explicit reporting channel when supported. Use a final JSON schema for
machine-readable handoffs. Ordinary prose, incomplete JSON and tool output
remain data. The caller verifies any report that would trigger an action.

## Provider and application boundaries

The core holds one process runner and a provider adapter for each CLI. The
runner owns subprocess startup, stdout and stderr draining, deadlines and
cleanup. An adapter builds a request from supported settings and translates
provider events into the shared contract. Each SDK starts the bundled core
for one operation and exchanges versioned JSON lines with it over stdio. The
SDK maps those messages to the language's own types, async iteration and
cancellation. Hosts need no runtime beyond the one their application
already uses. A requested capability without a verified
mapping fails explicitly. Model names and efforts are provider-specific.

The host supplies the installed binary, account setup and workspace. Keep
credentials with the official CLI. Make account or billing-mode changes
explicit caller decisions. A local CLI still sends prompts and any selected
context to its configured provider. The subscription-backed integration is
for personal automation under your own account. See the
[personal use note](docs/guides/setup.md#personal-use) for the provider terms.

Default to the access needed for the prompt mode. Deny unattended approval
requests and reject permission policies the adapter cannot enforce before
launch. A `cwd` controls where the process starts,
including for data-only directories outside Git. File, shell, network and
plugin access depend on provider settings and host isolation. Verify
permission claims on each supported CLI and OS, including inherited hooks,
plugins and tool servers.
Pass subprocess arguments directly and keep raw output out of default logs.
The caller validates workspace paths, decides which users can start jobs and
filters what they can see. Treat user input and model output as data at that
boundary.

Interactive sessions and qualified configured one-turn runs use the `user_cli`
access profile. The CLI loads the user's settings, instruction files, skills,
hooks, MCP servers and plugins. It acts with the permissions of the chosen
approval mode and forwards manual approval requests to the app. This profile
adds no sandbox. It differs from a terminal start in
documented ways: the app, not a trust dialog, acknowledges workspace trust;
telemetry is off; and the CLI gets only an allowlisted environment plus the
variable names the app lists. The core checks the effective mode and ends
the session on a mismatch. Version 0.5.0 shipped `ask`, `accept_edits` and
`plan`. Version 0.5.1 adds `auto_review` and `full_access` for both providers.
The app supplies any independent isolation it needs. Codex `auto_review`
uses Codex's own `workspace-write` sandbox. Codex `full_access` disables
Codex's sandbox. Version 0.5.1 also adds ephemeral interactive sessions.
[Session contract](docs/reference/chat-modes.md#workspace-and-modes)

Later, applications can expose approved web fetch and VM operations through
provider-supported tool integrations. The app selects and authorizes those
capabilities. Queues, agent assignment, remote execution and VM management
belong to the consuming orchestrator.

## Delivery order

1. **Headless jobs (done in Python 0.3).** Run the same small read-only
   task with both providers in a temporary workspace, using inline and
   file-backed prompts. Confirm model and effort selection, final text,
   live events, and actionable errors. Exercise cancellation, deadlines and
   process cleanup with fake CLIs. Check that restricted runs deny writes
   and cannot activate inherited hooks or MCP servers. Verify on macOS,
   Windows and Linux. Use Haiku for every live Claude Code test.
2. **One core, Python on it (shipped in 0.4.0).** Specify the core protocol
   and a shared conformance suite. Port the runtime to a Rust core that
   passes it, with offline fake-CLI tests on all three operating systems and
   live provider checks recorded separately. Move the Python package onto
   the core without changing its public API.
3. **Assistant and workflow features.** Version 0.5.0 added explicit resume
   and interactive sessions to the core and Python SDK. Version 0.5.1 added
   the elevated modes and ephemeral chat. Provider support for interactive
   sessions is on only when its checks pass. Version 0.6.0 added final JSON
   Schema output, opt-in Codex task reports and explicit Claude answer deltas
   on [verified routes](docs/reference/structured-output.md#provider-schema-support). Claude task
   reports were still unqualified in 0.6.0 (#142). Clean Codex
   deltas remain deferred. Version 0.7.0 added configured ephemeral runs,
   native deltas and `auto_deny` for both providers on macOS, Linux and Windows.
   Version 0.8.0 adds configured Claude `auto_approve` for eligible workspace
   file tools on those platforms. Codex follows with new files and edits inside
   the workspace.
   Persistent Claude terminal handoff passed in both directions with a
   pre-trusted workspace.
   [evidence](docs/evidence/interactive.md#claude-code-terminal-handoff).
   Version 0.9.0 adds host authentication operations for both CLIs and
   native workspace trust maintenance on Linux, macOS and Windows.
   [Verification](docs/evidence/trust.md#workspace-trust-qualification)
   Version 0.10.0 added opt-in Linux CLI installation, Claude GUI sign-in
   on Linux and Windows, and detailed authentication inventory.
   [Provider setup](docs/guides/setup.md#install-the-provider-cli)
   Version 0.11.0 adds Claude GUI sign-in in macOS Aqua sessions.
   [Claude Code sign-in](docs/guides/sign-in.md#claude-code-sign-in)
   Version 0.12.0 adds typed run usage, a native turn limit for Claude on
   macOS, the CLIs' model catalogs and Codex family selectors in configured
   runs. [Feature support](docs/reference/support-table.md#feature-support)
   Version 0.13.0 adds app-only Claude runs and sessions, in which the core
   forwards only allowed calls to the app's own MCP servers, and an app system
   prompt.
   It also adds usage for each chat turn, the reported authentication source,
   Claude image input and the subscription usage guard, and installs the CLIs
   on macOS arm64.
   [App tools](docs/reference/app-tools.md#app-tools)
   Version 0.14.0 adds Codex image input.
   [Image input](docs/reference/images.md#provider-image-support)
   Version 0.15.0 adds configured Codex `auto_approve` for new files and edits
   inside the workspace.
   [Approval policies](docs/reference/auto-approve-scope.md#optional-approval-policies)
   Claude reports are supported on macOS for fresh ephemeral, fresh
   persistent and resumed `prompt_only` runs. Both providers support schemas
   on those routes on macOS, Linux x64 and Windows 11.
   [Provider guide](docs/reference/structured-output.md#provider-schema-support)
   Prove the same package can drive an app's streamed assistant and a
   background worker. Keep the web transport and rendering in the app.
4. **More languages.** Add the C# SDK, then the Node.js SDK. The first
   consumer of interactive sessions is a C# application, so C# comes first.
   Both inherit these features from the core. The [architecture plan](docs/architecture.md)
   records the design and order.
5. **Tool integrations.** Document how a consuming project can enable
   bounded tools and pass visible tool status or validated results through
   the session. Establish the permission boundary before adding examples
   that use a network service or VM.

Maintain a versioned compatibility guide with invocation examples, supported
settings, event samples, permission limits and real-runtime checks. Keep
each SDK free of runtime dependencies beyond its language's standard
library. The core adds a dependency only when a verified need justifies it.
Ship each SDK as an importable package that bundles the core binary for its
platform. The core runs per operation, with no separate service. An
interactive chat is one operation that lasts as long as the chat.

The [integration documentation](docs/README.md) describes the current
contract and the checks needed before another project can rely on it.

The Corduno documentation assistant is the reference for embedded chat. Its
local bridge uses Codex App Server and Claude Code stream JSON to update the
browser. The [provider compatibility guide](docs/reference/support-table.md#feature-support) records CLI
references and separates the reference app's evidence from this library's
verification. [Corduno documentation provider evidence](https://github.com/getcorduno/documentation/blob/59f041cd0061105c63e58772fa54e1b0d82bbb71/evidence/providers.md)
