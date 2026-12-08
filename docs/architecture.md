# Multi-language architecture plan

Status: proposed. This plan moves Agent Subprocess from a Python-only
package to one Rust core with SDKs for Python, Node.js and C#. The
[vision](../VISION.md) states the goals. This page records the design,
the trust boundary, failure cases and the delivery order.

## Decision

Implement the session runtime once, in Rust, as a standalone executable
called `agent-subprocess-core`. Each SDK bundles the core for its platform,
starts one core process per operation and talks to it over a versioned
JSON-lines protocol on stdio. The SDKs stay thin and idiomatic.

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
| Core (Rust) | Request validation, `cwd` checks, prompt size limit, CLI discovery, exact version pins, sign-in and usage probes, argument and environment construction per provider, event decoding, answer and record caps, deadlines, cancellation, POSIX process groups and Win32 Job Objects. |
| SDK (Python, Node, C#) | Public types and API, `Prompt.from_file` with the application's own file access, locating the bundled core, starting it, draining its stdout, the 128-event queue with `stream_truncated`, cancellation and cleanup of the core process. |
| Protocol (`protocol/`) | JSON Schema for every message, the protocol version, and the conformance cases every SDK and the core must pass. |

The SDK reads the prompt file and sends text. The core never opens prompt
files, so the application's access rules apply to them.

## Protocol

One core process handles one operation: a run or a provider inventory.
Every line is one JSON object with a `type` field. The core writes only
protocol lines to stdout. Diagnostics go to stderr and stay off by default.

| Direction | Message | Purpose |
| --- | --- | --- |
| core to SDK, first line | `hello` | `protocol` (integer major), `core_version`, `cli_versions` |
| SDK to core | `run` | The request: `provider`, `cwd`, `prompt`, `model`, `effort`, `permissions`, `deadline_seconds`, optional `executable` |
| SDK to core | `list_providers` | `include_usage`, `deadline_seconds`, optional `executables` |
| SDK to core | `cancel` | Request cancellation. Closing stdin has the same effect. |
| core to SDK | `event` | `sequence`, `kind`, `text`, `activity`, matching the [session contract](session-contract.md) |
| core to SDK, last line | `finished` | The `RunResult` or the provider list |

Rules:

- The SDK checks `hello` before sending anything. A major protocol or core
  version mismatch fails with `core_error` before any provider process
  starts.
- Within a major version, changes only add optional fields. Readers ignore
  unknown fields.
- Each SDK release pins the exact core version it bundles. Core, protocol
  and all SDKs release together under one version number.
- The run ID is assigned by the SDK and passed in `run`, so events can be
  routed before the first core line arrives.
- The core keeps reading stdin while a run is active. On `cancel` or EOF it
  stops the provider process tree, emits the terminal outcome if stdout is
  still open, and exits.

## Trust boundary

- The SDK starts the core from its own package directory by absolute path.
  It never resolves the core through `PATH`. A caller can set an explicit
  absolute core path in deployment configuration for development builds.
- Arguments go to the core as a list, never through a shell. Prompt text
  travels in the `run` message, never on the command line.
- The core applies the same environment allowlist, permission profiles and
  CLI version gates as the current Python package. A setting without a
  verified mapping fails before inference.
- Prompts, provider output and tool output are data. Raw provider records
  and stderr stay out of protocol errors and default logs.
- Unsigned binaries can be blocked by macOS Gatekeeper on quarantined files
  and by Windows Smart App Control. Code signing needs Apple and Microsoft
  accounts and is an owner decision. Until then, releases document the
  limitation.

## Failure cases

| Case | Handling |
| --- | --- |
| Core binary missing, not executable or wrong platform | SDK returns a failed result with `core_error`. No provider process starts. |
| `hello` missing, malformed or incompatible | `core_error`, then the SDK kills the core. |
| Core exits without `finished` | `core_error` with the exit status. Partial text keeps its interrupted status. |
| Core killed while a CLI runs | POSIX: the core watches stdin EOF, and on Linux also sets `PR_SET_PDEATHSIG` on its own process. The SDK also kills the core's process group on cleanup. Windows: the job handle closes with the core and the kill-on-close job ends the CLI tree. |
| SDK process dies | stdin EOF reaches the core, which stops the CLI tree and exits. |
| SDK consumer stops reading events | The SDK keeps draining core stdout, so the core never blocks on writes. Live updates past 128 queued events are dropped and `stream_truncated` precedes `finished`. |
| Deadline | Enforced in the core, with the SDK holding a short grace timer as backup that kills the core. |

New error code: `core_error`. Adding it is a minor contract change and goes
into the changelog.

## Windows process containment

The core starts the CLI with `CREATE_SUSPENDED`, assigns it to a Job Object
with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, then resumes the main thread.
This replaces the Python bootstrap launcher in `_windows.py`. Nested jobs,
for example when the host itself runs inside a job, need a test on each
supported Windows version before release.

## Repository layout

```
core/              Rust workspace
  crates/core/     the agent-subprocess-core binary
  crates/fake-cli/ scripted stand-in for codex and claude, used by tests
protocol/
  schema/          JSON Schema 2020-12 for every message
  conformance/     cases: request, fake CLI script, expected events and result
sdks/python/       agent_subprocess, packaged with maturin (bin bindings)
sdks/node/         TypeScript ESM package plus per-platform core packages
sdks/dotnet/       AgentSubprocess, net8.0, core under runtimes/{rid}/native
docs/              shared docs, one page per SDK for API details
```

`src/agent_subprocess` moves to `sdks/python` in phase 3, when the Python
SDK switches to the core.

## Testing

- Provider-independent behavior uses the Rust `fake-cli`, so tests need no
  Python, Node or accounts. Cases cover argument construction, event
  decoding, error classification, discovery order, deadlines, cancellation,
  overflow and process cleanup.
- Each SDK runs every conformance case through the real core with a small
  runner: pytest, `node:test` and xUnit.
- CI runs the core and all SDKs on macOS, Windows and Linux. Python 3.11 to
  3.14, Node active LTS, .NET 8 and 10.
- Live checks stay opt-in on an authorized host with the pinned CLI
  versions. Live Claude Code checks use Haiku only.

## Distribution

| Ecosystem | Package |
| --- | --- |
| Python | Platform wheels built with maturin, which bundle the core binary. |
| Node | A pure TypeScript package plus one optional package per platform that carries the core. |
| .NET | One NuGet package with the core under `runtimes/{rid}/native/`. |

Targets: macOS arm64 and x64, Linux x64 and arm64 (static musl), Windows
x64 and arm64. Release artifacts go to GitHub Releases first. Publishing to
PyPI, npm or NuGet needs accounts and is an owner decision.

Installing from a Git tag will need a Rust toolchain for Python, so
consumers move to the release wheels in phase 3.

## Delivery order

Each phase is one or more PRs into `dev` with independent review.

1. **Protocol and conformance.** Write `protocol/schema` and
   `docs/protocol.md`. Turn the scenarios in `tests/test_sessions.py` and
   `tests/test_inventory.py` into conformance cases. Run them against the
   current Python package, which is the reference behavior.
2. **Rust core at parity.** `agent-subprocess-core` and `fake-cli` pass all
   conformance cases on macOS, Windows and Linux, including Windows cleanup
   without the Python bootstrap.
3. **Python SDK on the core.** Same public API. Ship platform wheels as
   release assets. Remove the Python runtime implementation in the same
   minor release once parity holds on all three platforms.
4. **C# SDK.** `Client.RunAsync`, `Client.Start` returning a session with
   `IAsyncEnumerable<RunEvent>`, `CancellationToken` support,
   `ListProvidersAsync`.
5. **Node SDK.** `client.run`, `client.start` with an async iterator and
   `AbortSignal`, `client.listProviders`.
6. **Release automation.** One workflow builds six core targets and all
   packages, runs the conformance suite on each OS and attaches artifacts.
   Signing and registry publishing follow the owner's decisions.

## Open owner decisions

- Code signing accounts for macOS and Windows.
- Publishing to PyPI, npm and NuGet, or GitHub Releases only.
