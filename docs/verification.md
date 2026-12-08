# Verification

Install the package in an isolated environment using the
[README](../README.md#quick-start). In a checkout, build the debug core and
set `AGENT_SUBPROCESS_CORE_PATH` to it, otherwise the example tests that
start a core are skipped. Then run the library, repository script and
example suites:

```sh
cargo build --locked --manifest-path core/Cargo.toml -p agent-subprocess-core
export AGENT_SUBPROCESS_CORE_PATH="$PWD/core/target/debug/agent-subprocess-core"
python -m unittest discover -s sdks/python/tests
python -m unittest discover -s tests
python -m unittest discover -s examples/python/analysis_job
python -m unittest discover -s examples/python/stream_run
```

Set `AGENT_SUBPROCESS_REQUIRE_CASES=1`, as CI does, to fail instead of skip
when a case or the core is missing.

The library suite includes the shared
[conformance cases](protocol.md#conformance-suite). They need the Rust fake
CLI: with `cargo` on `PATH` the suite builds it, otherwise set
`AGENT_SUBPROCESS_FAKE_CLI` to a built binary or the process cases are
skipped. Run `cargo test` in `core/` to check the fake CLI, the protocol
schemas and every case file.

The [provider guide](providers.md) records the versions exercised in live
smoke tests. The checks below describe the evidence a release needs.

## Library checks

Use synthetic child processes and event fixtures so the normal test suite
runs without provider credentials or inference.

| Area | Acceptance check |
| --- | --- |
| Request | The correct binary receives the caller's model, effort, working directory and prompt. Cover inline content, a trusted prompt file and provider-side workspace reads. Unsupported settings stop before launch. |
| Process | Independently drain stdout and stderr. A result-only call and a slow or disconnected event consumer can complete or clean up according to the documented stream policy. |
| Events | Parse split reads and multiple records in a read. Preserve event order. Handle unknown events and explicitly fail on missing or malformed required terminal data. Assert one terminal outcome for success, failure, cancellation and timeout. |
| Lifecycle | Cover a missing executable, early exit, deadline and cancellation during startup and streaming. Verify cleanup of owned subprocesses within each supported platform's guarantees. |
| Permissions | Run in a disposable workspace with synthetic inherited hooks and MCP configuration. Verify denial of writes, reads outside the approved workspace, and agent-initiated network access. Use only fixture files and local test endpoints. Check that restricted profiles suppress inherited capabilities and refuse unsupported hosts or CLIs. |
| Structured data | When schemas ship, cover valid and invalid final output and malformed or unauthorized progress reports. Keep provider diagnostics out of answer and report payloads. |

Run opt-in smoke checks on macOS, Windows and Linux with the supported CLIs
and an authorized account. Use synthetic data and select `--model haiku`
explicitly for every live Claude Code test. Run the same small analysis
task with each provider, including a non-Git workspace, and verify the final
answer and the advertised events. Repeat permission and cancellation checks
on each supported combination. Record versions and results in the
compatibility guide. A fake process tests the wrapper. Actual CLI smoke
results establish runtime compatibility.

The Windows workflow runs the installed package and fixture suites without
provider credentials. It can run on a `dev` revision through manual dispatch,
or on the exact pull request head when the `run-windows-tests` label is
applied. The job uses a private GitHub-hosted runner allocation.

Pull requests targeting `dev` or `main` automatically run the core tests,
the installed-package suite with the conformance cases, the example suite
and `scripts/package.py check-source` on Linux, Windows and macOS. These
jobs use fake executables and synthetic account responses. Pull requests
into `main` also build and smoke test the release artifacts; see
[release assets](versioning.md#release-assets) for when other runs do.
Review all `Release checks` results before approving a release PR. Signed-in provider checks run on an
authorized local host.

Run the core tests from `core/` with `cargo test --locked`. They build the
core and the fake CLI and cover:

- the unit tests;
- every conformance case in `protocol/conformance`, run through a Rust
  harness that acts as a minimal SDK;
- the fault tests in `core/crates/core/tests/faults.rs`, which also cover
  handshake and frame cap cases.

Set `CONFORMANCE_FILTER` to a substring of a case name to run a subset, and
`AGENT_SUBPROCESS_FAKE_CLI` to reuse a fake CLI you built. The tests steer
the core through `AGENT_SUBPROCESS_CORE_TEST_*` variables (see
`core/crates/core/src/hooks.rs`). Only debug builds read them, so a release
core ignores them.

To test a prebuilt release core, set `AGENT_SUBPROCESS_RELEASE_CORE` to it
and run the conformance tests (`cargo test --release --test conformance`).
They then also run `release_core_ignores_test_hooks`, which sets hooks that
would fail the run and expects a normal result. The fault tests need a
debug core. `AGENT_SUBPROCESS_REPOSITORY` points a harness binary that runs
away from its checkout at the `protocol/` files. The release smoke tests use
both with the harness from the build job, on runners without Rust; see
[release assets](versioning.md#release-assets).

Release automation tests use synthetic GitHub responses. Before approving a
release PR, check the six **Build artifacts** smoke jobs. After an approved
version bump reaches `main`, open the **Publish release** run. Verify the
tag points to the merged commit, the notes match `CHANGELOG.md` and the
release lists six wheels, the sdist, six cores and `SHA256SUMS`.

## Consuming project checks

- Start with a fixture request through the application's normal entry
  point. On an authorized personal setup, opt in to a live check with
  synthetic data. Verify the model and workspace selection and confirm the
  result displays even when a provider offers no answer deltas.
- Exercise a missing runtime, rejected workspace and timeout. Confirm
  failures appear in the app's normal error path without exposing provider
  diagnostics.
- For background jobs, check cancellation, event ownership and duplicate
  delivery using the app's existing job and attempt IDs. Verify each retry
  creates a separate run and that the queue records the terminal state.
- For embedded chat, disconnect mid-run and check the cleanup or durable
  worker behavior selected by the app. Test rendering with synthetic HTML
  and confirm the app renders it according to its content policy.
- If structured results can trigger downstream work, submit a schema-valid
  but unauthorized result and verify the application refuses the action.
