# Core design

How the core, SDKs and protocol divide the work.

## Decision

| Decision | Reason |
| --- | --- |
| One standalone Rust executable, `agent-subprocess-core` | One runtime for all SDKs. |
| Bundle a platform core and start one process per operation | Hosts need no additional language runtime. |
| Versioned JSON lines over stdio | Keep each SDK thin and idiomatic. |
| Reject a Python core spawned by other SDKs | Requires Python on every host. C# and Node.js hosts often lack it. |
| Reject a native implementation per language, even with shared data and tests | Three code bases to update for each CLI change. |
| Reject a native implementation per language on Windows | Node.js needs a native addon to hold a per-run Job Object. |
| Reject a linked Rust library (pyo3, napi-rs, P/Invoke) | Three binding layers and an async runtime bridged into each host. A core crash takes down the host. |
| Reject a TypeScript core compiled to one executable | Large binaries, a maturing toolchain, and native code for Windows Job Objects. |

An interactive `session` lives in the same core until the app closes it.
Each open chat holds one provider process.

| Provider | Process |
| --- | --- |
| Claude Code | One long-lived stream-json process with approvals over its control protocol |
| Codex | One App Server process with one thread |

Python exposes this operation today. The planned C# and Node.js SDKs use
the same operation without provider logic of their own.
See [interactive sessions](protocol.md#interactive-sessions).

## Responsibilities

| Component | Owns |
| --- | --- |
| Core (Rust), startup | Request validation, `cwd` checks, CLI discovery, CLI option checks, sign-in and usage probes, argument and environment construction per provider. |
| Core (Rust), runtime | Event decoding, answer and record caps, deadlines, cancellation, process containment. |
| SDK (Python today, C# and Node.js planned), API | Public types and API, `Prompt.from_file`, locating the bundled core. |
| SDK, runtime | Operation deadline, draining core stdout, 128-event queue with `stream_truncated`, cancellation and 30 second watchdog. |
| Protocol (`protocol/`) | JSON Schema for every message, the protocol version, and the conformance cases every SDK and the core must pass. |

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

## Owner decisions

| Decision | Reason |
| --- | --- |
| GitHub Releases only | Owner decision |
| No developer identity signature | Owner decision |
| Keep the linker's ad hoc macOS arm64 signature | The OS needs it to run native code. |
