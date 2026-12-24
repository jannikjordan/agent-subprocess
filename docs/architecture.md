# Multi-language architecture plan

The Rust core and Python SDK support host authentication and native workspace
trust maintenance. The core offers opt-in CLI installation on Linux x86-64
and macOS arm64, detailed authentication inventory, and Claude GUI sign-in on
qualified Linux, macOS and Windows desktops. The
[provider guide](reference/support-table.md#feature-support) records limits for configured runs, clean runs
and interactive sessions. The
[delivery order](#delivery-order) puts C# before Node.js.
The [vision](../VISION.md) states the goals.

## Decision

Implement the session runtime once, in Rust, as a standalone executable
called `agent-subprocess-core`. Each SDK bundles the core for its platform,
starts one core process per operation and talks to it over a versioned
JSON-lines protocol on stdio. The SDKs stay thin and idiomatic.

An interactive `session` runs in the same core and lives until the app
closes it. Each open chat holds one provider process. Claude Code runs as one
long-lived stream-json process with approvals over its control protocol. Codex
runs as one App Server process with one thread. Every SDK exposes the same
operation without provider logic of its own. See
[Interactive sessions](#interactive-sessions).

Rejected options, with reasons:

| Option | Why not |
| --- | --- |
| Python package as the core, other SDKs spawn it | Needs Python on every host. C# and Node hosts often lack it. |
| Native implementation per language with shared data and tests | Three code bases to update for each CLI change. Node on Windows cannot hold a per-run Job Object without a native addon. |
| Rust core as a linked library (pyo3, napi-rs, P/Invoke) | Three binding layers and an async runtime bridged into each host. A core crash takes the host process down. |
| TypeScript core compiled to a single executable | Large binaries, a maturing toolchain, and Windows Job Objects still need native code. |

## Responsibilities

| Component | Owns |
| --- | --- |
| Core (Rust) | Request validation, `cwd` checks, CLI discovery, CLI option checks, sign-in and usage probes, argument and environment construction per provider, event decoding, answer and record caps, deadlines, cancellation, process containment. |
| SDK (Python, Node, C#) | Public types and API, `Prompt.from_file`, locating the bundled core, the operation deadline, draining core stdout, the 128-event queue with `stream_truncated`, cancellation, and the 30 second watchdog. |
| Protocol (`protocol/`) | JSON Schema for every message, the protocol version, and the conformance cases every SDK and the core must pass. |

## Protocol

One core process handles a run, a provider inventory or an interactive
session.
Every line is one UTF-8 JSON object with a `type` field, terminated by
`\n`. The core writes only protocol lines to stdout. Diagnostics go to
stderr, which the SDK drains and discards unless a debug option is set.

| Direction | Message | Content |
| --- | --- | --- |
| core to SDK, first line | `hello` | `protocol` (integer major), `core_version`, `features` (the opt-in request features the core implements) |
| SDK to core | `run` | `run_id`, `provider`, `cwd`, `prompt` (text), `model`, `effort`, `permissions`, `deadline_seconds` (the remaining budget), optional `executable` |
| SDK to core | `list_providers` | `include_usage`, `deadline_seconds`, optional `executables` per provider |
| SDK to core | `cancel` | Request cancellation. Closing stdin has the same effect. |
| core to SDK | `event` | `run_id`, `provider`, `sequence`, `kind`, `text`, `activity` |
| core to SDK, last line | `finished` | For a run: the full `RunResult` (`run_id`, `provider`, `status`, `text`, `error` with `code` and `message`, `native_session_id`, `actual_model`, `usage`). For an inventory: `providers`, two entries in the order `codex`, `claude`, each with its own `error`, `limits` and `usage_status`. |

Executable overrides keep today's semantics: an absolute path, or an
absolute path followed by fixed launcher arguments, for both operations.

Rules:

- The SDK checks `hello` before sending anything. A missing, malformed or
  incompatible `hello` fails with `core_error`, and no provider process
  starts. Conformance tests assert that no fake CLI was launched.
- Within a major version, changes only add optional fields. Readers ignore
  unknown fields. New request features are opt-in: the core advertises
  them in `hello.features`, the SDK sends an opt-in field only when the core
  advertised its feature, and the core sends an opt-in value (an event
  kind, result field or error code) only for a request that opted in. The
  SDK rejects an unsolicited one as `core_error`. The core always sends
  `hello.features`. Inventory `features` needs no request opt-in. The core
  omits it when the provider lacks interactive support.
- The SDK assigns the run ID, so events can be routed before the first
  core line arrives. The core echoes it in every event and in the result.
- Frame caps: the SDK sends at most 8 MiB per line, which covers a 1 MiB
  prompt after JSON escaping. The core sends at most 32 MiB per line, which
  covers a 4 MiB answer snapshot with worst-case escaping. A longer,
  unterminated or otherwise invalid core frame is a `core_error` for the
  SDK: before `hello` it kills the core, afterwards it discards the rest
  of stdout while draining it to EOF, closes the core's stdin and settles
  as described under deadlines and cancellation. An
  invalid SDK frame is an `invalid_request` for the core: an operation frame
  the core can attribute gets a failed `finished` before any provider
  starts, an unattributable one makes the core exit with status 2 (which
  the SDK reports as `core_error`), and a later frame stops the operation
  with cleanup and a failed `finished`. [The protocol page](protocol/transport.md#frame-errors)
  has the full table.
- `stream_truncated` is public exactly once. When the SDK queue first
  overflows at 128 pending events, the SDK drops further live updates.
  The core reports its own writer overflow with a `truncated: true` field
  on `finished`, never as an event. If either side truncated, the SDK emits
  one `activity` event with `stream_truncated` immediately before
  `finished`. Public sequence numbers stay contiguous. A conformance case
  overflows both queues in one run.

### Interactive sessions

Python has exposed interactive sessions since 0.5.0. The future C# and Node.js
SDKs use the same core contract.

The `session` operation is opt-in. The core advertises `interactive` in
`hello.features` and, per provider, in the inventory entry's `features` only
when that provider's checks pass. An SDK sends session frames only after it
sees the feature. A new SDK on an old core, or a provider with the feature
off, gets `unsupported_setting` before any provider starts.

| Direction | Message | Content |
| --- | --- | --- |
| SDK to core | `open_session` | `session_ref`, provider, `cwd`, `permissions` (`user_cli` or `app_tools`). The `user_cli` profile takes workspace consent and an approval mode. The `app_tools` profile takes app server configurations and requires a fresh ephemeral Claude session. See [wire fields](protocol/sessions.md#interactive-sessions). |
| SDK to core | commands: `send`, `approval_reply`, `interrupt`, `set_mode`, `set_title`, `close` | each carries an SDK-assigned `command_id` |
| core to SDK | `command_result` | exactly one per command: `accepted`, or `rejected` with a typed code |
| core to SDK | events | session, turn start and finish, answer deltas and snapshots, tool calls, approval requests and resolutions, plan, usage, title, notice |
| core to SDK, last line | `finished` | always last |

Wire enums for modes, decision kinds, tool categories and event kinds are
opaque to the SDKs. Only the core knows what a provider does. Tool output,
approval actions and titles are content. In core-to-SDK output they appear
only in event payloads. Content in any message, including titles in requests
and commands, stays out of diagnostics and of SDK `repr` and default log
output.

Rules:

- **Turns.** One turn at a time. A `send` during a running turn is rejected
  with `turn_active`; the app waits for `turn_finished` or interrupts the
  active turn. Every event of a turn
  carries its `turn_id`, and `turn_finished` closes it exactly once.
- **Approval modes.** `ask`, `accept_edits` and `plan` shipped in 0.5.0.
  Version 0.5.1 adds `auto_review` and `full_access` for both providers. The
  core adds no isolation in either mode. Codex `auto_review` keeps Codex's
  `workspace-write` sandbox. Codex `full_access` disables the Codex sandbox.
  A mode change in a persistent session reopens the provider between turns
  on the same native session and expires process-scoped grants.
- **Retention.** Interactive chat is persistent by default. Version 0.5.1
  added ephemeral chat. See the
  [CLI version requirements](reference/chat-sessions.md#interactive-sessions).
  Ephemeral chats cannot resume, set a title or switch modes.
- **Attestation.** The core compares what the provider reports with what
  was requested and fails closed on any difference.
  - Codex, before the first prompt: the thread response must show the
    requested sandbox, approval policy, approvals reviewer, `cwd` and
    runtime roots. On resume, a metadata-only read on the same connection
    verifies the local environment and its roots. The stored thread
    workspace must equal the requested one. A
    stored thread workspace that differs on resume is `permission_denied`.
    Any other difference, an effective `cwd` mismatch included, is
    `unsupported_setting`. No turn starts and the provider closes. Codex
    `ask` and `accept_edits` both map to workspace-write with approval on
    request and the user as reviewer, because workspace-write already edits
    inside the workspace without asking. `plan` is read-only.
  - Claude must report the expected mode in `initialize` on resume or
    reopen. A fresh session in a base mode can proceed if the report is
    missing. The core checks mode and workspace again in `system/init`
    before granting approvals. When `system/init` arrives during the first
    turn, the prompt and hooks can run before that check.
- **Approvals.** Each request has an opaque, core-assigned ID bound to its
  provider process, turn and item. The core offers only decisions it can
  honor and shows the exact action. Anything outside the supported set
  (MCP elicitation, dynamic tool calls, unknown requests) is declined by the
  core with a typed notice. Stale, duplicate or unoffered replies are
  rejected and never forwarded. Persistent grants and policy amendments are
  never offered. Tool output and model text never appear as decision data. If the action
  to approve is cut off by a cap or was never observed (for example a patch
  without its item data), the request is marked incomplete and only denial
  or cancellation is offered. When the provider withdraws a request, the ID
  is invalid from that moment: the core emits `approval_resolved` and
  rejects any later reply instead of forwarding it.
- **Closing.** On `close`, cancel, SDK exit, deadline or provider exit the
  core denies every open and newly arriving request while the provider
  channel is writable, interrupts, closes provider stdin, waits a bounded
  grace period and falls back to process containment. A provider that has
  already exited needs no denial. Provider reading never waits on the SDK's
  event queue, so an app that stops reading cannot hang a close. Droppable
  events are coalesced or counted. On ordinary completion every queued
  non-droppable frame (approvals, `command_result`, the final snapshot and
  `turn_finished`) is written before `finished`. On an explicit `close` the
  core may discard queued events it cannot deliver within the grace period;
  it reports the count in an `events_discarded` notice before `finished`.
- **Persistence and handoff.** Persistent chats use the native CLI history.
  A fresh Codex thread can report an ID before its first turn creates a
  saved rollout. The app can offer Resume after a completed turn and
  handles `session_not_found` if the stored thread is missing.
  A library-side claim allows one library writer per
  native session (`session_busy` on contention), and each provider's own
  locking or live-session listing is used where it exists. The library never
  lists sessions and never reads transcript or history files. The app may
  supply a native ID it obtained, and the library resumes it. Authorization
  stays with the app: it decides that this user, provider, account and
  workspace may resume that ID, as for one-shot resume. Codex also checks the
  stored thread workspace against the requested one. Claude has no
  workspace metadata to check, and the live-session check the core runs for
  it is advisory only. Titles are set
  only through official CLI paths; a provider without one reports the
  operation as unsupported.
- **User configuration and environment.** The `user_cli` profile is not a
  sandbox. It forwards a fixed allowlist of environment variables plus the
  names the app lists, and it forces telemetry off. Both providers require `workspace_trusted: true`, the
  app's acknowledgement. For Codex the library never overrides trust. An
  explicitly untrusted workspace is refused with `unsupported_setting` and
  no app option changes that. An undecided workspace is refused unless the
  app also sets `trust_workspace`. Codex then records trust in the user's
  `config.toml`, as the native CLI does, and the app should ask its user
  first.
- **Current limits.** No transcript restore on resume, plain-text user
  input only, and one active turn at a time.

## Deadlines and cancellation

- The SDK starts a monotonic deadline when the operation is called. It
  sends the remaining budget in `run` or `list_providers`, so startup and
  the handshake count against the caller's deadline.
- The core enforces the budget on the provider process and confirms
  provider cleanup before it sends `finished` and exits, as the 0.3 runner
  does. A validated `finished` settles the public result at once. The SDK
  reaps the core process separately and never makes the caller wait for
  its exit.
- The SDK starts a 30 second watchdog when the deadline passes, when it
  requests cancellation (a `cancel` frame or closing stdin) or when the
  core exits, whichever comes first. If the SDK has not received and validated a `finished` frame when
  the watchdog expires, the core is treated as defective. The SDK cannot
  observe when the core writes a frame, only when it reads one, so receipt
  is what counts. Watchdog expiry takes precedence over
  every other outcome: the SDK reports one `failed` result with
  `core_error`, closes the core's stdin, and stops draining and closes its
  stdout read handle so a core still writing cannot block on a full pipe.
  On POSIX the SDK never kills a
  live core, so the core stays the cleanup owner until it exits on its own.
  The synthetic result is final, and any later terminal frame is
  discarded. Tests cover `finished` before a hung exit and a late
  `finished` after the watchdog.
  On Windows the SDK kills the core, which is safe because the job ends the
  provider tree.
- The core reads stdin and writes stdout on separate tasks. Cancellation,
  deadlines and cleanup never wait on a stdout write, so a stalled reader
  cannot stop cleanup.
- The core's writer queue holds at most 256 frames. When it is full, the
  core drops further `activity` and `answer_delta` frames, keeps the latest
  `answer_snapshot` and the reserved slot for `finished`, and sets
  `truncated: true` on `finished`. The final result stays authoritative.
- Process exit alone never settles a result: a `finished` the core wrote
  before exiting may still be buffered, so the SDK reads stdout to EOF
  first. If stdout ends without a valid `finished`, or after an invalid
  frame (whose remaining bytes the SDK drains and discards), the SDK
  closes the core's stdin, waits for the core to exit or the watchdog to
  expire, and on exit synthesizes the one public terminal result:
  `cancelled` when the caller cancelled, `timed_out` when the deadline
  forced the stop, otherwise `failed` with `core_error`. Partial text keeps
  that interrupted status, and sequence numbers stay contiguous.
- Both operations end with exactly one `finished` after cleanup completes,
  including on timeout, cancellation and startup failure.

## Process containment

The core owns provider cleanup. The OS covers the core's own death where it
can: the Windows job closes with the core, and on Linux the direct CLI
child receives a parent-death signal.

**POSIX.** Each provider invocation, including version and account
probes, runs in its own process group, as it does today. The core owns
those groups and cleans each one up on every path it controls:

- normal completion, cancellation, deadline and protocol errors;
- stdin EOF, which covers the SDK host dying (an improvement on 0.3, where
  a killed Python host leaves the CLI group running);
- a Rust panic: the core builds with `panic = "abort"` and a panic hook that
  signals every live provider group before the process ends.

On Linux the core also sets `PR_SET_PDEATHSIG` on each provider child, so
the direct CLI process receives SIGKILL when the core dies. The child arms
the signal, then compares `getppid()` with the core's PID and exits before
`exec` if the core already died. The SDK signals
only the core process itself, never provider groups, so there are no stale
group IDs to reuse.

Residual risk: if the core alone is killed with SIGKILL (for example by the
OOM killer), descendants of the CLI on Linux and the whole CLI group on
macOS can outlive it. Version 0.3 has the same exposure when its Python
host is killed. Closing it would need a supervisor process that outlives
the core with its own crash exposure, which is not worth the complexity
now. The provider guide records the residual, and a later phase can add a
supervisor if a consuming project needs it. On Linux the core is a child
subreaper, so a CLI descendant that starts its own session is still the
core's to kill and reap; on macOS it escapes this model, as it does today.

**Windows.** The core creates a non-inheritable Job Object with
`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and assigns it at process creation
through `PROC_THREAD_ATTRIBUTE_JOB_LIST`, so no window exists in which a
provider process runs outside the job. If job creation or assignment fails,
the run fails closed with `provider_error`, as today, and no provider
starts. Nested jobs are supported on current Windows, including under a
parent job that denies breakaway. When
the core exits for any reason, the last job handle closes and Windows ends
the provider tree. This replaces the Python bootstrap launcher in
`_windows.py`.

Fault tests on macOS, Linux and Windows: kill the core during a probe and
during a run, kill the SDK host, hit the deadline with a fake CLI that
ignores SIGTERM and spawns a grandchild, panic the core during a run
(test build only), hold a provider spawn past the cancel and past the
watchdog, and check that the core still reaps the provider, run a probe whose grandchild holds
the pipes open during a concurrent probe, stall the SDK pipe during an
activity flood, inject a job assignment failure on Windows, and run inside
a parent job that denies breakaway.

## Trust boundary

These checks from the Python package are acceptance criteria for the core,
each with conformance cases:

- The SDK starts the core from its own installed package by absolute path,
  never through `PATH`. A caller can set an explicit absolute core path in
  deployment configuration for development builds.
- Arguments go to the core as a list, never through a shell. Prompt text
  travels in the `run` message, never on a command line.
- `Prompt.from_file` stays in the SDK: a regular file, a read of at most
  1 MiB plus one byte that rejects any overflow, strict UTF-8, using the application's own access. The core
  never opens prompt files.
- Discovery reads a trusted environment (PATH, HOME, platform install
  roots) that is kept separate from the sanitized environment given to
  every probe and run. Discovery fixtures cover the search order.
- The CLI's help must declare every option about to be passed, and the
  subscription sign-in is checked, before the prompt is sent.
- `workspace_read` stays limited to macOS. Linux and Windows refuse it
  ("Workspace reads require macOS."). The Codex project-config refusal and
  the Claude capability checks on init carry over unchanged.
- Prompts, provider output and tool output are data. Raw provider records
  and stderr stay out of protocol errors and default logs.
- The project never signs its binaries with an Apple or Microsoft
  identity. The only signature is the ad hoc one the Rust linker adds on
  macOS arm64, which the OS requires to launch native code. Gatekeeper can block a
  quarantined download and Windows Smart App Control can block unsigned
  executables. The install guide documents both and how to check for them.

## Failure cases

| Case | Handling |
| --- | --- |
| Core binary missing, not executable or wrong platform | Failed result with `core_error` and an actionable message. No provider process starts. |
| Core failure during `list_providers` | The usual two entries, `codex` then `claude`, each with `error.code` `core_error`. |
| `hello` missing within the budget, malformed or incompatible | `core_error`. No provider process has started, so the SDK kills the core on every platform. |
| Core exits without `finished` | The SDK synthesizes the terminal result described under deadlines and cancellation. Provider cleanup follows [process containment](#process-containment), including its residual risk. |
| Oversized or unterminated frame from the core | `core_error`, then cleanup. |
| Oversized or malformed frame from the SDK | `invalid_request` from the core, after cleanup when a provider was running. See [frame errors](protocol/transport.md#frame-errors). |
| SDK host dies | stdin EOF reaches the core, which kills every provider group or closes its job, then exits. |
| Consumer stops reading events | The SDK keeps draining core stdout and applies `stream_truncated`. |
| Deadline | Enforced by the core, which confirms provider cleanup before `finished`. The SDK's 30 second ceiling catches a hung core. |

New error code: `core_error`. Adding it is a minor contract change and goes
into the changelog.

## Packaging and core resolution

| Ecosystem | Package | Core location |
| --- | --- | --- |
| Python | One wheel per platform tag. | Package data at `agent_subprocess/_core/agent-subprocess-core[.exe]`, resolved relative to the module. No console script. |
| Node | A TypeScript package plus one tarball per platform. | Inside the platform package. Before registry publishing, each GitHub Release carries one installable tarball per platform that includes the core. A missing core is a `core_error` that names the expected package. |
| .NET | One NuGet package. | Packed under `runtimes/{rid}/native/`. The resolver checks `runtimes/{rid}/native/` below the app base directory, then the base directory itself, which covers framework-dependent and RID-specific publish. A build target in the package sets the Unix executable bit at build and publish time, so startup works from read-only output. Tests cover both layouts. |

The targets are macOS arm64, Linux x64 and arm64 (static musl), and Windows
x64 and arm64. Each target gets a smoke test that installs the
packaged artifact on a clean machine without Rust and runs a fake CLI.

Core, protocol and every SDK shipped at that point release together under
one version number. Each SDK pins the exact core version it bundles.

Artifacts go to GitHub Releases only. The project does not publish to
PyPI, npm or NuGet.

## Repository layout

```
core/              Rust workspace
  crates/core/     the agent-subprocess-core binary
  crates/fake-cli/ scripted stand-in for codex and claude, used by tests
protocol/
  schema/          JSON Schema 2020-12 for every message
  conformance/     cases: request, fake CLI script, expected events and result
sdks/python/       agent_subprocess
sdks/node/         planned: TypeScript ESM package and platform packages
sdks/dotnet/       planned: AgentSubprocess, net8.0
examples/python/   Python example projects
docs/              shared docs and the Python API contract
```

The Python package lives in `sdks/python/src/agent_subprocess`.

## Testing

- Provider-independent behavior uses the Rust `fake-cli`, so tests need no
  Python, Node or accounts. Cases cover argument construction, event
  decoding, error classification, discovery order, deadlines, cancellation,
  overflow, frame caps, handshake failures and process cleanup.
- Each SDK runs every conformance case through the real core with a small
  runner: `unittest` for Python. The planned runners are `node:test` and
  xUnit.
- CI runs the core and the Python SDK on macOS 26 (Apple Silicon), Windows
  and Linux with Python 3.11 and 3.15.
  Build and publish jobs use 3.11. A later SDK adds its own runtime versions.
  Offline coverage on an OS is reported separately from live provider evidence.
- Live checks stay opt-in on an authorized host and record the installed CLI
  versions. Claude Code text deltas and snapshots stay in parity coverage.
  Live Claude Code checks use Haiku only.

## Delivery order

Each phase is one or more PRs into `dev` with independent review.

1. **Protocol and conformance (done).** `protocol/schema`,
   `docs/protocol/overview.md` and conformance cases taken from the behavior of the
   0.3 Python package.
2. **Rust core at parity (done).** `agent-subprocess-core` and `fake-cli`
   pass the conformance cases and the fault tests on macOS, Windows and
   Linux.
3. **Release pipeline (done).** Core builds and Python wheels for the
   [release targets](maintain/ci-and-dependencies.md#release-assets). The wheels bundle the
   core and undergo clean-install smoke tests. The first published release
   assets came with `0.4.0`.
4. **Python cutover (shipped in 0.4.0).** The Python SDK runs on the
   core with the same public API. Release notes name the supported targets,
   the install command for the release wheels, and `v0.3.0` as the rollback
   pin. A Git, source or sdist install carries no core: it installs, and
   operations that need the core return `core_error` until
   `AGENT_SUBPROCESS_CORE_PATH` names a core built with a Rust toolchain.
   The installed candidate proves through the public SDK that it delegates
   to the bundled core: `hello` is observed and the fake CLI records the
   core as its parent.
5. **Explicit resume (0.5.0).** Resume of a persistent native session by ID,
   built once in the core and exposed in Python first.
6. **Interactive sessions (0.5.0 and 0.5.1).** The `session` operation and the
   `user_cli` profile in the core, public in Python first, released with
   resume. Version 0.5.1 adds elevated modes and ephemeral chat. Provider
   support is on only when its checks pass. C# and Node.js inherit these
   features from the core.
7. **Bug fixes.** Fix known bugs in the released core and Python SDK.
8. **Linux and Windows verification.** Live workflow checks are recorded
   alongside macOS results in the [provider guide](reference/support-table.md#feature-support). Evidence
   applies only to the tested routes.
9. **Python workflow features (0.6.0).** Final JSON Schema output, opt-in
   Codex task reports and explicit Claude answer deltas on verified routes.
   Claude task reports were still unqualified in 0.6.0 (#142). Clean Codex
   runs provide snapshots. Version 0.7.0 added configured ephemeral runs,
   native deltas and `auto_deny` for both providers on macOS, Linux and Windows.
   Version 0.8.0 adds configured Claude `auto_approve` for eligible workspace
   file tools on those OSes. Codex follows with new files and edits inside the
   workspace.
   Native Claude Code terminal handoff passed in both directions with a
   pre-trusted workspace.
   [evidence](evidence/interactive.md#claude-code-terminal-handoff).
   Version 0.9.0 adds separate authentication and trust operations over
   stdio. The core leaves credentials with the CLI and requires the host
   to enforce a maintenance window for trust operations.
   Version 0.10.0 adds a standalone installer operation, Claude GUI
   sign-in and negotiation of detailed authentication inventory. Version
   0.11.0 extends Claude GUI sign-in to macOS Aqua sessions.
   [Protocol](protocol/auth.md#host-authentication)
   Version 0.12.0 adds typed run usage, a native turn limit for Claude on
   macOS, the CLIs' model catalogs and Codex family selectors in configured
   runs. [Feature support](reference/support-table.md#feature-support)
   Version 0.13.0 adds app-only Claude runs and sessions on the core's own relay, with
   several app servers and an app system prompt. It also adds usage for each
   chat turn, the reported authentication source, Claude image input and the
   subscription usage guard, and installs the CLIs on macOS arm64.
   [App tools](reference/app-tools.md#app-tools)
   Version 0.14.0 adds Codex image input.
   [Image input](reference/images.md#provider-image-support)
   Version 0.15.0 adds configured Codex `auto_approve` for new files and edits
   inside the workspace.
   [Approval policies](reference/auto-approve-scope.md#optional-approval-policies)
   Claude reports are supported on macOS for fresh ephemeral, fresh
   persistent and resumed `prompt_only` runs. Both providers support schemas
   on those routes on macOS, Linux x64 and Windows 11.
   [Provider guide](reference/structured-output.md#provider-schema-support)
10. **C# SDK (planned).** `Client.RunAsync`, `Client.Start` returning a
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

## Owner decisions

- Releases go to GitHub Releases only.
- Binaries are never signed with a developer identity. The linker's ad hoc
  signature on macOS arm64 stays, because the OS needs it to run them.
