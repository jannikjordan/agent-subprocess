# Core design

How the core, SDKs and protocol divide the work.

## Decision

| Decision | Reason |
| --- | --- |
| One standalone Rust executable, `agent-subprocess-core` | One runtime for all SDKs. |
| Bundle a platform core and start one process per operation | Hosts need no additional language runtime. |
| Versioned JSON lines over stdio | Keep each SDK thin and idiomatic. |

| Rejected option | Why not |
| --- | --- |
| Python core spawned by other SDKs | Requires Python on every host. C# and Node.js hosts often lack it. |
| Native implementation per language with shared data and tests | Three code bases to update for each CLI change. Node.js on Windows needs a native addon to hold a per-run Job Object. |
| Linked Rust library (pyo3, napi-rs, P/Invoke) | Three binding layers and an async runtime bridged into each host. A core crash takes down the host. |
| TypeScript core compiled to one executable | Large binaries, a maturing toolchain, and native code for Windows Job Objects. |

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
| Protocol (`src/protocol/`, cases in `tests/conformance/`) | JSON Schema for every message, the protocol version, and the conformance cases every SDK and the core must pass. |

## Repository layout

```
src/core/              Rust workspace
  crates/core/         the agent-subprocess-core binary
  crates/fake-cli/     scripted stand-in for codex and claude, used by tests
src/protocol/
  schema/              JSON Schema 2020-12 for every message
src/sdks/python/       agent_subprocess
src/sdks/nodejs/       planned: TypeScript ESM package and platform packages
src/sdks/csharp/       planned: AgentSubprocess, net10.0
tests/conformance/     cases: request, fake CLI script, expected events and result
tests/sdks/python/     tests of the Python SDK
tests/live/            opt-in live checks and their harness
tests/scripts/         tests of the scripts, docs and workflows
scripts/               release, CI and check scripts
docs/                  shared docs and the Python API contract
docs/examples/python/  Python example projects
```

The Python package lives in `src/sdks/python/src/agent_subprocess`.

## Owner decisions

- Releases go to GitHub Releases only.
- Binaries are never signed with a developer identity. The linker's ad hoc
  signature on macOS arm64 stays, because the OS needs it to run them.
