# Changelog

## Unreleased

### Changed

- Accept any installed Codex and Claude Code version. Exact version checks are
  replaced by a check that each CLI's help declares the options the operation
  passes. A CLI without them reports `unsupported_setting` with their names.
  See `docs/providers.md` for what this check does not detect.
- Run `codex exec` with `--strict-config`.
- Pass Codex settings with `--config` instead of `-c`.
- Report `permission_denied`, not `cli_missing`, when discovery finds only a
  CLI the host refuses to launch, also behind the Windows bootstrap.
- Deny the temporary directories in the Codex `workspace_read` profile, except
  for a workspace inside them.
- Remove `cli_versions` from the protocol's `hello` message. This is a change
  before the first release of protocol version 1.

### Added

- Specify version 1 of the core wire protocol in `docs/protocol.md`, with
  JSON Schemas for every message in `protocol/schema`. The protocol adds
  the `core_error` code, which the Python package does not report yet.
- Add a shared conformance suite in `protocol/conformance` and a Rust fake
  CLI in `core/crates/fake-cli`. The Python test suite runs the cases that
  apply to its host against the current package; the process cases need
  the fake CLI, built with cargo or named by `AGENT_SUBPROCESS_FAKE_CLI`,
  and are skipped without it. Release checks now run the core tests and
  the conformance cases on pull requests into `dev` and `main`.
- Add the `agent-subprocess-core` binary in `core/crates/core`. It speaks
  protocol version 1 and matches the Python package's adapters, discovery,
  subscription checks and process cleanup. No SDK uses it yet. Its tests
  run the conformance cases and fault tests on Linux, macOS and Windows.
  The fake CLI can run `before` steps in account probes.

### Fixed

- Report the real outcome when a CLI exits at once after an answer overflow.
  On macOS, stopping the exited process group raised a permission error that
  surfaced as `permission_denied`. The Python package now also waits for the
  group to empty, which could take a moment after the CLI exited.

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
