# Changelog

## Unreleased

### Changed

- Run every Python operation on the bundled `agent-subprocess-core`
  through protocol version 1. The pure Python provider runtime is
  removed; the public API is unchanged. Results now report `core_error`
  when the core is missing, breaks the protocol or misses the 30 s
  watchdog. `AGENT_SUBPROCESS_CORE_PATH` names a built core instead of
  the bundled one; an empty or relative value raises `ValueError`. A
  relative or empty `cwd` resolves against the host's working directory.
  The core process has one owner from launch until it is reaped and its
  pipes are closed, an SDK thread that reaps it whether or not the event
  loop still runs and closes the pipes of a loop the caller closed. After a
  watchdog expiry on POSIX, cleanup stays with the core and is not
  awaited, and no operation state stays alive. On Windows the SDK kills
  the core at expiry and waits for the exit; a core the OS refuses to
  kill is left to its owner thread as on POSIX. Requests the wire
  cannot carry settle before the core starts; an unknown provider and a
  permission profile that is not text stay `unsupported_setting`, and a
  directly built `Session` still resolves a relative program against the
  host's working directory when its operation is prepared. A valid
  `finished` returns while the core may
  still be exiting. A shut-down event loop counts as a cancel: the SDK
  serves the core until it exits or the watchdog expires, and a session
  nobody awaited still publishes its result. The SDK sends the budget left at
  its write, and the core counts it from the receipt of the complete
  request frame, so only pipe transit goes uncounted. A request still
  being written at the deadline is aborted, and a request whose budget ran
  out in transit times out before any setting is checked. A CLI that exited
  within the budget succeeds even when its cleanup ends past the deadline.
  The core's own output cap can give
  `stream_truncated` while the SDK queue has room.
- Move the Python package to `sdks/python`. Git installs of revisions
  that contain `sdks/python/pyproject.toml` need `#subdirectory=sdks/python`
  in the URL.
- Install from a release wheel to get the core. Download the wheel for your
  platform, check it against `SHA256SUMS` and install the file, for example
  on macOS arm64:
  `python -m pip install ./agent_subprocess-0.4.0-py3-none-macosx_11_0_arm64.whl`.
  A source, Git or sdist install has no core: operations that need it return
  `core_error` until `AGENT_SUBPROCESS_CORE_PATH` names a built one, and
  invalid requests keep their documented errors. `v0.3.0` is the pure Python
  rollback pin.
- A terminal Ctrl-C reaches only the host process, whose cancellation closes
  the run. When the host process dies, the core stops the provider processes.
  On macOS and Linux, killing the core itself can leave some of them running;
  see `docs/providers.md`.
- Move the offline example to `examples/python/analysis_job` and add a
  streaming example in `examples/python/stream_run`.
- Accept any installed Codex and Claude Code version. Exact version checks are
  replaced by a check that each CLI's help declares the options the operation
  passes. A CLI without them reports `unsupported_setting` with their names.
  See `docs/providers.md` for what this check does not detect.
- Run `codex exec` with `--strict-config`.
- Pass Codex settings with `--config` instead of `-c`.
- Report `permission_denied`, not `cli_missing`, when discovery finds only a
  CLI the host refuses to launch, also behind the Windows bootstrap, and
  prefer that denial over other launch errors.
- Read `--version` only for the provider inventory, after the other checks and
  for at most 5 seconds. Runs no longer probe it.
- Deny the temporary directories in the Codex `workspace_read` profile, except
  for a workspace inside them.
- Remove `cli_versions` from the protocol's `hello` message. This is a change
  before the first release of protocol version 1.

### Added

- Specify version 1 of the core wire protocol in `docs/protocol.md`, with
  JSON Schemas for every message in `protocol/schema`. The protocol adds
  the `core_error` code.
- Add a shared conformance suite in `protocol/conformance` and a Rust fake
  CLI in `core/crates/fake-cli`. The Python test suite runs the cases that
  apply to its host against the current package; the process cases need
  the fake CLI, built with cargo or named by `AGENT_SUBPROCESS_FAKE_CLI`,
  and are skipped without it. Release checks now run the core tests and
  the conformance cases on pull requests into `dev` and `main`.
- Add the `agent-subprocess-core` binary in `core/crates/core`. It speaks
  protocol version 1 and matches the Python package's adapters, discovery,
  subscription checks and process cleanup. Its tests
  run the conformance cases and fault tests on Linux, macOS and Windows.
  The fake CLI can run `before` steps in account probes.
- Build release assets for six targets: macOS arm64 and x64, Linux x64 and
  arm64 (static musl) and Windows x64 and arm64. Each Python wheel bundles
  the core at `agent_subprocess/_core/`. Smoke tests install each wheel on a clean runner of
  its platform and run the conformance cases against the bundled core.
  Releases attach the wheels, the sdist, the cores and `SHA256SUMS`, and
  become public only after every uploaded file matches by SHA-256. The
  sdist leaves out the repository tests. A
  manual run of the release workflow is a dry run.

### Fixed

- Report the real outcome when a CLI exits at once after an answer overflow.
  On macOS, stopping the exited process group raised a permission error that
  surfaced as `permission_denied`. The core owns the provider process group:
  it reaps the group leader only after cleanup, so the group ID cannot be
  reused while it is signalled, and it retries a forced stop until the group
  is confirmed gone. A host whose process table it cannot read fails with
  `provider_error` before any CLI starts.
- Count an exit status above 255 by its low byte on macOS, as `waitpid` and Linux report it.

## 0.3.0

- Rename the Python distribution to `agent-subprocess` and the import to
  `agent_subprocess`. Update dependency declarations and imports when
  upgrading from an earlier release.
- Publish the library and documentation under the MIT license.
- Add a one-command offline example and guides for people and agents
  integrating the library.

## 0.2.1

- Publish a GitHub source tag and release notes automatically after an
  approved version bump reaches `main`.
- This first tagged release includes cross-platform CLI discovery,
  subscription checks, provider inventory and the offline example.

## 0.2.0

- Discover supported Codex and Claude Code installations through PATH and
  known native, Homebrew, WinGet, npm and macOS desktop layouts.
- Check subscription sign-in before sending a prompt. Distinguish missing
  sign-in, unsupported account types and unavailable status.
- Report installed CLI paths, versions, sign-in state and available quota
  windows through `Client.list_providers()`.
- Run Python sessions on Windows with a Win32 Job Object for process-tree
  cleanup. Prompt files and offline examples work on macOS, Windows and Linux.

## 0.1.0

- Run pinned Codex and Claude Code CLIs from Python on macOS and Linux.
- Stream activity and answer updates, wait for the terminal result, and
  cancel or time out a run.
- Support inline and file-backed prompts, with `workspace_read` on verified
  macOS CLI versions. Include an offline integration example.
