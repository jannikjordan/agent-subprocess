# Delivery plan

The implementation order and release milestones.

## Delivery order

Each phase is one or more PRs into `dev` with independent review.

### Completed foundation

1. **Protocol and conformance (done).** `src/protocol/schema`,
   `docs/protocol/overview.md` and conformance cases taken from the behavior of the
   0.3 Python package.
2. **Rust core at parity (done).** `agent-subprocess-core` and `fake-cli`
   pass the conformance cases and the fault tests on macOS, Windows and
   Linux.
3. **Release pipeline (done).** Core builds and Python wheels for the
   [release targets](../maintain/ci-and-dependencies.md#release-assets). The wheels bundle the
   core and undergo clean-install smoke tests. The first published release
   assets came with `0.4.0`.
4. **Python cutover (shipped in 0.4.0).** The Python SDK runs on the
   core with the same public API. Release notes name the supported targets,
   the install command for the release wheels, and `v0.3.0` as the rollback
   pin.

   A Git, source or sdist install carries no core: it installs, and
   operations that need the core return `core_error` until
   `AGENT_SUBPROCESS_CORE_PATH` names a core built with a Rust toolchain.

   The installed candidate proves through the public SDK that it delegates
   to the bundled core: `hello` is observed and the fake CLI records the
   core as its parent.
5. **Explicit resume (0.5.0).** Resume of a persistent native session by ID,
   built once in the core and exposed in Python first.
6. **Interactive sessions (0.5.0 and 0.5.1).** The `session` operation and the
   `user_cli` profile in the core, public in Python first, released with
   resume.

   Version 0.5.1 adds elevated modes and ephemeral chat. Provider
   support is on only when its checks pass. C# and Node.js inherit these
   features from the core.

### Ongoing verification and workflow features

7. **Bug fixes.** Fix known bugs in the released core and Python SDK.
8. **Linux and Windows verification.** Live workflow checks are recorded
   alongside macOS results in the [provider guide](../reference/support-table.md#feature-support). Evidence
   applies only to the tested routes.

#### 9. Python workflow features

**0.6.0.** Final JSON Schema output, opt-in
Codex task reports and explicit Claude answer deltas on verified routes.
Claude task reports were still unqualified in 0.6.0 (#142). Clean Codex
runs provide snapshots.

**0.7.0.** Added configured ephemeral runs,
native deltas and `auto_deny` for both providers on macOS, Linux and Windows.

**0.8.0.** Added configured Claude `auto_approve` for eligible workspace
file tools on those OSes. Codex follows with new files and edits inside the
workspace.
Native Claude Code terminal handoff passed in both directions with a
pre-trusted workspace.
[evidence](../evidence/interactive.md#claude-code-terminal-handoff).

**0.9.0.** Added separate authentication and trust operations over
stdio. The core leaves credentials with the CLI and requires the host
to enforce a maintenance window for trust operations.

**0.10.0.** Added a standalone installer operation, Claude GUI
sign-in and negotiation of detailed authentication inventory.

**0.11.0.** Extends Claude GUI sign-in to macOS Aqua sessions.
[Protocol](../protocol/auth.md#host-authentication)

**0.12.0.** Added typed run usage, a native turn limit for Claude on
macOS, the CLIs' model catalogs and Codex family selectors in configured
runs. [Feature support](../reference/support-table.md#feature-support)

**0.13.0.** Added app-only Claude runs and sessions on the core's own relay, with
several app servers and an app system prompt.

It also adds usage for each
chat turn, the reported authentication source, Claude image input and the
subscription usage guard, and installs the CLIs on macOS arm64.
[App tools](../reference/app-tools.md#app-tools)

**0.14.0.** Codex image input.
[Image input](../reference/images.md#provider-image-support)

**0.15.0.** Added configured Codex `auto_approve` for new files and edits
inside the workspace.
[Approval policies](../reference/auto-approve-scope.md#optional-approval-policies)

**0.16.0.** Added the CLI update check and update for official installs, CLI
installation on Windows and Claude image input with every model.
[Installers](../reference/installers.md#check-and-update-a-cli)

**0.17.0.** Added Codex image generation with template images. Chats show
the approval requests of sub-agents, and `interrupt` stops them. Restricted
Codex runs offer no sub-agent tools.
[Image generation](../reference/native-tools.md#codex-image-generation),
[sub-agents](../reference/chat-events.md#sub-agents)

**0.18.0.** Moved the repository to `src/core`, `src/protocol` and `src/sdks`
and sorted the core source by topic. On macOS and Linux the core leaves the
host's terminal by itself.
[Starting the core](../protocol/transport.md#starting-the-core)

**0.19.0.** Named the models of both providers one way, with Codex short
names in chats and restricted runs. Chats show sub-agent work and go on
after `/clear` in Claude chats. The core checks settings for the Python SDK.
[Model catalog](../guides/model-catalog.md),
[sub-agents](../reference/chat-events.md#sub-agents)

**0.20.0.** Claude sign-in works with a link and a pasted code, for servers
without a browser. New Claude models and short suffixes of
letters and digits such as `[2m]` work without a library update.
[Sign-in guide](../guides/sign-in.md#claude-sign-in-with-a-link-and-a-code),
[model catalog](../guides/model-catalog.md)

Claude reports are supported on macOS for fresh ephemeral, fresh
persistent and resumed `prompt_only` runs. Both providers support schemas
on those routes on macOS, Linux x64 and Windows 11.
[Provider guide](../reference/structured-output.md#provider-schema-support)

### Planned SDKs and tools

10. **C# SDK (planned).** `Client.RunAsync`, `Client.StartAsync` returning a
    session with `IAsyncEnumerable<RunEvent>`, `CancellationToken` support,
    `ListProvidersAsync`, an interactive session type and the same inherited
    features. Added to the release pipeline and smoke tests. It comes before
    Node.js because the first interactive consumer is a C# application.
11. **Node.js SDK (planned).** `client.run`, `client.start` with an async
    iterator and `AbortSignal`, `client.listProviders` and an interactive
    session. It inherits the same features from the core. Added to the
    release pipeline and smoke tests.
12. **Tool integrations.** Build and document bounded provider-supported
    integrations. The consuming app selects and authorizes the tools and
    can surface tool status or validated results through the session.
