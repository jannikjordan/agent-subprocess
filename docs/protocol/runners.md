# Conformance runners

Isolate each conformance case and account for every outcome.

## Runners

The shared contract of the SDK runners, the interactive case format
included, is the [SDK runner contract](runner-contract.md).

- Each case runs in a fresh temporary directory that only the current user
  can open. Scenarios and observations live there and are removed after
  the case.
- A provider without a scenario gets an override that points to a missing
  absolute path, so no case can reach an installed CLI.
- `setup.path_executables` runs a provider without an override.
  - Each entry becomes a directory on `PATH`, in order, holding an unusable file or a
    copy of the fake with a sidecar scenario.
  - `expect.observed_path` checks what each entry saw.
  - Inventory cases override every executable and cannot use this setup.
- Every process case confines discovery to its directory: `PATH`, home,
  install and package manager roots point into it, and the fixed system
  and application directories are replaced. A guard fails the case if
  discovery yields any candidate outside it, and never launches one.
- Before the first discovery-dependent case, the SDK runner proves confinement once:
  1. Verify the SHA-256 of `AGENT_SUBPROCESS_CORE_PATH` against the debug build recorded in `AGENT_SUBPROCESS_FIXTURES_MANIFEST`.
  2. Run the debug-only discovery probe (`--test-discover <provider>`).
  3. Check that the probe keeps an inert candidate on a `PATH` entry inside the case and drops one outside.
  - Otherwise those cases fail without launching; in local runs without a manifest they
    are skipped and reported as fixture skips.
- `released_locks` name files a fake process locked.
  - The runner checks them once, when it receives the terminal result (for a case that
    leaves the run scope early, when the scope exit settles it), with no grace period.
  - This proves that the leader and its descendants are gone before the result settles.
- Discovery cases describe files, environment and platform. They run
  through a test hook into discovery rather than the wire protocol. The
  Python runner patches the platform the way
  `tests/sdks/python/test_discovery.py` does.

## Release eligibility

- Release cores honor no test hook. Hook-free eligibility:
  - `run` and `list_providers`: no `setup.path_executables`, and no `AGENT_SUBPROCESS_CORE_TEST_` variable in `setup.host_env`.
  - `session` and `frames`: the same conditions, plus no `debug_only` feature from `tests/conformance/core-features.json` (the test seam).
  - On Windows, Codex fixtures marked `setup.resume_store` require a debug core to run
    against a scratch profile.
  - A core is hook-free when `AGENT_SUBPROCESS_RELEASE_CORE` names it or when cargo
    built it without debug assertions (`cargo test --release`); both entry points skip
    the same set.
  - Every provider of an eligible case gets an explicit absolute override, the fake or a
    missing path, and explicit overrides bypass discovery.
  - `PATH` and every environment-based discovery root point to an empty directory of the
    case, and a case's `host_env` may not set them.
  - The fixed system directories (such as `/usr/local/bin` and `/Applications`) are not
    environment-based and stay reachable in a release binary, which is why no eligible
    case relies on discovery.
  - The other wire cases need the debug core and are skipped and listed; the Rust
    harness asserts that the skipped set equals the rule's set.
  - Discovery cases call discovery in process with a simulated host and start no core,
    so the Rust harness runs them in every build.
  - A runner that cannot drive that hook skips them and says why.

## Python runner

- The Python runner is `tests/sdks/python/test_conformance.py`.
  - `tests/sdks/python/_binaries.py fixtures --github-env` builds the debug core, the
    fake CLI and fake-core, writes their manifest and exports
    `AGENT_SUBPROCESS_CORE_PATH`, `AGENT_SUBPROCESS_FAKE_CLI`,
    `AGENT_SUBPROCESS_FAKE_CORE` and `AGENT_SUBPROCESS_FIXTURES_MANIFEST`.
  - With `AGENT_SUBPROCESS_REQUIRE_CASES=1` (CI) every fixture must come from its
    variable; locally a missing fixture without cargo skips the cases that need it and
    the run reports them as fixture skips.
  - At the end the runner requires the passed cases to equal exactly the cases without
    an exclusion reason (host, release, feature, scope or fixture skip); the release
    smoke compares its reason-coded unpassed cases with the Rust record through
    `scripts/release/package.py`.
  - The features a runner supports come from `src/sdks/<sdk>/supported-features.json`.

## Schema validation

`cargo test` in `src/core/` validates:

- Every schema against JSON Schema 2020-12.
- `tests/conformance/codec` vectors against [`codec-vectors.schema.json`](../../src/protocol/schema/codec-vectors.schema.json). Accepted frames also match the message schema, outbound ones in compact form.
- Every `cases/` and `sdk/` file against its case schema.
- Every `jsonl` frame sample in these protocol pages against the message schema.
- It also asserts that no `sdk` case is read as a wire case.
