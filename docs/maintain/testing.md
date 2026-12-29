# Test the library

Run offline fixture suites before qualifying live provider routes.

Use the checkout's `src/core/target` directory for local Cargo builds and tests.
Build scripts that set `CARGO_TARGET_DIR` must reuse a stable directory
outside temporary storage across runs. The dev and test profiles keep
debug line tables and disable incremental compilation to save disk space.

1. Install the package in an isolated environment using the [README](../../README.md#quick-start).
2. In a checkout, build the debug core with its test fixtures and set `AGENT_SUBPROCESS_CORE_PATH` to it, otherwise the example tests that start a core are skipped.
   - The script needs `cargo` on `PATH` and copies the core to `src/core/target/fixtures`, where a plain `cargo build` does not replace it.
   - With the variable already set, the script builds nothing. The recipe clears it first.
3. Run the library, repository script and example suites:

```sh
unset AGENT_SUBPROCESS_CORE_PATH
export AGENT_SUBPROCESS_CORE_PATH="$(python tests/sdks/python/_binaries.py debug-core)"
python -m unittest discover -s tests/sdks/python
python -m unittest discover -s tests/scripts
python -m unittest discover -s tests/live
python scripts/checks/check_examples.py
```

Set `AGENT_SUBPROCESS_REQUIRE_CASES=1`, as CI does, to fail instead of skip
when a case or the core is missing.

CI runs the three suites with `python scripts/ci/run_python_tests.py`, one process per module and
several at a time. Locally, build the fixtures and export their paths and manifest first (POSIX shell):

```sh
exports="$(mktemp)"
GITHUB_ENV="$exports" python tests/sdks/python/_binaries.py fixtures --github-env
while IFS= read -r line; do export "$line"; done < "$exports"
AGENT_SUBPROCESS_REQUIRE_CASES=1 python scripts/ci/run_python_tests.py
```

- The library suite includes the shared [conformance cases](../protocol/conformance.md#conformance-suite).
- They need the Rust fake CLI: with `cargo` on `PATH` the suite builds it, otherwise set `AGENT_SUBPROCESS_FAKE_CLI` to a built binary or the process cases are skipped.
- Run `cargo test` in `src/core/` to check the fake CLI, the protocol schemas and every case file.

The [provider guide](../reference/support-table.md#feature-support) records the versions exercised in live
smoke tests. The checks below describe the evidence a release needs.

## Library checks

Use synthetic child processes and event fixtures so the normal test suite
runs without provider credentials or inference.

| Area | Acceptance check |
| --- | --- |
| Request | Correct binary receives caller's model, effort, working directory and prompt. |
| Prompt sources | Inline content, trusted prompt file and provider-side workspace reads. |
| Unsupported settings | Stop before launch. |
| Process | Drain stdout and stderr independently. |
| Stream policy | Result-only calls and slow or disconnected consumers complete or clean up according to documented policy. |
| Events | Parse split reads and multiple records in a read. Preserve event order. |
| Unknown events and terminal data | Handle unknown events; explicitly fail on missing or malformed required terminal data. |
| Terminal outcome | Exactly one for success, failure, cancellation and timeout. |
| Lifecycle | Missing executable, early exit, deadline and cancellation during startup and streaming. |
| Cleanup | Owned subprocess cleanup within supported platform guarantees. |
| Permissions | Disposable workspace with synthetic inherited hooks and MCP configuration; deny writes, reads outside approved workspace and agent-initiated network access. |
| Permission fixtures | Fixture files and local test endpoints only. |
| Restricted profiles | Suppress inherited capabilities and refuse unsupported hosts or CLIs. |
| Structured data | Valid and invalid final output; malformed or unauthorized progress reports. |
| Diagnostics | Keep provider diagnostics out of answer and report payloads. |

Configured Claude EOF tests hold writer verification pending while answer and
result frames arrive before EOF. A successful verdict must release the deferred
result; failed verification and a missing result must still fail. Fake-process
tests also check zero and nonzero exits after stdout closes.

- Run opt-in smoke checks with the supported CLIs and an authorized account.
- Live checks cover macOS, Linux x64 and Windows 11 for the routes recorded in the [provider guide](../reference/support-table.md#feature-support).
- Other platform and route combinations remain unverified.
- Use synthetic data and select `--model haiku` explicitly for every live Claude Code test.
- Run the same small analysis task with each provider, including a non-Git workspace, and verify the final answer and the advertised events.
- Repeat permission and cancellation checks on each supported combination.
- Record versions and results in the compatibility guide.
- A fake process tests the wrapper.
- Actual CLI smoke results establish runtime compatibility.

The standalone Windows workflow runs the installed package and fixture
suites without provider credentials. It can run on a `dev` revision through
manual dispatch, or on the exact pull request head when the
`run-windows-tests` label is applied. It uses the `windows-2025` runner.

Pull requests targeting `dev` or `main` automatically run these checks on
Linux, Windows and macOS 26 (Apple Silicon), with fake executables and
synthetic account responses:

- the core tests, in `Core tests` jobs of their own.
- the installed-package suite with the conformance cases, the example suite
  and `scripts/release/package.py check-source`, in the `Fixtures` jobs.

### macOS native IPC witnesses

Release checks run the native IPC witness tests serially on macOS in the Python 3.11 fixtures job, before its suites.

1. Each test starts a private NDJSON stream and waits to see a readiness beacon and the start witness before running the fixture.
2. The reader waits for the end witness and every expected record from the fixture logger PID before stopping the stream.
3. It drains both pipes and requires a counted NDJSON completion record and a clean exit.
4. It checks for drops throughout the capture and uses the logger records' monotonic timestamps to assign evidence to the window.
5. The filter selects messages tagged for that fixture, structured loss and drop events, and known loss messages from logd and securityd.
6. The stream's separate drop reporting stays enabled.

Startup, capture, and cleanup share a 60-second deadline.
Both tests must pass to establish the real-host coverage required by #107.

Run the witness tests from a checkout on macOS:

```sh
python3 -B tests/live/live_native_witnesses.py
```

### Provider audits

- Provider audits still query the log store within their 13-second query budget and campaign deadline.
- They can filter on the provider PID, which may first arrive in the provider's account reply, and require the relevant auth diagnostics or a separate provider trace.
- Moving those audits to a stream would require wider capture before the provider PID is known.

### Release checks

- Pull requests into `main` also build and smoke test the release artifacts.
- On macOS, the release smoke tests also use macOS 26.
- Older versions from 11.0 may work without test coverage.
- See [release assets](ci-and-dependencies.md#release-assets) for when other runs do.
- Review all `Release checks` results before approving a release PR.
- Signed-in provider checks run on an authorized local host.

### Console chat tests

- The [console chat tests](../examples/python/assistant_sidebar/README.md#tests) run through `scripts/checks/check_examples.py`.
- They exercise a fake App Server through the example's CLI, covering approval replies, withdrawal, provider exit with stdin open and resume.
- On POSIX they also send Ctrl-C at the approval prompt, check the native decline and verify provider exit.

### Core tests

Run the core tests from `src/core/` with `cargo test --locked`. They build the
core and the fake CLI and cover:

- the unit tests.

- every conformance case in `tests/conformance`, run through a Rust
  harness that acts as a minimal SDK.

- whole runs and sessions on a core with a 768 KiB main thread stack, because
  Windows reserves only 1 MiB and debug builds use far more than release builds.

- the fault tests in `src/core/crates/core/tests/faults.rs`, which also cover
  handshake and frame cap cases.

Set `CONFORMANCE_FILTER` to a substring of a case name to run a subset, and
`AGENT_SUBPROCESS_FAKE_CLI` to reuse a fake CLI you built. The tests steer
the core through `AGENT_SUBPROCESS_CORE_TEST_*` variables (see
`src/core/crates/core/src/base/hooks.rs`). Only debug builds read them, so a release
core ignores them.

- To test a prebuilt release core, set `AGENT_SUBPROCESS_RELEASE_CORE` to it and run the conformance tests (`cargo test --release --test conformance`).
- They then also run `release_core_ignores_test_hooks`, which sets hooks that would fail the run and expects a normal result.
- The fault tests need a debug core.
- `AGENT_SUBPROCESS_REPOSITORY` points a harness binary that runs away from its checkout at the `src/protocol/` and `tests/conformance/` files.
- The release smoke tests use both with the harness from the build job, on runners without Rust; see [release assets](ci-and-dependencies.md#release-assets).

- Release automation tests use synthetic GitHub responses.
- Before approving a release PR, check the five **Build artifacts** smoke jobs.
- After an approved version bump reaches `main`, open the **Publish release** run.
- Verify the tag points to the merged commit, the notes match `CHANGELOG.md` and the release lists five wheels, the sdist, five cores and `SHA256SUMS`.

## Consuming project checks

### Codex GUI sign-in

Use fake provider events for [Codex GUI sign-in](../guides/sign-in.md#codex-device-sign-in-from-a-gui). Exercise success and disabled device authorization (`auth_device_disabled`).

- Check that the challenge reaches only the originating user's dialog.
- Check that Open launches the validated URL only after a click.
- Closing or settling the attempt must clear the challenge.
- Check logs, telemetry and saved state for absence of the test URL and code.
- Let the SDK operation deadline elapse. Verify `timed_out` with
  `error.code == "timeout"` and check that retry starts a fresh attempt.
- Simulate the verification page reporting an expired code while the SDK
  attempt is pending. Check that the host dismisses the attempt and
  clears the old challenge before offering a fresh code.
- Click Cancel without closing the dialog. Verify that it cancels the
  pending attempt and clears the challenge.
- Close the dialog without clicking Cancel. Verify that closing cancels
  the pending attempt and clears the challenge.
- Delay cleanup and trigger both actions on the same attempt. Verify
  one cancellation request and check that retry stays disabled until
  the attempt settles.
- Use the existing [Python host auth tests](../../tests/sdks/python/test_host_auth.py)
  as fixture references. `test_discovery_and_static_refusals` verifies that
  the guarded Codex `chatgpt` browser route returns `unsupported_setting`
  without launching the CLI.

### Application behavior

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
