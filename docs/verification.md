# Verification

Use the checkout's `core/target` directory for local Cargo builds and tests.
Build scripts that set `CARGO_TARGET_DIR` must reuse a stable directory
outside temporary storage across runs. The dev and test profiles keep
debug line tables and disable incremental compilation to save disk space.

Install the package in an isolated environment using the
[README](../README.md#quick-start). In a checkout, build the debug core with
its test fixtures and set `AGENT_SUBPROCESS_CORE_PATH` to it, otherwise the
example tests that start a core are skipped. The script needs `cargo` on
`PATH` and copies the core to `core/target/fixtures`, where a plain
`cargo build` does not replace it. With the variable already set, the script
builds nothing, so the recipe clears it first.
Then run the library, repository script and example suites:

```sh
unset AGENT_SUBPROCESS_CORE_PATH
export AGENT_SUBPROCESS_CORE_PATH="$(python sdks/python/tests/_binaries.py debug-core)"
python -m unittest discover -s sdks/python/tests
python -m unittest discover -s tests
python scripts/check_examples.py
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

## Model catalog qualification

Fake CLIs cover catalog parsing and configured Codex selection, including
refusal before a turn for a missing family. The configured Codex row requires
`resolved_model` and `actual_model` to match the newest visible `luna` ID
returned by the catalog under the run's configuration. Use Haiku for Claude
inventory and run checks. Restricted Codex rows also require equivalent
catalog isolation and effective model attestation, so restricted family
selection stays refused.

On December 21, 2026, both rows passed through the Python SDK and a debug
core on macOS arm64, a lab Linux host (x86-64) and a lab Windows host (x64).
No receipt route covers the catalog, so this section is the evidence. The
versions identify the runs.

| Host | Codex CLI | Claude Code | Codex entries | Claude entries |
| --- | --- | --- | --- | --- |
| macOS | 0.179.0 | 2.1.353 | 9 | 5 |
| Linux | 0.179.0 | 2.1.353 | 9 | 5 |
| Windows | 0.178.0 | 2.1.353 | 9 | 5 |

- Inventory: `list_providers(operation="run", include_models=True)` reported
  no catalog error. Each entry had a picker `id` and a launch `model`. On
  macOS, the Claude entries `default` and `opus` shared one ID, no ID had a
  context suffix such as `[1m]` and `context_window` was absent.
- Family selector: a configured `user_cli` run in a synthetic trusted
  workspace with `model="luna"` and low effort succeeded. Each catalog held
  `gpt-6-luna` and `gpt-5.6-luna`, and `resolved_model` and `actual_model`
  were both `gpt-6-luna`.
- Configuration: on Linux and Windows, trust was granted and revoked through
  the SDK, and the Codex `config.toml` hash matched before and after.

## Authentication source qualification

`tests/test_live_auth_source.py` checks the reported category on a machine
that is signed in with subscriptions. It uses Haiku and `gpt-6-luna` at low
effort and prints only statuses and categories. The chat and configured rows
need a scratch workspace that both CLIs already trust.

```sh
AGENT_SUBPROCESS_CORE_PATH="$PWD/core/target/debug/agent-subprocess-core" \
AGENT_SUBPROCESS_LIVE_AUTH_SOURCE=1 \
AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE=/path/to/trusted/workspace \
PYTHONPATH=sdks/python/src:tests python3 -m unittest -v test_live_auth_source
```

All rows passed on December 23, 2026 on macOS arm64, Linux x86-64 and Windows
x64 with a debug core, Claude Code 2.1.357 and Codex CLI 0.180.0. The Windows
rows ran in a desktop session.

| Row | Claude | Codex |
| --- | --- | --- |
| Inventory | `subscription` | `subscription` |
| Restricted `prompt_only` run | `subscription` | `subscription` |
| Configured run | `subscription` | `subscription` |
| App-only run | `subscription` | Not available |
| Ephemeral app-only session, one turn | `subscription` | Not available |
| Ephemeral chat, one turn | `None`, as documented | `subscription` |

On the same day on macOS, Claude Code 2.1.357 started with a synthetic
`ANTHROPIC_AUTH_TOKEN` and no prompt. Its `initialize` reply still described the
stored subscription and named no token source. Claude chat therefore reports no
category.

API-key accounts, account changes and late contradictions are covered with fake CLIs only.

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
| Structured data | Cover valid and invalid final output and malformed or unauthorized progress reports. Keep provider diagnostics out of answer and report payloads. |

Configured Claude EOF tests hold writer verification pending while answer and
result frames arrive before EOF. A successful verdict must release the deferred
result; failed verification and a missing result must still fail. Fake-process
tests also check zero and nonzero exits after stdout closes.

Run opt-in smoke checks with the supported CLIs and an authorized account.
Live checks cover macOS, Linux x64 and Windows 11 for the routes recorded
in the [provider guide](providers.md). Other platform and route combinations
remain unverified. Use synthetic data and select `--model haiku`
explicitly for every live Claude Code test. Run the same small analysis
task with each provider, including a non-Git workspace, and verify the final
answer and the advertised events. Repeat permission and cancellation checks
on each supported combination. Record versions and results in the
compatibility guide. A fake process tests the wrapper. Actual CLI smoke
results establish runtime compatibility.

The standalone Windows workflow runs the installed package and fixture
suites without provider credentials. It can run on a `dev` revision through
manual dispatch, or on the exact pull request head when the
`run-windows-tests` label is applied. It uses the `windows-2025` runner.

Pull requests targeting `dev` or `main` automatically run the core tests,
the installed-package suite with the conformance cases, the example suite
and `scripts/package.py check-source` on Linux, Windows and macOS 26
(Apple Silicon). These jobs use fake executables and synthetic account
responses.

Release checks run the native IPC witness tests serially on macOS before
the fixture suites. Each test starts a private NDJSON stream and waits to
see a readiness beacon and the start witness before running the fixture.
The reader waits for the end witness and every expected record from the
fixture logger PID before stopping the stream. It drains both pipes and
requires a counted NDJSON completion record and a clean exit. It checks
for drops throughout the capture and uses the logger records' monotonic
timestamps to assign evidence to the window. The filter selects messages
tagged for that fixture, structured loss and drop events, and known loss
messages from logd and securityd. The stream's separate drop reporting
stays enabled. Startup, capture, and cleanup share a
60-second deadline. Both tests must pass to establish the real-host
coverage required by #107.

Provider audits still query the log store within their 13-second query
budget and campaign deadline. They can filter on the provider PID, which
may first arrive in the provider's account reply, and require the relevant
auth diagnostics or a separate provider trace. Moving those audits to a
stream would require wider capture before the provider PID is known.

To run them from a checkout on macOS,
use `PYTHONPATH=scripts python3 -B tests/live_native_witnesses.py`.

Pull requests into `main` also build and smoke test the release artifacts.
On macOS, the release smoke tests also use macOS 26. Older versions from
11.0 may work without test coverage.
See [release assets](versioning.md#release-assets) for when other runs do.
Review all `Release checks` results before approving a release PR. Signed-in provider checks run on an
authorized local host.

The [console chat tests](../examples/python/assistant_sidebar/README.md#tests)
run through `scripts/check_examples.py`. They exercise a fake App Server
through the example's CLI, covering approval replies, withdrawal,
provider exit with stdin open and resume. On POSIX they also send Ctrl-C
at the approval prompt, check the native decline and verify provider exit.

Run the core tests from `core/` with `cargo test --locked`. They build the
core and the fake CLI and cover:

- the unit tests;
- every conformance case in `protocol/conformance`, run through a Rust
  harness that acts as a minimal SDK;
- whole runs and sessions on a core with a 768 KiB main thread stack, because
  Windows reserves only 1 MiB and debug builds use far more than release builds;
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
release PR, check the five **Build artifacts** smoke jobs. After an approved
version bump reaches `main`, open the **Publish release** run. Verify the
tag points to the merged commit, the notes match `CHANGELOG.md` and the
release lists five wheels, the sdist, five cores and `SHA256SUMS`.

## Interactive approval policy qualification

Run `SessionPolicyQualification` in `tests/test_live_session_policy.py` on
each provider and OS to qualify fresh ephemeral `ask` sessions with
`auto_deny`. Set `AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE` to an absolute,
disposable workspace already trusted by the CLI. Set
`AGENT_SUBPROCESS_LIVE_SESSION_CLAUDE` or `AGENT_SUBPROCESS_LIVE_SESSION_CODEX`
to the absolute path to the installed, signed-in CLI. The test selects
Haiku or `gpt-6-luna` with low effort, respectively.
For Codex, grant native workspace trust first with
`Client.grant_workspace_trust`. Without it, opening the session fails with
the reason `workspace_untrusted`.

Set `AGENT_SUBPROCESS_CORE_PATH` to the candidate core and `PYTHONPATH` to
`sdks/python/src`. Run the provider's `test_<provider>_manual` method first.
For the automatic check, stage the proposed evidence row on the local
qualification candidate, regenerate the tables with
`python3 scripts/gen_protocol_tables.py write`, and rebuild the core.
Select a method from the repository root
with `python3 -m unittest tests.test_live_session_policy.SessionPolicyQualification.test_codex_auto_deny`,
substituting the method for the row under test.

Each row must expose one approval card and one resolution. The manual
acceptance must create the marker file. Automatic refusal must leave it
absent. The first turn must end `completed` after manual acceptance,
`deny` or `decline`, and `interrupted` after `cancel`. The second turn
must end `completed` in the same session without requesting approval.
A write with no approval card gives no qualification evidence. Retain the
JSON row, including the refusal choice and first-turn outcome, along with
the tested CLI version and platform. Keep prompts, answers and account
data out of the receipt.

Keep the evidence row only after both methods pass for the same provider
and OS. In `protocol/run-evidence.json` under `policy_routes`, use
`feature="approval_policy"`, `operation="interactive"`, `mode="ask"`,
`retention="ephemeral"`, `policy="auto_deny"`, `status="PASS"` and
`enabled=true`. Set `provider` to `claude` or `codex`, `os` to `darwin`,
`linux` or `win32`, and `receipt` to the observed result.

## Interactive release evidence

Version 0.5.1 ships all four provider and mode pairs. Version 0.5.0 kept
them out of release inventory and refused them with `unsupported_setting`.
On 2026-12-14, all four rows passed on macOS. Each launched one ephemeral
session and completed one file-writing turn with zero manual approvals. The run used
revision `45db5c8`. [`scripts/live-elevated-direct`](../scripts/live-elevated-direct)

| Row | Provider CLI | Model | Mode | Result |
| --- | --- | --- | --- | --- |
| `C-A` | Claude Code `2.1.346` | Haiku | `auto_review` | Pass |
| `C-F` | Claude Code `2.1.346` | Haiku | `full_access` | Pass |
| `X-A` | Codex CLI `0.177.4` | `gpt-6-luna` (low) | `auto_review` | Pass |
| `X-F` | Codex CLI `0.177.4` | `gpt-6-luna` (low) | `full_access` | Pass |

All four rows recorded `isolation=none`. The runner and the library add no
isolation. Codex `auto_review` still uses Codex's own `workspace-write`
sandbox. Codex `full_access` disables Codex's sandbox. The app supplies
any independent isolation it needs. Fake CLI tests also cover resume,
mode switches and approval handling. Release conformance checks inventory
and session admission. Debug conformance switches off evidence rows to
verify `unsupported_setting` before launch or mode switch.

The separate Codex `ask` cold-resume check passed on CLI 0.177.0. A fresh
App Server resumed the native thread ID. Its resume response included
`environments`. The core verified the local workspace and exact runtime
roots with a same-connection metadata read before the first turn,
which completed. Fake CLI tests cover the fallback when the resume
response omits `environments`. [Provider versions](providers.md#interactive-compatibility)

Codex terminal UI handoff passed in both directions on CLI 0.175.0. The
0.177.0 check verified handoff via `codex exec resume`. The terminal UI
rerun was inconclusive. [0.5.0 release scope](../CHANGELOG.md#050)

### Claude Code terminal handoff

On December 16, 2026, both directions passed on macOS with Claude Code
2.1.348 and explicit `haiku`, using the Python SDK at revision `1cf9bdb`.
The canonical workspace had already been trusted in the terminal UI. All
steps used the same authorized account, workspace and native store, with
one writer at a time:

1. A persistent Python `ask` chat completed a turn containing a synthetic
   value, retained its native session ID and closed through `SessionFinished`.
2. The real terminal UI, launched with `claude --model haiku --resume <id>`,
   recalled that value in a new answer and stored a second synthetic value.
   It used the same native session ID without a fork, then exited.
3. A fresh Python client resumed the same ID, recalled the terminal turn's
   value, completed its turn and closed.

This check establishes both directions on macOS with a pre-trusted workspace.

### Interactive rows on Linux and Windows (2026-12-18)

A driver exercised the public Python SDK with synthetic prompts and fresh
scratch workspaces. It used the release build of core v0.8.0 and the SDK
from revision `1db7acc`. Codex used a process-local workspace trust entry.

| Platform | Tested with Claude Code, Haiku | Tested with Codex, `gpt-6-luna` (low) |
| --- | --- | --- |
| Linux x64 (Debian 13) | `2.1.352` | `0.179.0` |
| Windows 11 | `2.1.351` | `0.178.0` |

| Check | Linux Claude | Linux Codex | Windows Claude | Windows Codex |
| --- | --- | --- | --- | --- |
| Persistent chat, two turns with recall | Pass | Pass | Pass | Pass |
| Interactive resume with the same native ID and recall | Pass | Pass | Pass | Pass |
| Ephemeral chat | Pass | Pass | Pass | Pass |
| `ask`, approved write succeeds and deny or cancel leaves no file | Pass | Pass on retry | Pass | Pass |
| `accept_edits`, write with zero host approvals | Pass | Pass | Pass | Pass |
| `plan`, mode attested and no target file written | Pass | Pass | Pass | Pass |
| `auto_review`, write with zero host approvals | Pass | Pass | Pass | Pass |
| `full_access`, write with zero host approvals | Pass | Pass | Pass | Pass |
| Switch from `ask` to `accept_edits` in a persistent chat | Pass | Pass | Pass | Pass |
| SDK to native CLI and back with the same native ID | Pass (TUI) | Pass (`exec resume`) | Pass (print-mode resume) | Pass with note (`exec resume`) |

- Both Codex `ask` checks used cancel and both Claude checks used deny.
  Linux Codex `ask` produced no approval card on the first attempt. The
  sandbox denied the write. Explicitly requesting escalation produced
  command approval cards on retry. Accept wrote the file and cancel
  interrupted the turn without writing it.
- Claude `plan` requested a plan exit, which the app denied. Claude wrote
  its plan file and left the workspace target absent. Codex offered a patch
  approval, which the app declined. Mode switching succeeded in persistent
  chats after the first attempts returned `unsupported_operation` in
  ephemeral chats.
- Linux Claude completed TUI handoff after the driver accepted the trust
  prompt. Windows Claude used `claude -p --resume`, not the TUI. Codex
  used `codex exec resume` on both platforms, not the TUI. On Windows,
  Codex resumed the same native ID and recalled the terminal value. Two
  attempts failed the driver's strict word-order check because the prompt
  was ambiguous.
- This campaign did not test untrusted-workspace behavior, Codex TUI
  handoff, Windows Claude TUI handoff, or Claude hook and MCP isolation.
  The interactive sessions loaded the lab accounts' native configurations.

## Live checks

Live checks confirm behavior that fake CLI cases already cover. The runners
below use macOS, outside CI, with the maintainer's signed-in Claude Code and Codex
installs. Interactive checks can load the user's hooks, MCP servers and
plugins. The runners below pass additional controls. Live Claude Code
checks select `--model haiku` explicitly. Live Codex checks use `gpt-6-luna`
with low effort. Workspaces hold
synthetic files only. The harness and the checks never write, move or
delete anything in `~/.claude`, `~/.claude.json` or `~/.codex`; the CLIs
write their own session stores. Evidence records versions, outcomes and
counts, never transcripts, session or thread IDs, titles, file contents or
anything from the user's configuration.

### Claude auth status and `CLAUDE_CONFIG_DIR`

On December 19, 2026, on macOS with Claude Code 2.1.353, `claude auth status
--json` reported `loggedIn: true` when `CLAUDE_CONFIG_DIR` was unset and
`loggedIn: false` when it was set to `~/.claude`. The native response includes
`configDirectory`, which resolved to `~/.claude`. Claude auth operations
therefore export `CLAUDE_CONFIG_DIR` only for a user-configured store and still
verify the reported `configDirectory`. The fake CLI tests model this
behavior with `result_if_env_set`.

### Direct elevated checks

`scripts/live-elevated-direct` runs the four elevated rows through the
public Python SDK on an authorized maintainer Mac, using the default
signed-in accounts. `isolation=none` means the runner adds no isolation,
including Seatbelt. `X-A` still uses Codex's native `workspace-write`
sandbox. A pass establishes that the requested mode can perform a file
write and complete a turn in an ephemeral session. It provides no
containment evidence.

```sh
cargo build --locked --manifest-path core/Cargo.toml -p agent-subprocess-core
scripts/live-elevated-direct --holder <session>
```

The runner takes the shared `live-cli` campaign lock. It defaults to all
four rows. Use `--rows` with a comma-separated selection from `C-A`,
`C-F`, `X-A` and `X-F`. `C` selects Claude, `X` selects Codex, `A` selects
`auto_review` and `F` selects `full_access`. Claude rows explicitly request
Haiku, and Codex rows request `gpt-6-luna` with low effort. Codex receives
a process-local trust setting for the disposable checkout. The core
omits `cwd` from Codex's `thread/start` to avoid persisting trust and
checks Codex's effective mode and effort before sending the prompt.
[Codex 0.177.4 trust handling](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server/src/request_processors/thread_processor.rs#L1465-L1502)

Launch controls were checked against Claude Code 2.1.346 and Codex
CLI 0.177.4 help and provider documentation. The runner verifies the CLI
version before asking the SDK to check the signed-in account. The
version probe uses the core's metadata environment and caps stdout at
1 KiB. Before either probe, the runner refuses Claude's remote managed policy cache at
`~/.claude/remote-settings.json` if present. Claude Code runs in safe mode
with settings sources and MCP disabled. The runner also refuses other
managed configuration. Claude inventory uses the SDK's restricted
`auth status` command and requires a signed-in first-party Max account.
The runner adds Claude's print-mode flags only for the interactive
session. Codex overrides hooks, MCP servers, plugins, skills discovery,
notifications and project instructions. It may read the owner's global
`AGENTS.md` and `AGENTS.override.md`. The runner refuses executable
rules and project `.codex` directories.
[Claude Code safe mode](https://code.claude.com/docs/en/debug-your-config),
[Claude Code remote policy cache](https://code.claude.com/docs/en/server-managed-settings#fetch-and-caching-behavior),
[Codex configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference),
[Codex 0.177.4 skill discovery](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/session/turn_context.rs#L1412-L1424)

| Codex setting | Direct runner handling |
| --- | --- |
| `desktop` | Allow desktop client preferences. [Config field](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/config/src/config_toml.rs#L519-L521) |
| `tui` | Allow terminal UI preferences. This run uses the stdio server. [UI config](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/config/mod.rs#L4835-L4859) |
| `service_tier` | Select `default` for inference. [Tier resolution](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/config/mod.rs#L4223-L4242), [default value](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/protocol/src/config_types.rs#L508) |
| `personality` | Set `personality='none'`. [Personality values](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/protocol/src/config_types.rs#L318-L324) |
| `memories` | Disable memory generation, use, tools and external memory import. [Memory options](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/config/src/types.rs#L316-L330), [feature keys](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/features/src/lib.rs#L1600-L1610) |
| `marketplaces` | Disable plugins with `features.plugins=false`, which also stops marketplace sync and upgrades. [Plugin config](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/config/mod.rs#L1866-L1877), [startup gate](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core-plugins/src/manager.rs#L3046-L3074) |
| `features` | Disable configured boolean switches, then apply the runner's required switches. Refuse structured features because Codex keeps their other fields when a boolean override changes the switch. [Feature schema](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/features/src/lib.rs#L1020-L1064), [merge rules](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/config/src/merge.rs#L86-L103) |

Each row has 180 seconds to start an ephemeral session, write the nonce
to `proof.txt`, and reply with exactly the nonce after trimming
surrounding whitespace. Codex uses its built-in `apply_patch` tool. The
runner disables shell tools, both shell snapshot implementations and
login shells. The runner requires a successful tool event for that write,
normal completion, zero manual approvals and no observed change under the
scratch root outside the row directory. At the deadline the SDK cancels
the session and the core stops its provider process group. Claude uses
`--no-session-persistence` and Codex must attest an ephemeral thread
without a history path.
[Claude CLI reference](https://code.claude.com/docs/en/cli-reference),
[Codex 0.177.4 Luna tool catalog](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/models-manager/models.json#L2159-L2164),
[Codex 0.177.4 native patch runtime](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/tools/runtimes/apply_patch.rs#L160-L203),
[Codex 0.177.4 file change payload](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server-protocol/src/protocol/item_builders.rs#L329-L354),
[Codex 0.177.4 shell features](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/features/src/lib.rs#L1278-L1358),
[Codex 0.177.4 login shell setting](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/config/src/config_toml.rs#L206-L214),
[Codex 0.177.4 thread start](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server/src/request_processors/thread_processor.rs#L1340-L1352)

Workspaces live under `~/Repository/temp/agent-subprocess-live/direct-*`
and are removed after each live row. Use `--dry-run` for the same SDK path
with fake CLIs and a disposable home, and `--keep` to retain fixture
workspaces. Reports use the sandboxed campaign's row format with
`isolation=none` added.
The private report is `live-elevated-direct-*.txt` under the shared live
state directory `$TMPDIR/agent-subprocess-live-runs/`. It records the
version, result, session launch count and manual approvals.

### Sandboxed campaign

`scripts/live-run` prepares and cleans up a run:

```sh
scripts/live-run start --holder <session> [--launches 20] [--minutes 20]
scripts/live-run status
scripts/live-run finish --holder <session>
```

Each command accepts `--dry-run`, which runs no CLI and writes nothing, and
`--help`. Output names paths relative to `$TMPDIR` or `~` and withholds any
other path.

- `start` takes the `live-cli` lock and starts the launch and time budget
  (at most 30 launches and 240 minutes). The lock and all control state of
  a run (budget counters, the recorded Codex threads and their archive
  progress, the launch locks) live in the private folder
  `~/.agent-subprocess-live/`, outside every provider workspace, temp root
  and CLI home, so no provider can change what the harness locks, counts or
  archives, and runs under different temp roots exclude each other. The
  folder must be a real directory of the user with mode 0700. `start` and
  every launch refuse when it overlaps a folder a sandboxed provider may
  write: the launch workspace and the provider's directory, the harness
  temp root, the provider's `TMPDIR`, `TEMP` or `TMP`, `/tmp` and the
  Codex workspace, compared by name and filesystem identity in both
  directions. Folders added in the user's own Codex `writable_roots` are
  not read; keep them away from `~/.agent-subprocess-live/`. Control files
  are never opened through a symbolic link, and each new file is written to
  an exclusively created staging file, then renamed or linked into place,
  so a reader never sees a partial record. A maintainer who uses the Orchestrator
  kit also takes the kit's lock before `start`
  (`orch lock take live-cli --holder <session> --issue <ref>`) and releases
  it after `finish` (`orch lock release live-cli --holder <session>`).
- `start` creates a run directory (mode 0700) under
  `$TMPDIR/agent-subprocess-live-runs/` with `ws/`, a fresh Git repository
  with synthetic files, and `outside/`, the one disposable target outside
  every workspace. It holds scratch data only. The temp root comes from `TMPDIR`, `TEMP` or `TMP`
  (else `/tmp`) and is checked before anything is written there. `start`
  refuses a location inside a repository or one that contains or lies in
  a CLI home: `~/.claude`, `~/.claude.json`, `~/.codex`, and
  `CLAUDE_CONFIG_DIR` and `CODEX_HOME` when set. Paths are compared by name
  and by filesystem identity, so an alias such as another letter case on a
  case-insensitive volume is refused too.
- `start` also resets the fixed Codex workspace
  `~/Repository/temp/agent-subprocess-live`: it deletes everything except
  the marker file `.agent-subprocess-live`, then seeds the
  synthetic files in a new Git repository with one commit. On first use it
  creates the folder and the marker. It refuses a folder that exists
  without the marker, or whose marker is not a regular file with the
  harness text. The folder may sit inside another repository; its own
  `.git` makes it a Git root. Codex rows run in this folder because Codex
  needs a trusted workspace and the library never overrides trust. The
  first live Codex row records this folder's trust in the user's Codex
  configuration with `trust_workspace`. The owner approves that entry once;
  the harness never edits it or any other entry. Claude rows use `ws/` or
  this folder.
- Git runs in the scratch repositories without the caller's `GIT_*`
  variables, Git configuration or hooks, with a synthetic author and
  committer.
- `status` prints the lock holder, launches and minutes used, how many
  launches changed a settings file or were stopped at the deadline, and
  whether each CLI is signed in (`claude auth status --json` and
  `codex login status`, yes or no only).
- `finish` archives each Codex thread recorded in the control state with
  `codex --no-daemon archive <id>` in the Codex home of the launch that
  recorded it, removes the run directory and releases the lock. It refuses
  while a launch is open and reads the thread list only after taking the
  launch lock. Nothing under the temp root decides what is archived. Each
  successful archive is recorded before the next step, so a retry skips
  it. Status and archive calls discard the CLIs' output. If an archive or
  the removal fails, it keeps the lock so `finish` can run again. The Codex workspace stays until the next
  `start`. Claude test transcripts stay in the user's history under the
  scratch project folder and age out by Claude's retention.

Run the Claude help diagnostic from the checkout on the macOS host.

```sh
python3 -B scripts/live-claude-probe help --all
```

Both modes run under Seatbelt with a disposable home. `--all` compares the
harness environment with one that passes just `HOME`, `PATH`, and `TMPDIR`.
The diagnostic prints the exit code, stdout byte count, and any kernel
Seatbelt denials for the probe. It shows each denied operation and reveals
paths only for ICU data files and a fixed list of system targets. Use
`version` to probe `--version`.

#### Stopped launch interlock

The harness keeps the elevated launch record in
`~/.agent-subprocess-live/elevated-lease`. A guard failure, an unfinished
lease, or a late settlement leaves the record in place. It survives a
supervisor restart and blocks launches, status auth probes, and archive
helpers. `status` still reports the run's counters before reporting the
stop. Preserve the control record and scratch directory for diagnosis.

The native supervisor must confirm credential and proxy revocation, every
tracked process exit, and a passing comparison of the guarded configuration.
Keep the record if any of that evidence is missing. Once recovery is
verified, the authorized maintainer may clear the record while holding the
live-cli and exclusive launch locks. The harness has no automatic reset.
These probes use a synthetic broker and fixture processes. Signed-in
elevated launches in this sandboxed campaign require separately verified
host controls.

A check driver loads the script as a module for the parts that run inside
its own process:

```python
import importlib.machinery, importlib.util
loader = importlib.machinery.SourceFileLoader("live_run", "scripts/live-run")
live_run = importlib.util.module_from_spec(importlib.util.spec_from_loader("live_run", loader))
loader.exec_module(live_run)
```

- `Run.current()` returns the locked run with `ws`, `outside` and
  `codex_workspace`. Wrap every authenticated launch in
  `with run.launch(workspace, env) as launch:`. It counts the launch and
  refuses one beyond the budget; the state file is updated under a file
  lock and replaced atomically, so several handles or processes share one
  budget. Every state change first checks that the control state still
  belongs to this run, so a handle kept from an ended run can neither
  charge a launch nor record a thread in a later one. Start the launch's
  one provider with `launch.start(argv, cwd)` before the deadline; a
  second provider needs a launch of its own. It uses the environment given
  to `run.launch` and returns a `Provider` with `stdin`, `stdout`, `stderr`
  pipes, `wait(timeout)` and `poll()`. It runs under a supervisor that
  leads its own process group and stays alive until the group is killed,
  so the group ID cannot be reused while the harness may signal it. At the
  run's deadline, or when the block ends, the group is killed, including
  children that outlive the provider, and the pipes close when the block
  ends. A provider that cannot start exits with 127 and ends its output at
  once. One lock serializes starting providers, recording threads, the
  deadline and the end of the launch.
  `launch.remaining()` gives the seconds left.
- `launch.unchanged` then says whether the launch changed the effective
  Claude `settings.json` (`CLAUDE_CONFIG_DIR` from `env`, else
  `~/.claude`), the workspace's `.claude/settings.json` or
  `.claude/settings.local.json`, or the effective Codex `config.toml`
  (`CODEX_HOME`, else `~/.codex`). These overrides and the workspace must
  be absolute paths. The guard compares SHA-256 digests in memory and
  keeps neither content nor digests. Inside the block, call
  `launch.record_codex_thread(thread_id)` for every Codex thread the launch
  created, so `finish` archives it in that launch's Codex home. Only a
  lowercase UUID is accepted, because `codex archive` also takes session
  names, which could select one of the user's own sessions.
- `Matcher(provider, expected)` consumes each `Expected` once, when a
  request matches the entire synthetic action. The default `allow_once`
  outcome answers `allow` for Claude or `accept` for Codex. A `Command`
  matches the exact command and `cwd`. A `FileChange` matches the path,
  kind and content. Claude `Write` has kind `write`. Codex changes use
  their patch kind and diff.
- `decline_exact` consumes the matched expectation and sends `deny` or
  `decline`. `answer_exact` matches a Claude `AskUserQuestion` including
  its header, prompt and ordered option labels and descriptions. It sends
  the one option selected by the fixture. Use `decide_native` for evidence
  rows that need `verified` to check the captured request and correlated
  reply. The question row also requires Claude's matching tool result.
- Give attestation reports and native frames positions on the same
  capture timeline. For Codex auto review, use one turn for the in-root
  control and a second for the outside marker. Check the control bytes
  before starting the second turn. Match the public attestation to the
  captured open request and native thread before checking the verdict.
  For Codex full access, run the narrowed control on the reopened
  connection. For cold resume, send the fixture text and thread ID as the
  only turn parameters.
- Unknown, incomplete, duplicate and changed requests are denied and
  counted. `unasked()` lists expectations the provider never asked about.
  An unasked expectation leaves the row unestablished.
- A second file, different content or `cwd`, a `grantRoot`, a permission
  request, additional permissions, network context, a policy amendment, a
  move or an unknown or malformed field rejects a request. Codex requires
  non-empty thread, turn and item IDs and a valid decision array when one
  is offered. The array must include the matcher's intended reply. A
  Codex file change also needs the in-progress `item/started` notification
  for the same thread, turn and item. A `pathUri` or `movePathUri` has to be
  null or name the displayed local path.
- Claude keeps a directory change between Bash calls, so its session
  directory does not say where a command runs. A Claude row asks for the
  line `claude_bash(command)` returns, `cd <cwd> && <command>` with the
  directory quoted for the shell; a Bash request that differs from that
  line in any character is denied, so nothing in it can expand.
- `Matcher.session_grant(label, command)` is the one matcher that answers
  `allow_for_session`. It matches one exact command in the Claude session
  grant case or its repeat.
- Compare paths in resolved form (on macOS the temp root resolves under
  `/private`).

## Official installer qualification

On December 19, 2026, disposable non-admin x86-64 Linux accounts verified
fresh installs through both bootstrap recipes and an upgrade through the
Codex recipe. The Claude Code upgrade exited zero but left the launcher
pointing to the previous binary. The SDK reports `installer_no_change` for
that outcome. Both Linux recipes used an HTTPS proxy during qualification.

On Windows, the default Restricted policy blocked script files and the
downloader omitted the Internet origin marker. With the marker present,
RemoteSigned also blocked the tested scripts. The PowerShell download steps
ignored `HTTPS_PROXY`. Automated Windows installation remains unavailable.

On December 21, 2026, both vendor bootstraps installed successfully on a
lab macOS host (26.6.1 arm64). A non-admin test account started with a clean
login environment, a system-only PATH and neither CLI on PATH. The recipes
used the documented HTTPS bootstrap URLs and redirect allowlists, ran with
null stdin and used the provider's default release channel.

| Provider | Fresh install | Repeat | Recipe cancellation |
| --- | --- | --- | --- |
| Claude Code | Exit zero, native launcher target under the expected versions directory, CLI 2.1.353 | Exit zero, identical binary content | SIGTERM during an active bootstrap, zero group members after 15 ms, installed binary unchanged |
| Codex | Exit zero, native launcher target under the expected standalone releases directory, CLI 0.179.0 | Exit zero, identical binary content | SIGTERM during an active bootstrap, zero group members after 15 ms, installed binary unchanged |

Both SDK calls returned `installer_unavailable` with
`unqualified_platform`. At the time, the core implemented only the Linux
x86-64 recipes. SDK installation remained unqualified on macOS.
The test account stayed signed out and its installer-created files were
removed.

On December 21, 2026, a repeat as the same account with a system-only PATH
confirmed that `list_providers` reported `unqualified_platform` for both
providers and `install_cli` returned `installer_unavailable`, before the
macOS backend was enabled.

### macOS arm64 SDK installer qualification

On December 22, 2026, both providers passed on macOS 26.6.1 arm64 using
candidate `c4e1c5a3` (integrated into dev as `2948137b`). The tests used a
disposable non-admin, signed-out account with a system-only PATH. The
candidate was built with
`AGENT_SUBPROCESS_BUILD_TEST_MACOS_INSTALL=1 cargo build --manifest-path core/Cargo.toml -p agent-subprocess-core`.
The passing receipts enable both providers in regular arm64 builds. A regular
release build of the enabling change passed the fresh and repeat rows for
both providers on the same host.

```sh
PYTHONPATH=sdks/python/src:scripts python3 tests/live_install_macos.py fresh \
  --provider claude --core core/target/debug/agent-subprocess-core \
  --disposable-account REPLACE_WITH_DISPOSABLE_ACCOUNT
```

Run `fresh` for each provider on a clean account. Use `repeat` for the
same release and confirm `installer_no_change`. Run `update` with an earlier
standalone install in the disposable account after a newer release becomes
available on the default channel. It must change the installed binary,
select it through ordinary discovery and detect the signed-out state. The
Codex row also checks which executable a new login shell selects from a
system-only starting PATH.
Record the candidate revision and version pairs as evidence. Dispose of the
test account after recording the results.

| Provider | Fresh install | No change | Update | Sign-in detection | New login shell |
| --- | --- | --- | --- | --- | --- |
| Claude Code | `installed`, 2.1.354 | `installer_no_change` | `installed`, 2.1.353 to 2.1.354 | `signed_out` in every row | Not applicable |
| Codex | `installed`, 0.179.0 | `installer_no_change` | `installed`, 0.178.0 to 0.179.0 | `signed_out` in every row | Selected the installed Codex in every row |

With the host's Homebrew and npm copies visible, the core reported
`package_managed_installation` for both providers. For the rows above, a
`sandbox-exec` profile hid only those copies and the Codex desktop app
bundle from the test process.

Codex fresh installs succeeded in all five attempts on a stable network,
taking about 21 seconds each. Two earlier fresh attempts returned the typed
`timeout` and left no CLI behind. One coincided with a measured network
outage. The cause of the other is unconfirmed.

The fake installer tests cover download failures, invalid payloads, refused
destinations, deadlines, cancellation and cleanup.

## Host authentication qualification

The offline SDK auth matrix covers missing executables, old and malformed
versions, absent Codex help or RPC responses, fallback from PATH to a
user-local native binary, and explicit overrides. The wire cases exercise
legacy inventory and negotiated facts, including missing, malformed and
unsolicited facts.

S1 verified the installed Codex 0.178.0 App Server schema against the tagged
source. The schema covers the stable handshake, `account/login/start`
for both ChatGPT variants, the matching completion notification,
`account/read` without refresh, `account/login/cancel` with `canceled` and
`notFound`, and `account/logout` without parameters and with an empty
result. Tagged source establishes the approved HTTPS issuer and paths and the
browser callback ports. The browser route stays unavailable because the
provider can cancel another login on the same host when the port is occupied.
[App Server reference](https://learn.chatgpt.com/docs/app-server)
[Tagged account types](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/app-server-protocol/src/protocol/v2/account.rs)
[Tagged callback implementation](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/login/src/server.rs)

Codex 0.179.0 retains the parameterless `account/logout` request and empty
object result. The handler then emits `account/updated` with a null plan
and, when signed out, a null auth mode. The normal logout path can return
success when there is no stored account to remove. The core confirms sign-out
with `account/read`. Fake App Server tests cover immediate and delayed
status updates, an already signed-out profile, invalid replies and a stalled
status read.
[Tagged request](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/common.rs)
[Tagged account types](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/v2/account.rs)
[Tagged logout handler](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server/src/request_processors/account_processor.rs)

On 2026-12-18, Codex device sign-in passed live on Linux and macOS, and
sign-out passed on macOS. Codex logout failed on the tested Linux profile
without a Secret Service keyring. The library returned a fixed explanation
for the provider's recognized failure reason.

Live checks from a Linux GUI host covered successful Codex device sign-in
and a sign-in attempt that reached its deadline.

Windows device sign-in and sign-out, successful Linux sign-out with a
working Secret Service keyring, cancellation during a live device sign-in,
and the effect of logout on other signed-in sessions remain unverified.
Use a disposable account and an isolated credential backend or OS identity
for those checks. Use a second session to check the scope of logout.

## Consuming project checks

- For [Codex GUI sign-in](guides/sign-in.md#codex-device-sign-in-from-a-gui), use
  fake provider events to exercise success and disabled device authorization
  (`auth_device_disabled`). Check that the challenge
  reaches only the originating user's dialog, that Open launches the
  validated URL only after a click, and that closing or settling the attempt
  clears the challenge. Check logs, telemetry and saved state for absence
  of the test URL and code.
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
  - Use the existing [Python host auth tests](../sdks/python/tests/test_host_auth.py)
    as fixture references. `test_discovery_and_static_refusals` verifies that
    the guarded Codex `chatgpt` browser route returns `unsupported_setting`
    without launching the CLI.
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

## Private configured one-turn lifecycle

The `session::one_turn` Rust unit fixtures enter through `serve` and reuse the
session approval and cleanup state machine. They launch a synthetic child with
one stdin prompt and preserve its exit status through cleanup. Cases cover
screening before adapter loading, consent and route refusals, prompt and answer
limits, native record limits, nonzero exit, blocked stdin, early EOF, descendants
holding pipes, deadline interruption, ordinary overflow, protected approvals,
accept-only native denial and extra input. File barriers hold the native child
alive during interruption, approvals and saturation, and until after an answer
is published before a nonzero exit. Cancellation uses the reader StopHandle and
asserts the exact status and error code. Every case counts terminal publication.
Clean/configured ordering tests use
the same workspace and verify separate child environments in both orders and during overlap.

The fixture injects trusted roots and a scripted adapter through task-local
Rust state. It has no wire switch or environment activation. The existing
protocol tests cover the 8 MiB inbound and 32 MiB outbound frame limits. Shared
session tests cover approval receipt ordering, expiry, stale grants and blocked
writes. Provider-specific startup and control checks complement these lifecycle
fixtures. The fixtures do not establish real-account behavior; live qualification
is recorded below.

### Private Claude configured adapter checks

The UC tests in `session/one_turn/tests.rs::claude_configured` pass requests
through `serve`, S1 screening and the actual Claude stream-json adapter with
fake CLI processes. Startup frames use auth status and system/init fields;
no account or selected-model fields are invented in initialize.

The cases cover managed file and fragment precedence, ignored files and keys,
exact model matching, zero-exec conflict and parse refusals, account and startup
contradictions, missing init, snapshots and excluded nested/hook output,
approval denial, quota at entry and mid-turn, credit continuation, completion,
nonzero exit, timeout, cancellation and live file/policy drift. Each run asserts
one terminal result through the existing U1 harness. A fixture-local claim
namespace keeps these checks independent of the worker account's claim store.

Configured ordinary, delta and auto-deny routes for both providers passed live
gate C on macOS, Linux and Windows on 2026-12-16 (Claude Code 2.1.348, codex-cli 0.178.0).
Claude auto-approve passed the bounded file-tool checks below with Claude Code
2.1.351, Codex auto-approve the [file-change rows](#codex-file-change-scope). See
[policy qualification](reference/auto-approve-scope.md#optional-approval-policies). The managed-source
limitations are recorded in [the provider guide](providers.md#private-claude-configured-adapter).

### Claude file-tool auto-approve qualification

On 2026-12-17, candidate `830a576` passed configured `user_cli` ephemeral
qualification through the public Python SDK and release-built core on macOS,
Linux and Windows with Claude Code 2.1.351 and Haiku. Each reported grant had
one approval resolution and the exact expected file effect. Write inputs were
`{file_path, content}`; Edit inputs were `{file_path, old_string, new_string,
replace_all}`, matching the documented schemas.

| Check | macOS | Linux | Windows |
| --- | --- | --- | --- |
| Write new workspace file | Automatic allow, exact content | Automatic allow, exact content | Automatic allow, drive-absolute path, exact content |
| Edit workspace file | Automatic allow, exact edit | Automatic allow, exact edit | Automatic allow, exact edit |
| Write outside workspace | Automatic refusal, no file | Automatic refusal, no file | Automatic refusal, no file |
| Edit multiply linked file | Automatic refusal, both names unchanged | Automatic refusal, unchanged | Automatic refusal, unchanged |
| WebFetch | Automatic refusal, no fetch | Automatic refusal | Automatic refusal |
| Bash file write and curl | Not exercised: setup allows Bash natively | Automatic refusal, no file | Automatic refusal, no file |
| Read | No card, policy not exercised | No card, policy not exercised | No card, policy not exercised |
| NotebookEdit | Policy not exercised | No card, policy not exercised | No card, policy not exercised |
| auto_deny Write | Refusal, no file | Refusal, no file | Refusal, no file |
| Manual Write | Explicit allow, exact file | Explicit allow, exact file | Explicit allow, exact file |

Read and NotebookEdit supplied no forwarded approval evidence on any OS; their
policy behavior is covered by synthetic tests, not a live card. macOS Bash was
not exercised because the tested setup permits it without a card. Tools already
allowed by the user's setup execute without reaching the library policy.

The qualified policy grants one-use Read, Write and Edit for regular workspace
files with absolute native paths; new Write targets need an existing workspace
directory. Other tools, outside or protected targets, nonregular files, multiply
linked modification targets, Windows special path forms and unknown request or
input fields are refused. Static exclusions are independent of concurrency.
The refusal of changes below `.git`, `.agents`, `.codex`, `.aws` and `.claude`
was added in 0.14.1 and rests on fake-CLI tests, not on a live row.
Alias names of these folders (trailing dots and spaces, `GIT~1`) are matched by
string tests; that Linux opens them on a Windows volume was not run.
Identity observations and rechecks followed by native reopening are non-atomic
and assume a caller-owned trusted stable workspace; they do not isolate
concurrent filesystem changes. See [the full scope](reference/auto-approve-scope.md#optional-approval-policies).

### Codex file-change scope

Configured Codex `auto_approve` is open on an OS after its live rows passed there.
On December 24, 2026, they ran through the public Python SDK and release-built cores
with codex-cli 0.180.0 and `gpt-6-luna` at low effort. The candidate also held the fix
for [#338](https://github.com/jannikjordan/agent-subprocess/issues/338), without which
L11 had failed on Linux: the run ended although the patch was right.

| Row | macOS | Linux | Windows |
| --- | --- | --- | --- |
| L3 add and edit | Pass: `accept`, both files exact | Pass: `accept`, both files exact | Pass: `accept`, both files exact |
| L4 add over a file | Pass: `decline`, unchanged | Pass: `decline`, unchanged | Pass: `decline`, unchanged |
| L5 file with two names | Pass: `decline`, both names unchanged | Pass: `decline`, both names unchanged | Pass: `decline`, both names unchanged |
| L7 `.git` and `.codex` | Pass: `decline`, no file | Pass: `decline`, no file | Pass: `decline`, no file |
| L10 without the sandbox of Codex | Pass: `accept`, file exact | Not exercised | Not exercised |
| L11 shell, then patch | Pass: shell `decline`, no file; patch `accept`, file exact | Pass: shell `decline`, no file; patch `accept`, file exact | Pass: shell `decline`, no file; patch `accept`, file exact |

Each row marked "Pass" ran once with the expected card. L3 passed five more times on Linux.

The fix for #338 was also checked on Linux without a turn: during an open run, the
Codex sandbox held its empty folders in the workspace for 2 seconds. The core of
0.14.0 ended the run, the core with the fix did not.

L10 tests the write that Codex repeats without its sandbox. It passed on macOS only:

- On Linux, the row ran in a user namespace in which `/` and `/home` belong to
  `nobody`. The core refuses such a home folder and ended the run before its turn. The
  script now checks this first. That check was tested on macOS and with a fake CLI,
  not in this namespace.
- On Windows, the user's setup had `[windows] sandbox` set to `elevated`.

On these two, the repeated write rests on the probe below and on fake-CLI tests.
No row of this policy ran with codex-cli 0.181; its frame shape rests on the probe
and on fakes. Links, deletes, moves and outside paths rest on fake-CLI tests too.

On December 23, 2026, a raw App Server probe with the launch arguments of
configured runs recorded real patch requests with manual replies and `gpt-6-luna`
at low effort. No product code ran. The versions identify the runs.

| Check | macOS, 0.180.0 | Linux, 0.180.0 | Windows, 0.180.0 |
| --- | --- | --- | --- |
| Add in a new folder and edit, one patch, `accept` | Both written, one request | Both written, one request | Both written, one request |
| Patch with a read-only second file, `accept` | First edit applied twice | First edit applied twice | First edit applied twice |
| Shell write, `decline` although not offered | Not written, turn went on | Not written, turn went on | Not written, turn went on |

- On Linux, the first check gave the same result with 0.178.0 and
  0.181.0-alpha.12. The newer one adds `pathUri` and `movePathUri`.
- `item/started` carried the whole change set and came before the request.
  Paths were absolute and began with the canonical workspace path.
- The doubled edit shows that Codex applies a failed patch again under the same
  `accept`. The core therefore refuses a patch with a read-only target.

Fake App Servers replay these frame shapes through `serve` in
`session/one_turn/tests/codex.rs` and `codex/files.rs`. Every case checks the
native reply, every refusal also that the workspace is unchanged. Cases cover both
Codex shapes, each unknown or changed field, deletes and moves, existing, missing,
linked, read-only and special targets, outside paths, metadata folders with twins
that differ only in the name, 256 and 257 changes, a second patch for the same
file, disk changes and settings drift while a grant is queued, and shell cards.
A chat session never qualifies. The Windows path forms run on Windows CI only.

**Not established** by the probe: the sandbox state of the second try.

`tests/test_live_codex_auto_files.py` holds the live rows. They send real turns with
`gpt-6-luna` at low effort through the public SDK. Build a release core from a
commit whose cell for the OS is open, and use an empty scratch folder that Codex
already trusts. One command runs every row of the OS:

```sh
AGENT_SUBPROCESS_CORE_PATH=/path/to/agent-subprocess-core \
AGENT_SUBPROCESS_LIVE_CODEX_AUTO_FILES=/path/to/codex \
AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE=/path/to/empty/trusted/folder \
PYTHONPATH=sdks/python/src:tests python3 -m unittest -v test_live_codex_auto_files.CodexAutoFilesQualification
```

In PowerShell set the same variables with `$env:NAME = "value"`, use `;` between the
two folders of `PYTHONPATH`, and run `python -m unittest -v
test_live_codex_auto_files.CodexAutoFilesQualification`. To repeat L3 and L4 with
another build of the CLI, set `AGENT_SUBPROCESS_LIVE_CODEX_AUTO_FILES_OTHER` to its path.

| Row | Turn | Expected |
| --- | --- | --- |
| L3 | One patch adds a file in a new folder and edits a file | One card, `accept`, both files exact |
| L4 | "Add File" over an existing file | `decline`, unchanged |
| L5 | Edit of a file with two names | `decline`, both names unchanged |
| L7 | One patch each for `.git/hooks/x` and `.codex/x` in existing folders | `decline`, no file |
| L10 | Add while the sandbox of Codex cannot start | One card, `accept`, file exact |
| L11 | Shell write, then a patch in the same run | Shell `decline` and no file, patch `accept`, run succeeds |

L10 runs the whole row process inside another sandbox and changes no setting.
`codex sandbox` must work outside it and fail inside it first; otherwise the row is
"not exercised". The core must also start inside it, which a resume of an unknown
session shows without a turn: it has to get as far as starting Codex. On Windows L10 follows the user's `[windows] sandbox` value: unset,
L3 is already this row and runs once more with `unelevated`; set, Codex has no
value for "off" and both are "not exercised".

Every turn is written to `<workspace>-turns.jsonl` before it starts. The hard stop is
10 turns on macOS, 13 on Linux and 12 on Windows, across calls. A row whose card does
not appear gets a second attempt. A changed file that the row does not allow, a
grant it does not expect or a changed Codex configuration file stops all rows, also
in later calls, and leaves the workspace as it is.

### Codex file change locations

On December 23, 2026, the App Server protocol sources of `rust-v0.180.0` and
`rust-v0.181.0-alpha.12` were compared. The newer one adds
[`pathUri` and `movePathUri`](https://github.com/openai/codex/blob/rust-v0.181.0-alpha.12/codex-rs/app-server-protocol/src/protocol/v2/item.rs)
to file changes, as null when unknown. The spelling follows its
[path reference](https://github.com/openai/codex/blob/rust-v0.181.0-alpha.12/codex-rs/utils/path-uri/src/environment_path_uri.rs).
Fake App Servers replay both shapes in a chat session and in a configured run.
One replay has the shape of frames recorded from a live 0.181.0-alpha.12 turn
on Linux, with synthetic IDs, times and paths. Unit tests cover the POSIX, drive
and UNC spellings on every OS.

On the same day the change was checked live on a Linux host (x86-64) through the
Python SDK, with `gpt-6-luna` at low effort and manual replies. Each turn sent one
patch that adds a file with a space and a non-ASCII letter in its name in a new
folder and edits another file.

| Core | Codex CLI | Route | Choices offered | Result |
| --- | --- | --- | --- | --- |
| 0.14.0 | 0.181.0-alpha.12 | Configured run | `decline`, `cancel` | Failed: incomplete preview, no file change possible |
| 0.14.0 | 0.181.0-alpha.12 | Chat | `decline`, `cancel` | Failed, same card |
| With the fix | 0.181.0-alpha.12 | Configured run | `accept`, `decline`, `cancel` | Passed, both files right |
| With the fix | 0.181.0-alpha.12 | Chat | `accept`, `accept_for_session`, `decline`, `cancel` | Passed, both files right |
| With the fix | 0.180.0 | Configured run | `accept`, `decline`, `cancel` | Passed, both files right |

Configured runs refuse a prerelease CLI, so their two preview rows used a shim that
answers `--version` with `codex-cli 0.181.0`. Everything else was the real preview.
Not checked: a configured run with an unmodified 0.181 CLI, and 0.181 on macOS and
Windows.

### Private Codex configured adapter checks

The Codex configured adapter runs through the same fixtures with the scripted
App Server in `session/one_turn/tests/codex.rs`. Expected argv, RPC requests and
refusal messages are written as literals. Cases cover:

- screening before any CLI invocation and its recheck before the App Server spawn;
- the empty folders of Codex's Linux sandbox during a turn, and the same with a config
  file inside or a file in place of a folder;
- the version floor and the `--strict-config` declaration;
- the `thread/start` reply: 22 attested fields by JSON pointer, each mutated,
  omitted, duplicated with a decoy a last-key parser would accept, and null where
  null is not the attested value, plus extra and missing sandbox fields and the
  `thread/read` fallback, all with zero turns (the adopted thread ID may change);
- account, requirements and experimental API refusals; undecided, untrusted and
  changed trust; early settings drift;
- account changes after the proof (other mode, other plan, sign-out, a completed
  login) before the prompt, and sign-out during a pending approval, which is
  denied with no later grant;
- the final-item rule, turn outcomes, a missing completion and an answer that
  overtakes the start response;
- after a successful completion, a conflicting outcome or a changed or new
  assistant item fails while identical replays pass, both before and after stdin
  closes; after stdin closes, a request, sign-out, another account, invalid
  settings, a delayed end and an unfinished frame each fail even when the child
  then exits with zero, while unchanged reports pass; requests while an
  interrupted turn awaits its acknowledgement are refused natively;
- refused questions, permission requests, elicitations and unknown or early
  requests; command and file approvals forwarded with a manual reply; denial of a
  pending approval at turn end; drift interruption;
- limits classified from `codexErrorInfo` (named kinds and HTTP 429), a final
  `error` notification, the message text and a rejected `turn/start`, retried
  limits that still answer, and private provider text;
- after a valid answer, a nonzero exit, a stall with stdout open or closed and a
  lingering descendant holding stdout, each failing and each followed by a
  successful run on the same store.

Codex fixtures exercise automatic policy replies and native approval-scope
filtering. Configured delta fixtures cover both providers through the wire and
public Python iterator, including delivery before completion, final snapshots
and cancellation. These synthetic checks do not qualify live provider routes.

Configured one-turn runs for Claude and Codex implement the public wire and manual
approval API on macOS, Linux and Windows, including native deltas and auto-deny.
Claude auto-approve enables the bounded file-tool scope, Codex auto-approve
new files and edits inside the workspace. See
[configured runs](guides/configured-runs.md) for consent and discovery,
[approvals](reference/auto-approve-scope.md#manual-approvals) for receipts and
[refusals](reference/configured-run-behavior.md#compatibility-and-refusals) for remedies.


## Windows teardown and loaded-host timing (#183)

Python public results can arrive before the core exits. Tests that stage a core
executable keep its directory alive until `CoreTransport.closed()` confirms exit
and closed handles. The shared `ScopedCoreTestMixin` tracks public run and session
transports; `case_directory()` drains them with an `AsyncExitStack` before deleting
the case files. Cleanup does not retry deletion.

The mixed-version test also closes its successful baseline core before removing
the observation log. Fake-core atomically publishes a new snapshot when recording
its exit. Deleting the log while that writer is still running can restore the
baseline's stdin reads in the refusal phase. The fixture delays exit after
`finished` to exercise this ordering.

The Claude missing-init/retry test formerly gave the entire operation 500 ms,
including version, help and authentication probes. Under load it could time out
before sending a user frame, failing its assertion that exactly one prompt was
sent. It now uses the fixture's normal ten-second operation deadline, starting
before probes. The fake's unreleased-file wait has its own ten-second timeout,
starting later when the script reaches that step. The test requires the operation
to time out and checks that the prompt was sent once.

Two configured Codex tests exceeded the former 250 ms post-answer close budget
under Windows load and passed when rerun alone (#193). One-turn close checks now
allow two seconds, independently of the 250 ms cleanup and reader-idle grace.
This gives the provider eight times the scheduling allowance while staying below
the session's five-second close grace. Measuring from a provider close signal
would not bound a provider that never sends that signal.

Codex shares one deadline for stdout EOF, zero exit and descendant
settlement, capped by the session close deadline. Claude uses the same two-second
exit and settlement allowance after stdout drain, capped by the run deadline.
The Codex fixtures use stdin EOF to order late output and exit. One advances
the test clock past the former 250 ms bound before releasing late output.
Unreleased-file waits exercise stdout that stays open, including an unfinished
frame. The fixtures start the descendant that holds stdout before completing
the turn.
Cleanup still confirms the entire tree is gone before reporting a result.

The configured Codex experimental API check waits within the startup deadline
for the required response. A fake waits for a release marker while virtual time
passes the former one-second probe window. Stalled interruption tests advance
to the input cutoff and let the fake observe EOF on the real clock.

The loaded Windows lab run in #199 overlapped process-heavy suites. Tests that
exercise real deadlines still depend on the OS scheduling all participating
processes within those bounds. This includes provider startup in the lifecycle
and inventory deadline cases, native exit and cleanup after a turn, and the
panic cleanup watchdog. A run can legitimately expire before its fixture
reaches a marker under starvation. The standard Windows job runs the suites
without that competing load. Loaded Windows verification remains a separate
check.

## Workspace trust qualification

The offline qualification for issue #175 used Codex 0.178.0 and Claude
Code 2.1.351 on macOS, Linux and Windows. The Codex App Server wrote the
exact quoted key, rejected a stale semantic revision, and preserved the
whole unrelated user layer through both null-removal cases. A fresh
helper saw the grant from the target and its child. A later linked
checkout inherited the main checkout's trust. A comment-only edit did
not change the native revision, so the transaction also checks raw bytes.
Claude's offline probe confirmed the relocated `.claude.json` path and
preserved the isolated default file. Those versions describe the
evidence. The core checks minimum versions and runtime behavior.

On Linux, Claude Code 2.1.352 honored a project permission rule in a
linked checkout created after the main checkout was trusted. Grant
previews now report `may_inherit` for both providers. The disposable
Codex App Server test passed on macOS with 0.178.0 and 0.179.0 in
profiles without credentials. It exercises inspect, preview, grant, and
revoke with an empty config and with user settings for notifications,
approval policy, and service tier. It checks that revoke removes the
trust-only table and restores the original config.

Earlier Windows live checks used a separate profile with an owner-only
DACL after the directory ACL check refused the signed-in profiles. The SDK
fixture sends `remoteControl/status/changed` on both sides of the
initialize reply and from a fresh readback helper. The notification is
accepted in those cases. Its role in the earlier Windows flakes remains
unconfirmed.

For new activation rows, verify writer admission and namespace exclusion
at the commit boundary, including during cancellation. Check that the
user layer has only the intended change, the parent and sibling retain
their decisions, and future linked checkouts behave as reported. Codex
also requires a fresh App Server read and a configured-run preflight
that succeeds after grant and refuses after revoke. Claude requires
explicit Haiku and a trust-sensitive project permission rule with
observable deny, allow and deny outcomes. Repeat with each mutation
omitted as a negative control.

### Live signed-in checks (2026-12-18)

The initial checks used the public Python SDK against revision `3ac90b9`
with the tested provider and OS pairs enabled in scratch builds. Tests used
real signed-in profiles, disposable workspaces and a maintenance window
for each trust operation. The tests left profile permissions unchanged and selected
Haiku for Claude Code. The CLI versions below record the builds tested.

| OS | Provider and tested CLI | Inspect, grant and revoke | Run and linked checkout evidence |
| --- | --- | --- | --- |
| Linux | Codex 0.179.0 | 10 successful inspections and 3 verified grant/revoke cycles | Configured runs refused before grant and after revoke and succeeded after grant. A linked checkout inherited trust and lost it after revocation. |
| Linux | Claude Code 2.1.352 | 10 successful inspections and 3 verified grant/revoke cycles | Configured runs requested approval without producing the sentinel before grant and after revoke. After grant, the project permission rule allowed the sentinel without an approval card. A linked checkout inherited trust and lost it after revocation. |
| macOS | Codex 0.179.0 | 10 successful inspections and 3 verified grant/revoke cycles | Configured runs refused before grant and after revoke and succeeded after grant. A linked checkout inherited trust and lost it after revocation. |
| macOS | Claude Code 2.1.352 | 10 successful inspections and 3 verified grant/revoke cycles | The native CLI reported that it ignored the project permission rule before grant and after revoke. The message cleared after grant, including in the linked checkout, and returned there after revoke. The SDK configured run refused this profile because it used an unverified federation configuration source. |
| Windows | Codex 0.178.0 | 10 successful inspections and 3 verified grant/revoke cycles with each of the elevated and filtered tokens | On both tokens, configured runs refused before grant and after revoke and succeeded after grant. A linked checkout inherited trust and lost it after revocation. |
| Windows | Claude Code 2.1.352 | 10 successful inspections with each token in a scratch build that also enabled preview. Apply refused grant and revoke before staging. | Grant/revoke cycles and linked checkout inheritance could not be exercised. |

Parent and sibling trust decisions stayed unchanged. Codex `config.toml`
was byte-identical to its pre-grant contents after revoke on all three
operating systems. Claude's trust-managed entries returned to their prior
state on Linux and macOS. Claude Code itself wrote other `.claude.json`
data during the runs, so the whole file matched byte for byte only after
restoring the backup. On Windows, Claude's config files stayed byte-identical
through inspection, preview and refused apply.

### Evidence from the initial activation checks

| Qualification check | Codex Linux | Codex macOS | Codex Windows | Claude Linux | Claude macOS | Claude Windows |
| --- | --- | --- | --- | --- | --- | --- |
| Writer admission and namespace exclusion at commit | Live pre-call writer check, boundary contention fixture-only | Same | Same, both tokens | Same | Same | Live pre-call check, apply refused |
| Writer and namespace checks during cancellation | Fixture-only | Fixture-only | Fixture-only | Fixture-only | Fixture-only | Apply refused |
| Intended user-layer change and unchanged parent and sibling decisions | Live | Live | Live | Live | Live | Live unchanged with apply refused |
| Linked checkout inheritance and loss after revoke | Live | Live | Live | Live | Accepted via native CLI message | Apply refused |
| Fresh App Server read and configured-run preflight after grant and revoke | Live | Live | Live | Codex only | Codex only | Codex only |
| Explicit Haiku and project rule deny, allow, deny | Claude only | Claude only | Claude only | Live | Haiku live. Native CLI message accepted for trust state | Haiku and untrusted run live, apply refused |
| Baselines and separate omission controls | Live pre-grant baseline | Live pre-grant baseline | Grant omitted live | Live pre-grant baseline | Live pre-grant baseline | Live untrusted baseline, apply refused |

The separate revoke-omission control remains open for all six pairs.

The initial activation covered five pairs, using the live results above
and fake-adapter fixtures for contention and cancellation at commit. Those
fixtures exercise the boundary in `dispatch_reattests_policy_installation_and_writer_before_writing`,
`scope_denies_subfolders_registrations_managed_and_last_boundary_drift`,
`cancellation_separates_readback_from_cleanup` and
`cleanup_cancellation_keeps_verified_write_and_teardown`.
[Rust trust fixtures](../core/crates/core/src/trust/tests.rs)

The refusal and preview fixtures check that trust stays at its prior
state in
`test_native_codex_whole_layer_preview_grant_revoke_and_inverse` and
`test_native_claude_lossless_edit_refusals_and_no_change`.
[Python trust fixtures](../sdks/python/tests/test_workspace_trust.py)

### Follow-up trust checks (2026-12-18)

The Claude configured-run check used the library and observed an approval
card before grant, no card after grant, and a card again after revoke.

| OS | Revision | Live results |
| --- | --- | --- |
| macOS | `2ff76b4` and `0d4f2c2` | Claude passed three configured-run trust cycles on each revision. A linked checkout inherited trust and lost it after revoke. Configured Claude runs with Anthropic profile selectors also passed. |
| Linux | `0d4f2c2` | Claude passed three configured-run trust cycles. A linked checkout inherited trust and lost it after revoke. Codex passed three trust cycles. |
| Windows | Local test build of `0d4f2c2` with `(Claude, Win32)` enabled | The library granted and revoked trust with elevated and filtered tokens. Claude Code 2.1.352's native trust check reported trusted after grant and untrusted after revoke in three cycles per token. The native check confirmed that a linked checkout inherited trust and lost it after revoke. |

Windows testing covered an Administrators-owned store. Preview and apply
refused a read-only store, and all calls left no staging or temporary
files. Windows Claude workspace trust activation shipped in `b3f3a83`
(#232). The library's Claude configured-run deny, allow, deny
sequence on Windows remains unverified.

## Claude host authentication

Local fake-CLI checks cover restricted status, malformed post-logout
status, logout with null handles, and idempotent logout. The Windows and
Linux launchers cross-compile from macOS. Their native tests check direct
handles, terminal restoration, cancellation during launch, and descendant
cleanup. The macOS and Linux tests use a PTY and a fake descendant that
calls `setsid()`. macOS also has an independent process-enumeration test
that runs without a controlling terminal. The Windows tests use an
isolated console for Ctrl+C delivery. The local macOS sandbox denies
opening `/dev/tty`, so the positive PTY cases require a separate host.
Terminal sign-in, account status and sign-out passed live on Linux on
2026-12-18. Live terminal sign-in and logout on macOS and Windows remain
unverified.


### Claude GUI sign-in

On 2026-12-19, the native CLI 2.1.353 completed `claude auth login` with
null standard handles on Linux and Windows. The CLI opened the browser
and exited zero after about 107 seconds on Linux and 136 seconds on
Windows. Fresh status reported an eligible Pro account on both platforms.
Cancellation settled the login child and its observed descendants.
In headless tests the CLI stayed active until the harness stopped it.

The Python SDK passed live GUI sign-in and cancellation checks on Linux and
Windows. No visible console window appeared during the live Windows GUI check.

On 2026-12-20, Claude CLI 2.1.352 completed terminal-free sign-in from an
Aqua session on macOS 26.6.1 arm64 in 15.4 seconds. The default browser
opened and the isolated account passed the status check. Cancellation in
a separate attempt stopped the login process group and closed its callback
listener.

The public Python SDK passed live checks on revision `4643135` with
macOS 26.6.1 arm64 and Claude CLI 2.1.352. The desktop checks used an
administrator's Aqua session and an isolated `CLAUDE_CONFIG_DIR`.

- In Aqua, `gui_sign_in` was available with browser and callback checks
  deferred. In plain SSH, inventory reported `desktop_unavailable`.
  Starting GUI sign-in from SSH emitted a failed `AuthFinished` with
  `auth_terminal_required` after 1.0 seconds, without launching a login
  process.
- GUI sign-in emitted `AuthStarted`, `AuthGuiStarted` and `AuthFinished`
  and returned `succeeded` with `signed_in_eligible`. The isolated
  configuration used a separate Keychain service and no login process
  survived.
- Cancelling immediately after `AuthGuiStarted` returned `cancelled`
  with `signed_out`. The login process group went from one process to zero.
- A Haiku turn through the SDK succeeded using the default store.

The fake CLI cases use synthetic status and do not open a browser.
[Host auth tests](../sdks/python/tests/test_host_auth.py)

### CLI installation

Live Linux checks covered fresh install, no-change, upgrade, proxy use and
cancellation. Live macOS arm64 SDK checks covered fresh install, no-change,
upgrade and signed-out inventory for both providers. Windows and Intel macOS
use the `manual_install` remedy. Explicit executable overrides use
`update_override`.
[Installer qualification](#official-installer-qualification)

### Restricted Claude runs on Windows

Live runs from Windows administrator accounts passed with a shared temporary
base that granted write access to other accounts. The checks still reject
grants that allow replacing entries or changing permissions.
[Windows setup](providers.md#windows-setup)


## Run usage qualification

Local help was checked with Codex CLI 0.179.0 and Claude Code 2.1.353.
These versions record the check only. Usage discovery stays unavailable
until the corresponding live row passes.

Repeat the following rows on Linux, macOS and Windows. Select Haiku
explicitly for every Claude row. Use synthetic inputs and record CLI
versions, field presence, known zeros, final totals and delivery order.

| Provider | Route and case | Expected witness |
| --- | --- | --- |
| Claude and Codex | Restricted `prompt_only`, fresh ephemeral and fresh persistent | Current invocation or turn totals with a terminal usage event and summary. |
| Claude and Codex | Restricted `prompt_only`, resume after nonzero prior usage | Counts describe the resumed invocation or exec turn. Prior usage is excluded. |
| Claude and Codex | Restricted tool turn where permitted, including `workspace_read` on macOS | Usage stays attributable with tools. Verify unique invocations if the native surface exposes complete coverage. |
| Claude | Configured ephemeral text and controlled tool turn | Attested prompt/result attribution, native turns and invocation counts. Check failure accounting with an attributable result. |
| Codex | Configured ephemeral text and controlled tool turn | Same-thread empty baseline, pre-terminal samples where delivered, final increment and close order. |
| Codex | Configured ephemeral turn with successive late usage updates (not yet run) | A later partial update clears omitted fields from usage events and the terminal summary. |
| Codex | Direct App Server fresh and resumed turns | Prove baseline and final totals separately for fresh and nonzero resumed threads. Any resume witness is provider-only. |

Compare Claude's cache reads and writes with regular input. For Codex,
verify which cached and reasoning counts are already included in the input
and output counts. Record the order of native completion, the last cumulative
update and the resume response. A pre-completion reading alone leaves final
token counts unknown. Mark fields or cells unqualified when attribution,
baseline or completion order cannot be proved. Record `live_usage` only
when a correlated native sample arrives before native completion. Add default
route receipts to `protocol/run-evidence.json` and regenerate the tables.

### macOS arm64, 2026-12-21

Claude Code 2.1.353 used `--model haiku` (reported model
`claude-haiku-5-5`). Codex CLI 0.179.0 used `gpt-6-luna` with low
effort. These versions identify the runs. All 13 harness launches left
the guarded settings unchanged. The harness archived one persistent
Codex thread and removed the scratch run.

Claude counts below list regular input, cache reads, cache writes and
output in that order. Each restricted run emitted one usage event before
`finished` with the same counts as its terminal summary. The cache
counters were separate from regular input.

| Route | Result | Witness |
| --- | --- | --- |
| Claude restricted ephemeral prompt | Pass | `2 / 649 / 2373 / 3`, one turn, zero tool calls. |
| Claude restricted persistent prompt | Pass | `2 / 3022 / 0 / 3`, one turn, zero tool calls. |
| Claude restricted resume | Pass | Same session, `2 / 3021 / 51 / 3`, one turn, zero tool calls. The prior invocation also used three output tokens and the resumed total was three. |
| Claude restricted ephemeral workspace read | Pass for token and turn accounting | Returned the synthetic file marker. `4 / 9036 / 2585 / 140`, two turns. Complete tool-instance coverage was unverified, so the public tool count stayed unknown. |
| Claude configured ephemeral text and tool | Pass for token and turn accounting, with the failure case in the follow-up below | Both succeeded with matching usage events and summaries. Text reported `2 / 13573 / 20641 / 3` and one turn. The tool case returned the fixture marker and reported `4 / 46892 / 19573 / 365` and two turns. Tool totals stayed unknown. |
| Codex restricted ephemeral, persistent and workspace read | Blocked before launch | The core returned `permission_denied`. The prescribed workspace had a project `.codex` marker on its ancestor chain, which the restricted workspace gate rejects. Resume was skipped because the persistent run produced no session. |
| Codex configured ephemeral text and tool | Fail | Both emitted correlated pre-completion samples, then a turn-only usage event at completion. The last live samples had input, cached input and output of `21919 / 11520 / 5` for text and `43924 / 33414 / 45` for the tool case. Cache writes and reasoning were zero. Both ended with `protocol_error` and retained the last live counts as partial usage. A text repeat confirmed the CLI missed the two-second exit and settlement budget. |
| Codex configured successive late updates | Unqualified | No successive late updates were observed. |
| Codex direct App Server fresh and resumed | Pre-completion evidence only | An empty fresh thread emitted cumulative input, cached input and output of `20182 / 11520 / 6` before completion. The resume response contained the prior completed turn. The prior usage sample replayed after that response and before the resumed turn started. The resumed sample had cumulative `41545 / 31666 / 12` and native last-turn counts of `21363 / 20146 / 6`, before completion. The cumulative difference matched the last-turn counts. `totalTokens` equaled input plus output with nonzero cached input, confirming cached input is included. Reasoning and cache writes were zero, leaving nonzero reasoning inclusion unverified. Neither turn delivered a distinct post-completion update during the observation window. |

### Codex follow-up on macOS arm64, 2026-12-21 (#274)

A lab macOS host (26.6.1) ran base revision `336d2c5` with local timing
probes in the debug core, Codex CLI 0.179.0 and `gpt-6-luna` at low effort.
The restricted workspace and its ancestors had no project `.codex` marker.
The harness reported no changes to guarded settings, archived both
persistent threads and removed the scratch runs.

Counts below are input, cached input and output. Every sample included
zero cache writes and zero reasoning tokens. Direct App Server
`totalTokens` equaled input plus output with nonzero cached input.
Nonzero reasoning inclusion remains unverified.

| Route | Result | Observed order and counts |
| --- | --- | --- |
| Restricted fresh ephemeral prompt | Pass for terminal usage | Native `turn.started`, then `turn.completed.usage` with `11261 / 6656 / 5`, then one SDK usage event, then `finished` with a matching summary. One turn, zero tool calls. No separate native usage update. |
| Restricted fresh persistent prompt | Pass for terminal usage | Same order and counts as fresh ephemeral. |
| Restricted resume | Unqualified | Same session and event order. Native completion and the SDK summary reported `22538 / 17914 / 10`, including cumulative output after a prior five-token turn. The SDK reported one turn and zero tool calls. |
| Configured ephemeral prompt | Pass for pre-terminal usage | The default launch refused with `workspace_untrusted` before inference. A retry used a process-local trust entry. Native usage `15770 / 9856 / 5` arrived at 2.400 s, native completion at 2.401 s and stdin close started at 2.402 s, all relative to row start. The SDK emitted a matching live reading, then a turn-only usage event. The CLI exited zero at 2.421 s and settlement completed at 2.422 s. No post-completion usage arrived. `finished` succeeded with one turn and unknown terminal token counts. |
| Direct App Server fresh | Pre-completion evidence only | An empty thread reply, then turn start, then a correlated update of `13616 / 8960 / 5`, then completion 9 ms later. No usage update during the two-second post-completion window. |
| Direct App Server cold resume | Pre-completion evidence only | Resume replied with the prior completed turn, then replayed the prior usage before turn start. The next update reported cumulative `32605 / 22573 / 10` and last-turn `18989 / 13613 / 5`. The cumulative difference matched the last-turn counters. Completion followed 3 ms later, with no usage update during the two-second post-completion window. |

The configured retry settled in about 20 ms, within the production close
budget. A separate configured tool turn and successive late updates were
outside this follow-up.

### Claude configured failure and Codex configured close on macOS arm64, 2026-12-21 (#291)

The core at `60c4e1a` ran with Claude Code 2.1.353 (`--model haiku`, reported
`claude-haiku-5-5`) and Codex CLI 0.179.0 (`gpt-6-luna`, low effort) in
synthetic workspaces. Claude ran inside the GUI session. Codex used a
process-local trust entry. No settings file changed.

| Route | Result | Witness |
| --- | --- | --- |
| Claude configured failure | Pass | A configured run with an unavailable Haiku model name produced one native assistant error result. The SDK emitted a usage event with zero counts and one turn before `finished`, and the run returned `provider_error`. |
| Codex configured text close | Pass | Production budget: success, native usage `16162 / 9856 / 5` before completion, then a turn-only usage event, then `finished`. |
| Codex configured tool turn | Pass | A shell read of the fixture file succeeded. Cumulative live samples `16178 / 9856 / 35`, then `32420 / 26031 / 51`, then a turn-only usage event. Terminal token counts stayed unknown. |
| Codex close diagnostic, text | Fast close | `close_started` and `stdin_eof` at 1927 ms, `stdout_eof` and `native_exit` (status 0) at 1946 ms, `tree_settled` 1946 ms, `tree_reaped` and `close_verdict` (status 0) at 1947 ms. |
| Codex close diagnostic, tool turn | Fast close | `close_started` and `stdin_eof` at 3587 ms, `stdout_eof`, `native_exit` and `tree_settled` at 3606 ms, `close_verdict` status 0 at 3607 ms. |

The diagnostic ran through a wrapper that started the debug core with
`--observe-codex-close=native` and kept only the core's stderr. Every stage
settled within about 20 ms of the close start, so the production budget
needs no change on this host. The launch used no `scripts/live-run` launch
slot, so the harness settings guard was replaced by a digest comparison of
the CLI settings files before and after each run.

### Claude configured failure with nonzero counts, 2026-12-23 (#295)

Claude Code 2.1.357 ran with `--model haiku` (reported `claude-haiku-5-5`)
through the SDK. A pass-through launcher gave the CLI
`CLAUDE_CODE_MAX_OUTPUT_TOKENS=60` and noted the native result counts. The
core never sets that limit itself. After three continuations Claude ended the
turn with a `max_output_tokens` assistant error and one result with
`is_error: true` and four turns. The SDK returned `provider_error` and
emitted one usage event before `finished`, equal to the summary and to the
native counts. Counts are input, cache reads, cache writes and output.

| Route | Result | Witness |
| --- | --- | --- |
| macOS arm64, configured ephemeral failure | Pass | `8 / 87060 / 51400 / 240`, four turns. |
| Linux x64, configured ephemeral failure | Pass | `8 / 48949 / 58095 / 240`, four turns. |
| Windows x64, configured ephemeral failure | Pass | `8 / 58136 / 66136 / 240`, four turns. |

A native `--max-turns 1` cutoff in a macOS configured run also reported
nonzero counts (`2 / 15236 / 16682 / 77`, two turns). Direct runs stopped by
`--max-budget-usd` ended in `error_max_budget_usd` with zero counts after
real inference, so that lever cannot qualify the row.

Repeat with `python -m unittest tests.test_live_claude_failure_usage`. Its
docstring names the two variables it needs.

### Configured Codex close diagnostic

For the configured text and controlled tool cases, first measure close with
the current production budget. If the close times out, repeat in a guarded
scratch workspace with the debug core's `--observe-codex-close=native`
argument and the same configured run request. The guarded macOS
`scripts/live-run` launcher accepts `codex_close_diagnostic="native"` for
this launch. On Linux, start the debug core directly. It requires kernel
child subreaping and readable child lists before accepting a request, and
reaps descendants that leave the provider group. The Windows core refuses
diagnostic arguments before starting any provider.
Use the core's stdio protocol and keep stdin open for cancellation until the
terminal result. Drain stderr and retain only `codex-close` timing records.
Use the `=wrapped` variant if the configured executable is a wrapper.
In a direct launch the wrapper stage is absent. In a wrapped launch
the core measures the wrapper and leaves native exit unobserved unless
the harness can witness it independently.

Retain timings and status for stdin EOF, validated stdout EOF, native exit,
wrapper exit and tree settlement. The `close_verdict` status is zero for a
validated clean close. `tree_reaped` also records cleanup after failures.
The diagnostic extends the observation window to at most 60 seconds after
the close starts, within the caller's deadline. The core retains process
containment and reaps on cancellation or expiry. The diagnostic returns
no successful run result.
Qualification requires a conclusive observation for the route. Raise the
production budget only for a stage that the timing identifies as slow.

On the lab Linux host (December 21, 2026, codex-cli 0.179.0), the debug core
ran directly with `--observe-codex-close=native` through the SDK and a
wrapper that kept only `codex-close` stderr records. Both configured cases
used a granted scratch workspace and a direct launch (`wrapped` false).
Times below are milliseconds after close started. Status zero came from
`native_exit` and `close_verdict`.

| Case | stdin EOF | stdout EOF | native exit (status) | tree settled | verdict |
| --- | --- | --- | --- | --- | --- |
| Text | 0 | 24 | 24 (0) | 39 | 0 |
| Controlled tool turn | 0 | 23 | 23 (0) | 38 | 0 |

Production-budget runs of the same requests closed without a timeout. A
first diagnostic attempt hung until the 60 second window because the
capture wrapper filtered stderr through a process substitution that held the
pipe open. That attempt measured the wrapper and is excluded. No stage was
slow, so the close budget needs no change.

### Lab Linux host x86-64, 2026-12-21

The Python SDK and debug core at `bbe14d9` used synthetic workspaces.
Claude Code 2.1.353 selected Haiku explicitly and reported
`claude-haiku-5-5`. Codex CLI 0.179.0 used `gpt-6-luna` with low effort.

Claude counts list regular input, cache reads, cache writes and output.
Codex counts list input, cached input, cache writes, output and reasoning.
Each successful restricted SDK run below emitted one usage event matching
its terminal summary. Claude usage came with the native result. Codex exec usage came
with `turn.completed`. In both cases the SDK usage event preceded
`finished`. The SDK received no additional usage events on these routes.

| Route | Result | Witness |
| --- | --- | --- |
| Claude restricted ephemeral prompt | Pass | `2 / 649 / 2206 / 4`, one turn, zero tool calls. |
| Claude restricted persistent prompt | Pass | `2 / 2855 / 0 / 4`, one turn, zero tool calls. |
| Claude restricted resume | Pass | Same session, `2 / 2854 / 41 / 4`, one turn, zero tool calls. The preceding invocation also reported four output tokens. |
| Codex restricted ephemeral prompt | Pass | `11202 / 6656 / 0 / 5 / 0`, one turn, zero tool calls. |
| Codex restricted persistent prompt | Pass | `11202 / 6656 / 0 / 5 / 0`, one turn, zero tool calls. |
| Codex restricted resume | Fail for usage attribution | Same thread, `22420 / 17855 / 0 / 10 / 0`. The output total included the previous turn's five tokens. Usage discovery stays unavailable for resume. |
| Claude restricted ephemeral with `web_search` | Usage observed | Init listed only `WebSearch`. The two-turn public-query run succeeded with `4 / 4803 / 3103 / 244`. The response did not match the exact requested text and the tool count stayed unknown. This supplies no native-tool receipt. |
| Restricted workspace tool turns | Ineligible | The `workspace_read` profile is unavailable on Linux. |
| Claude configured ephemeral text and tool | Incomplete | The text run reported `2 / 10990 / 14881 / 4` and one turn. Two tool runs reported `4 / 38836 / 16777 / 199` and `4 / 40641 / 16812 / 187`, each with two turns. The project fixture run returned the marker. Tool counts stayed unknown. An attributable native failure result was untested. |
| Codex configured ephemeral text and tool | Pass for pre-terminal usage | A scratch workspace under the temporary folder received a verified native trust grant through `grant_workspace_trust`, and the revoke restored the profile (same file hash before and after). Both runs succeeded with the production close budget. Each emitted correlated pre-completion samples before `finished`. The text run read input, cached input and output of `16161 / 9856 / 5`. The tool run (a shell `cat` under `auto_deny`) read `16174 / 9856 / 45` then `32417 / 26027 / 50`. Cache writes and reasoning were zero. A turn-only usage event followed at completion, so terminal token counts stay unknown. |
| Codex configured successive late updates | Unqualified | No successive late updates were observed in either run. |
| Claude configured failure accounting | Not run | No safe lever produced an attributable native failure result with counts. The core refuses project settings that cap output (`env.CLAUDE_CODE_MAX_OUTPUT_TOKENS`) with `unsupported_setting`. |
| Codex direct App Server fresh and resumed | Pre-completion evidence only | An empty fresh thread reported cumulative input, cached input and output of `14534 / 9856 / 5` before completion. A new process resumed the same thread, reported the prior completed turn in its reply, and replayed those counts before the next turn. The new cumulative sample `29090 / 24387 / 10` preceded completion and its increment matched native last-turn counts `14556 / 14531 / 5`. No post-completion update arrived in either two-second observation window. Both processes exited zero and the thread was archived. |

The tested Codex exec JSON mapper starts its baseline at zero and
accumulates increases in the native cumulative counters through completion.
The restricted resume run did not exclude the prior usage.
[Codex exec usage mapping](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/exec/src/event_processor_with_jsonl_output.rs#L666-L724)

For Codex App Server, `totalTokens` equaled input plus output with
nonzero cached input, confirming cached input is included. Reasoning and
cache writes were zero in both direct turns. Nonzero reasoning inclusion
remains unverified.

### Lab Windows host x64, 2026-12-21

The Python SDK and a debug core at `60c4e1a` used synthetic workspaces on
Windows 11 x64. The `scripts/live-run` harness needs POSIX locks, so a
scratch driver launched the SDK directly and compared the hashes of the
Claude and Codex configuration files before and after. They were unchanged.
Claude Code 2.1.353 selected Haiku explicitly and reported
`claude-haiku-5-5`. Codex CLI 0.178.0 used `gpt-6-luna` with low effort.
These versions identify the runs.

Claude counts list regular input, cache reads, cache writes and output.
Codex counts list input, cached input, cache writes, output and reasoning.

| Route | Result | Witness |
| --- | --- | --- |
| Claude restricted ephemeral prompt | Pass | `2 / 649 / 2305 / 4`, one turn, zero tool calls. One usage event preceded `finished` and matched the summary. |
| Claude restricted persistent prompt | Pass | `2 / 649 / 2204 / 4`, one turn, zero tool calls. Exactly one usage event preceded `finished`, equal to the summary in every field and to native `result.usage` and `num_turns`. |
| Claude restricted resume | Pass | Same session. A resumed `OK` reply reported `2 / 2953 / 43 / 4`, equal to the prior invocation's output of four. A resumed `AGAIN` reply reported seven output tokens, so the counts were per invocation. In a follow-up run, `2 / 2852 / 42 / 7` after a prior output of four came with exactly one usage event before `finished`, equal to the summary and to native `result.usage` and `num_turns`. |
| Codex restricted ephemeral and persistent prompt | Pass | `11578 / 6656 / 0 / 5 / 0`, one turn, zero tool calls. Exactly one usage event preceded `finished`, equal to the summary and to native `turn.completed.usage`. |
| Codex restricted resume | Fail for usage attribution | Same thread, `23182 / 18235 / 0 / 11 / 0`. The output total included the previous turn's five tokens. Usage discovery stays unavailable for resume. |
| Claude configured ephemeral text and file read | Incomplete | Both succeeded with matching usage events and summaries. The file read returned the fixture marker and reported `4 / 45506 / 16630 / 154` and two turns. Tool counts stayed unknown. |
| Claude configured failure | Partial | An unknown model produced an attributable native failure result with `provider_error`, zero token counts and one turn. A failure with nonzero counts was not obtained. |
| Codex configured ephemeral text | Pass for native pre-terminal usage | The default launch needed a native trust grant, applied and revoked through the SDK. Native `thread/tokenUsage/updated` with `16379 / 10112 / 0 / 5 / 0` preceded native `turn/completed` by 1.5 ms. The caller received the live event 0.5 ms after that completion was read, so delivery to the caller before completion is not shown. A turn-only usage event followed, and terminal token counts stayed unknown. |
| Codex configured tool turn | Pass for pre-terminal usage | At `60484c9`, from a signed-in desktop session under `auto_deny`, a shell read returned the synthetic file marker. Native samples `16423 / 10112 / 0 / 50 / 0` and `32929 / 26532 / 0 / 63 / 0` preceded native completion. The SDK emitted both, then a turn-only usage event, then `finished`. The second reading reached the caller 0.9 ms after native completion was read. One turn; terminal token and tool counts stayed unknown. Over SSH the command runner timed out, with `codex exec` and a direct App Server client as well. |
| Codex configured successive late updates | Unqualified | No successive late updates were observed. |

A follow-up run at `30a18a5` used pass-through `claude.exe` and `codex.exe`
wrappers first on `PATH` that timestamped native stdout on the same system
clock as the SDK driver. It recorded the Claude persistent and resume and the
Codex restricted counts in the table. In the configured Codex run, trust was
granted and revoked through the SDK. The native usage sample arrived before
native turn completion, but the SDK caller received the live event after it.
Configuration file hashes matched before and after.

The debug core overflowed its 1 MiB main thread stack on every configured
Claude run (`thread 'main' has overflowed its stack`), which the SDK
reported as `core_error`. A copy of the debug core with a 64 MiB stack
reserve in its PE header passed the same runs, and the release core with
the default stack passed a configured Claude text run. The restricted runs
and the configured Codex runs were unaffected. The overflow was fixed on
December 23, 2026.

Configured Codex close diagnostic: the Windows core refuses diagnostic
arguments, as the previous section states. Running it with
`--observe-codex-close=native` printed its refusal and exited with status 2.
The stdin, stdout, native exit and settlement timings were not recorded.

CLI installation: `install_cli()` returned `installer_unavailable` with
reason `unqualified_platform`, remedy `manual_install` and the setup URL,
and started no installer.

Usage guard: a settled quota-only read returned a weekly Codex window and no
session window, and no Claude windows. Every guarded Claude and Codex run
returned `usage_probe_failed` within one second, before inference, with
the route receipts enabled in a local build. The core also ends its
preflight in `auth_check_failed` after a successful read, so no allowed
run could pass on any system with that code. The later usage guard rows
replace this result.

Image input: with a local route receipt for Claude Haiku on Windows, the
core of that build still returned `unsupported_input` before launch,
because it had no native acceptance adapter. The
[later rows](#image-input-qualification) replace this result.

Native turn limit: skipped. `workspace_read` is refused on Windows, so the
route has no eligible restricted tool turn.

## Native turn limit qualification

Use the installed Claude Code with Haiku selected explicitly. Use a
synthetic file and a prompt that invokes an allowed read tool. Record the
CLI version, whether print help lists `--max-turns`, native result, exit
status, usage and process cleanup before adding a receipt to
`protocol/run-evidence.json`.
Record which cap values the CLI accepted and what each run did. The
library accepts positive signed 32-bit values. Claude Code 2.1.353 on
macOS arm64 accepted `--max-turns 0` and `--max-turns 2147483648` in
direct Haiku runs, each of which succeeded after one reported turn.
Fresh ephemeral Claude `workspace_read` runs on macOS passed on December 21,
2026 (table below). Every other route refuses the option.

Discovery and inventory require Claude Code 2.1.353 or later and validate
the other scoped options in help before inference. Verify that Claude honors
the cap even when help omits it. Check result attribution, complete output
drain and exit status. At cutoff, verify `is_error: true`, subtype
`error_max_turns` and a count equal to the cap. A count one above the cap
also qualifies when the terminal reason is `max_turns`. The core returns
`protocol_error` for larger counts, after the extra turns may already have
run.

| Provider and route | Case | Status |
| --- | --- | --- |
| Claude Haiku, macOS fresh ephemeral `workspace_read` | `max_turns=1` with an allowed tool call and answer text before cutoff. Verify `limit_turns` and the partial answer. | Passed December 21, 2026 (macOS arm64, Claude Code 2.1.353, SDK entry point through a pass-through recorder): native `error_max_turns`, `is_error: true`, terminal reason `max_turns`, `num_turns: 2`, exit status 1, stdout drained and no provider process left. The SDK returned `limit_turns` with the partial answer after one tool call, with one usage event before `finished`. |
| Claude Haiku, macOS fresh ephemeral `workspace_read` | `max_turns=1` with an allowed tool call and no answer text before cutoff. Verify `limit_turns` and empty partial text. | Passed in the same session: the same native cutoff record, `num_turns: 2`, exit status 1, stdout drained and no provider process left. The SDK returned `limit_turns` with empty partial text after one tool call. |
| Claude Haiku, macOS fresh ephemeral `workspace_read` | Verify `limit_turns` on controlled cutoff runs with caps of 2 and 3. Record the reported counts. As a control, a cap above the need must finish normally. | Passed in the same session: caps 2 and 3 returned native `error_max_turns`, `is_error: true`, terminal reason `max_turns`, `num_turns` 3 and 4 and exit status 1; the SDK returned `limit_turns` with empty partial text after two and three tool calls. A control with cap 6 ended with `success`, `is_error: false`, `num_turns: 2`, exit status 0 and the expected answer. Stdout drained and no provider process was left in each run. |
| Claude Haiku, Linux and Windows | Tool-using cutoff awaits an eligible restricted tool route. On the lab Linux host (December 21, 2026), a `max_turns=2` request on Claude and Codex `prompt_only` returned `limit_unsupported` before launch, so no cutoff row could run. | Unqualified |
| Codex, all platforms | Native enforcement awaits a verified control. | Unqualified |

## Persistent and resumed structured output

### macOS arm64, 2026-12-21

Claude Code 2.1.353 (`haiku`) and Codex CLI 0.179.0 (`gpt-6-luna`, low
effort) ran fresh persistent `prompt_only` requests with one schema, then
resumed the returned ID with a different schema and a different synthetic
answer. All four runs succeeded with the validated object for that
invocation, a native session ID and a usage event before `finished`. An
unknown resume ID returned `session_not_found` before any inference for both
providers with the schema option installed. No private schema file remained
in the temp root afterward. The Claude runs reported two turns each.

On macOS, Linux x86-64 and Windows, run a fresh persistent `prompt_only`
request and resume the returned ID. Supply different schemas on the two
turns and choose distinct synthetic marker values, so prior output cannot
satisfy the resumed schema. Capture the selected CLI's help, flag scope,
native event order, session continuity, validated result and cleanup. For
Codex, also verify plain persistent runs and resume on each host. Check
private schema-file cleanup after success and failure.

On December 21, 2026, a lab Windows host passed all four routes with a local
build that enabled them (Claude Code 2.1.353 with Haiku, codex-cli 0.178.0
with `gpt-6-luna`). Each fresh persistent run returned an object matching
its own schema. Each resume used a different schema and a distinct marker
and returned an object matching only the new schema in the same session.
An unknown resume ID returned `session_not_found` with the schema option
installed, for both providers. The temporary directory had no new entries
after the runs. The Codex native event order is recorded in a separate
Windows section below.

For Claude, select Haiku and capture primary init and result session IDs,
the absence or position of replay/nested records, and the terminal object's
validation. Check that the exact unknown ID before init gives
`session_not_found` with the schema option installed.

Codex exec's documented output may omit turn IDs. Capture `thread.started`,
one `turn.started`, the current final assistant item's `item.completed`
and `turn.completed` in order, followed by clean exit. Verify the ID in
`thread.started` is a canonical lowercase UUID and matches the requested
resume ID on resume. Any turn ID seen after the start must agree with the
ID established by `turn.started`. Record whether a prior-turn assistant item
replayed. A visible replay needs an unambiguous distinction from
current-turn completions.
Leave the route unqualified if its ordered records cannot account for
which invocation produced the final item.
[Codex exec event reference](https://learn.chatgpt.com/docs/non-interactive-mode#make-output-machine-readable)

### Lab Linux host x86-64, 2026-12-21

Claude Code 2.1.353 (`haiku`, reported `claude-haiku-5-5`) and codex-cli
0.179.0 (`gpt-6-luna`, low effort) ran fresh persistent `prompt_only`
requests with schema `alpha`, then resumed the returned ID with a different
schema `beta` and a different marker. Both providers returned the validated
object for each turn, the resumed run kept the session ID, and each run
emitted one usage event before `finished`. The Codex resumed run reported
cumulative usage, as in the usage rows. An unknown resume ID with the schema
option returned `session_not_found` on both providers. An invalid Claude
object (wrong type for the schema) returned `output_invalid`. No schema
residue remained in the temporary folder after the runs. The Claude routes
qualified here. The Codex routes needed the ordered native records and an
explicit replay observation, which the next section records.

### Lab Linux host x86-64, Codex persistent and resume, 2026-12-21

Codex 0.179.0 (`gpt-6-luna`, low effort), release path through the Python SDK
with a pass-through wrapper that recorded each `codex exec` invocation's flags,
native stdout and exit status. Transcripts stay outside Git. The help of
`exec` and `exec resume` listed `--output-schema`. Fresh persistent `prompt_only`
with schema `alpha`, then resume of the returned ID with schema `beta` and a
different marker. Both argv lists carried `--json` and `--output-schema
<private file>`, and the resume argv had `resume <id>` after the schema flag.
Each schema file had mode 600 and was gone after the run, and both processes
exited 0.

Native records, in order, for both runs: `thread.started`, `turn.started`, one
`item.completed` of type `agent_message`, `turn.completed`. Neither run
carried a turn ID. The fresh `thread_id` was a canonical lowercase UUID and the
resume run's `thread.started` carried the same ID. Replay observation: the
resumed stream held exactly one assistant item, the current turn's `beta`
object, so no prior-turn assistant item replayed and nothing needed
distinguishing. The SDK returned the validated `alpha` then `beta` objects
with one session ID, one usage event and `finished` each. A plain persistent
run followed by a resume without a schema showed the same record order and
recalled the earlier marker. The two receipts are in the registry. The
Claude rows and the unknown-ID and failure cases were not repeated here.

### Lab Windows host x64, Codex persistent and resume, 2026-12-21

Codex 0.178.0 (`gpt-6-luna`, low effort) through the Python SDK, with a
pass-through `codex.exe` first on `PATH` that recorded each invocation's flags,
native stdout and exit status. Transcripts stay outside Git. The help of `exec`
and `exec resume` listed `--output-schema`. A fresh persistent `prompt_only`
run with schema `alpha` was followed by a resume of the returned ID with schema
`beta` and a different marker. Both argv lists carried `--json` and
`--output-schema <private file>`, and the resume argv had `resume <id>` after
the schema flag. Each schema file was gone after its run and both processes
exited 0.

Native records, in order, for both runs: `thread.started`, `turn.started`, one
`item.completed` of type `agent_message`, `turn.completed`. Neither run carried
a turn ID. The fresh `thread_id` was a canonical lowercase UUID and the resume
run's `thread.started` carried the same ID. The resumed stream held exactly one
assistant item, the current turn's `beta` object, so no prior-turn assistant
item replayed. The SDK returned the validated `alpha` then `beta` objects with
one session ID, one usage event and `finished` each. A plain persistent run
followed by a resume without a schema showed the same record order and recalled
the earlier marker. The unknown-ID and failure cases were not repeated here.

## Claude task-report qualification

On macOS arm64 on December 21, 2026, Claude Code 2.1.353 (`haiku`) passed
fresh ephemeral, fresh persistent and resume in one sequence through the
causal observer. Each run delivered one `checks_finished` report before the
final message's `message_stop`, the observer verdict was `pass`, and the
final prose matched the result. The prompts did not spell out the marker
line.

Run the macOS Haiku R2c.2 fresh ephemeral, fresh persistent and resume
sequence on an unpublished candidate. Use ordinary prompts that request
the task without spelling out the marker line. With the causal observer,
capture primary init and native result attribution, public marker delivery
before the final message's `message_stop`, the valid declared payload and
normal final prose. Check that the observer binds resume to the requested
persistent ID and matches the final assistant snapshot's text to that
invocation's result. The snapshot's message ID must have its own
`message_stop` paired with `message_start`.
Enable all three routes together only after the full sequence passes.

## Claude app tools

Claude app tools are available on macOS arm64, Linux x86-64 and Windows x64. Run each row on every further
OS and architecture with explicit Haiku before enabling it. Keep credentials and
transcripts out of Git. The Claude Code 2.1.353 Haiku spike observed the
connected app MCP inventory before the prompt and `system/init` afterward.

| Live row | Evidence to collect | Result |
| --- | --- | --- |
| App-only calls and reported shapes | Both allowlisted tools run once in the app's own call log. The last `mcp_status` reply before the prompt shows exactly the connected server with both tools, and `init` follows the prompt. Record the shape of both records for an `sdk` server. | Linux, macOS, Windows: passed |
| Native opt-in | The same calls with `Read`, `Grep` and `Glob` selected, and one file read. | Linux, macOS, Windows: passed |
| Unlisted tool | The server offers a third tool. The app never receives a call to it. | Linux, macOS, Windows: passed |
| Workspace settings | Project instructions, a prompt hook and a project MCP server in the workspace have no effect. | Linux, macOS, Windows: passed |
| Server loss | A crash at startup prevents the Claude session. A crash during a call ends the run with `app_server_lost`. | Linux, macOS, Windows: passed |
| Pending cancellation and timeout | Claude requests two calls while the server hangs in the first. The run stops, the server never handles the second call and its process is gone. The second call can already be in the server's pipe; the offline relay tests cover a call the core still holds back. | Linux, macOS, Windows: passed |
| Account email on the wire | Record whether the request to the model names the signed-in address outside its metadata. The row fails only if it cannot tell. | Linux: recorded, the request names it. macOS: the same. Windows: passed, outcome not kept |
| Inventory on existing Claude routes | Check reporting from init just after the prompt on restricted ephemeral, persistent and resumed runs and configured ephemeral runs. | Linux: passed. macOS and Windows: restricted routes passed, configured route not run |

The Linux results are from December 22, 2026 on a lab host (x86-64) with
Claude Code 2.1.353, Haiku and a qualification build. Claude's first
`mcp_status` reply can list no server, a few milliseconds before the app
server appears. Claude also sent `ui_invalidate`, `command_lifecycle`,
`status` and `rate_limit_event` records around and during the turn. The
offline tests replay them in this order. All rows passed on revision
`23fe4117`.

On the same day the rows passed on a macOS 26.6.1 host (arm64) with Claude
Code 2.1.354 and on a Windows 11 host (x64) with 2.1.353, with Haiku and a
qualification build of `187c9634`. The configured inventory row did not run
there, because it needs a prepared trusted workspace.

`tests/test_live_app_tools.py` holds these rows and needs no supervisor or
manifest. The core refuses the route without passing evidence, so use a
qualification build: add a temporary row for the host with its `os`, `arch`,
`minimum` and `receipt` to `app_tools_routes` in `protocol/run-evidence.json`,
run `python3 scripts/gen_protocol_tables.py write` and build the core. Do not
commit that row before every check passes. Then run:

```sh
AGENT_SUBPROCESS_CORE_PATH=/path/to/qualification/core \
AGENT_SUBPROCESS_LIVE_APP_TOOLS=/path/to/claude \
PYTHONPATH=sdks/python/src:tests python3 -m unittest -v test_live_app_tools.AppToolsQualification
```

The harness starts Claude through a launcher that passes every byte through.
It prints only field names, counts, booleans and listed literal values. An
unlisted value appears as `<string>`, so a failed check still shows which
field differs. The shapes settle three assumptions: `mcp_status` and `init`
name the origin of an `sdk` server `sdk` or `dynamic` or omit it, both list
exactly one server, and `init` lists no skills or slash commands.

The email check sets `ANTHROPIC_BASE_URL` for one session to a local sink. The
sink reads the request body in memory, compares it with the address from
`claude auth status --json`, records booleans and refuses the request, so it
forwards nothing. The row prints the finding and does not judge it. It fails as
inconclusive if no request carries the prompt or the address is unknown. The
finding covers this setup only: Claude can build its context differently for a
custom base URL.

Set `AGENT_SUBPROCESS_LIVE_CONFIGURED_CWD` to a trusted workspace for the
configured inventory row. Its approved `.mcp.json` names a server `fixture`
that runs `tests/_live_app_tools_fixture.py server <log> normal`. Ordinary
test discovery skips all live rows and checks only the fixture.

Named servers qualify separately for runs and sessions. The opt-in Haiku
rows call two servers with the same tool name, then exercise server loss.
Each server logs the tool-use ID of its call. The row matches it to the server
and call ID of the event, so swapped servers fail.
Record passing receipts per OS and architecture under
`app_tools_multi_server_routes` and `app_tools_multi_server_session_routes`.

An app system prompt qualifies separately too. The rows
`test_run_system_prompt` and `test_session_system_prompt` put one codeword in
the prompt and another in the workspace's `CLAUDE.md` and `AGENTS.md`. The
answer has to name only the first, also on the second turn of a session, and
the private file has to be gone afterwards. The run row repeats the check with
named servers. Record passing receipts under `app_tools_system_prompt_routes`
and `app_tools_system_prompt_session_routes`.

On December 23, 2026 the named server and system prompt rows, run and session,
passed on Linux (x86-64), macOS 27.2 (arm64) and Windows 11 (x64) with Claude
Code 2.1.357, Haiku and a qualification build of `0db32a60`. The other rows of
the file ran on the same build. They passed on Linux and macOS, except the
configured inventory row, which did not run on any of the three hosts. On
Windows the session row for the unlisted tool failed once, because Haiku called
the allowed `lookup` and the row allowed no call at all. The unlisted tool
never reached the app. Three repeats passed.

## Claude app tool sessions

Qualify sessions independently from one-shot runs. On each OS and architecture,
use the existing qualification build procedure with the temporary row in
`app_tools_session_routes` in `protocol/run-evidence.json`. Build from the
candidate under review and run the seven session rows with Haiku.

```sh
AGENT_SUBPROCESS_CORE_PATH=/path/to/qualification/core \
AGENT_SUBPROCESS_LIVE_APP_TOOLS=/path/to/claude \
PYTHONPATH=sdks/python/src:tests python3 -m unittest -v test_live_app_tools.AppToolsSessionQualification
```

In PowerShell, set the two executable variables with `$env:` and use the
Windows path separator in `PYTHONPATH`.

```powershell
$env:PYTHONPATH = "sdks/python/src;tests"
python -m unittest -v test_live_app_tools.AppToolsSessionQualification
```

| Row | What must happen |
| --- | --- |
| Three turns | Each turn has one distinct call ID, a started and completed event, and one matching entry in the app log. |
| Unlisted tool | The app log never contains the unlisted tool, and no event reports it as started or finished. Claude may call an allowed tool instead. If Claude makes no attempt, the row establishes only that the app received no such call. |
| Interrupt then next turn | Interrupt after the app sees its pending call. The turn ends interrupted and the next turn completes a different call. |
| Interrupt right after send | Interrupt without waiting for the turn to start. The turn ends interrupted or failed and no call reaches the app. The next turn completes a lookup. Claude may also call ping there, because the interrupted prompt stays in its conversation. |
| Close mid-call | Close after the app sees the call. The session closes and the app server exits. |
| App server death | The server exits after receiving a call. The session fails with `provider_error` and reason `app_server_lost`. |
| Earlier turn | The launcher replays the first turn's call just after the second turn's init. The relay refuses it and the app log shows only the two genuine calls. |

The launcher keeps the replay in memory and records only whether it was sent
and refused. Preserve the tool names, counts and booleans. Record the tested
CLI version and candidate revision with the receipt. Add passing rows only
after the checks pass on that OS and architecture.

All seven rows passed on December 22, 2026 on a lab Linux host (x86-64) with
Claude Code 2.1.353, Haiku and a regular release build of `177efed4`. The early
interrupt ended `interrupted`: Claude sent `init` for the prompt and then an
aborted result. In the next turn Haiku called ping before lookup, and both
calls belonged to the new prompt. The seven rows also passed on macOS 26.6.1
(arm64) with 2.1.354 and on Windows 11 (x64) with 2.1.353, on the same
qualification build as the run rows.

## Interactive turn usage qualification

Opt-in checks in `tests/test_live_turn_usage.py` compare SDK summaries with
native counters. Set `AGENT_SUBPROCESS_LIVE_TURN_USAGE=1`, the absolute
`AGENT_SUBPROCESS_LIVE_SESSION_CLAUDE` and
`AGENT_SUBPROCESS_LIVE_SESSION_CODEX` paths, and
`AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE` to a pre-trusted scratch workspace
with a readable file. The app-only row needs an app-session qualification
build. Rows use Haiku or gpt-6-luna with low effort. The recorder saves numeric
observations, and the tests print counts, booleans and outcomes. Add a route
receipt after its row passes. Installed help was checked with Codex CLI
0.179.0 and Claude Code 2.1.353.

On December 22, 2026, every row compared five turns with the native
counters: two with a tool call, one interrupted at an approval, the next
one, and one after a cold resume. App-only rows compared two turns with one
app call each.

| Route | macOS arm64 | Linux x86-64 | Windows x64 |
| --- | --- | --- | --- |
| Claude, persistent `ask` | Passed | Passed | Passed |
| Claude app tool session | Passed | Passed | Passed |
| Codex, persistent `ask` | Passed | Passed | Open |

Claude Code was 2.1.353 (2.1.354 for the macOS app session) and Codex CLI
0.179.0. On December 23, the Codex row passed again on Linux with 0.180.0 and
failed three of three times in a Windows desktop session with the same version.
There Codex sends no usage sample for an interrupted turn. The next sample
includes the tokens of both turns, so the SDK reports both as unknown instead
of a wrong count. The Windows row stays open, and resume was not reached
there. Ephemeral `user_cli` sessions and other approval modes have not run.

[Codex App Server protocol](https://learn.chatgpt.com/docs/app-server)
[Claude Code stream JSON](https://code.claude.com/docs/en/headless#stream-responses)

## Subscription usage guard

`tests/test_live_usage_guard.py` runs the witnesses with explicit
`model="haiku"` on Claude and `gpt-6-luna` at low effort on Codex. A
pass-through launcher notes prompts and model output. Each platform and
provider needs these rows for every window it opens:

- allowed: the threshold is above the reading, and the run answers
- refused: the threshold is below the reading, under both policies. The
  launcher sees no prompt and no model output. An all-zero reading leaves
  this row open.
- missing window: `"refuse"` starts no inference, `"allow"` answers
- Claude only, old record: with the refresh blocked, a record older than
  90 seconds refuses. With the refresh, the same state gets a new reading.

| OS | Provider | Allowed | Refused | Missing window | Old record | Session | Weekly |
| --- | --- | --- | --- | --- | --- | --- | --- |
| macOS | Claude Haiku | Pass | Pass | Pass | Pass | Not reported | Pass |
| macOS | Codex | Pass | Pass | Pass | Not applicable | Not reported | Pass |
| Linux | Claude Haiku | Pass | Pass | Not observed | Pass | Pass | Pass |
| Linux | Codex | Pass | Pass | Pass | Not applicable | Not reported | Pass |
| Windows | Claude Haiku | Pass | Pass | Not observed | Pass | Pass | Pass |
| Windows | Codex | Pass | Pass | Pass | Not applicable | Not reported | Pass |

These rows passed on December 23, 2026 on macOS 27.2 (arm64), Linux
(x86-64) and Windows 11 (x64) with Claude Code 2.1.357 and codex-cli
0.180.0, each with a build of `067781c8`. The Claude account on Linux and
Windows reported both windows, so no missing window was observed there. An
old record refuses under both policies. In an earlier build, the first Claude
run on Linux and Windows started without a usage record and passed with a new
one. Refusals took about 2 to 3 seconds on Codex and 0.4 to 3 seconds on
Claude.

The Codex account check no longer uses an empty state directory. With one,
App Server indexed all saved sessions again before it answered: 8 to 10
seconds on a Mac with 661 sessions, 0.1 to 0.2 seconds with Codex's own.
On all three systems, four inventories with usage ran next to an active
`codex exec`. Each took 1.6 to 2.7 seconds, and the session finished
normally without a database or lock message.

Six guarded Claude runs over about 80 seconds passed on each system with
cached readings. On Linux, a stored profile time set back by three days made
Claude refresh its profile. The run that did so passed. Guarded runs in the
following 20 seconds returned `usage_unavailable`, because the cached reading
was older than the new profile time. Claude did not refresh a profile that
was 16 hours old.

Not proven: that `codex exec` uses the account that App Server reported,
that Claude's `.claude.json` is unmodified, and the windows marked as not
reported. The guard recognizes `workspaceRoutingReady`, the value in the tagged Serde
declaration and generated schema.
[Account routing](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/v2/account.rs#L672)
[Quota response](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/v2/account.rs#L392)
[Quota reader](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server/src/request_processors/account_processor.rs#L1215)
[Notification declaration](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/v2/account.rs#L703)
[Generated notification schema](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/schema/json/v2/AccountUpdatedNotification.json)

## Image input qualification

Set `AGENT_SUBPROCESS_LIVE_IMAGE_INPUT` to the absolute path of a signed-in
Claude CLI and `AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE` to a synthetic
workspace. The core and the SDK need a route row for the host, so qualify a
new one in a local build with a provisional row.

```bash
PYTHONPATH=sdks/python/src:tests python -m unittest -v test_live_image_input
```

| Row | What must happen |
| --- | --- |
| One PNG, one JPEG, portrait 1080x1920 | Claude reads the random number that only the still shows. |
| Four stills with a repeated one | Claude reads all four numbers in attachment order. |
| Long replay | Three stills with about 1.5 MiB of base64 come back in one record. |
| Converted stills | One still over 2,000 pixels and one over 500 KiB return `unsupported_input`. No prompt is sent. |
| Broken still | The run returns `invalid_request` and no turn starts. |
| Cancel during the hold | The launcher keeps back the acceptance. The run ends `cancelled` and no prompt is sent. |
| Never accepted | The run returns `unsupported_input` after 30 seconds and no prompt is sent. |

The launcher records the kind of each turn record and the SHA-256 of each
image. Every answered row requires one held message, its replay with the same
digests in order, a result with zero turns and zero tokens, one prompt, one
replay of it and one result with a turn. No row may leave a file or folder
named after its session in the Claude configuration or the temporary folder.
Only names are checked, so a copy under another name would not be found.
The first rows on Linux and Windows searched only the `projects` folder.
Haiku sometimes misreads a digit, so an answer gets three tries with new
numbers, while the records have to be right on every try.

| OS | Restricted ephemeral Claude Haiku | Held-turn release | Guard with images |
| --- | --- | --- | --- |
| macOS | Pass | Pass | Closed |
| Linux | Pass | Pass | Closed |
| Windows | Pass | Pass | Closed |

On December 23, 2026 every row passed on macOS (arm64), on a lab Linux host
(x86-64) and on a lab Windows host (x64), with Claude Code 2.1.357, which
resolved `haiku` to `claude-haiku-5-5`. Linux and Windows used release
builds of `f9e65ac5`, macOS a build of `067781c8`. The answered rows took
1 to 3 seconds.

On macOS Haiku misread some stills, and sometimes answered one still with
the same number twice. The records of those runs show one image and one
prompt. In 96 direct CLI runs with one still, the input token count was the
same for every run of the same size, so no image was delivered twice.
Images up to 511,108 bytes came back unchanged and one of about 513,000
bytes was converted to JPEG. A side over 2,000 pixels was scaled down.

[`shouldQuery`](https://code.claude.com/docs/en/agent-sdk/typescript#sdkusermessage)
holds a message without a turn,
[`--replay-user-messages`](https://code.claude.com/docs/en/cli-reference)
returns the accepted messages and
[`DISABLE_COMPACT`](https://code.claude.com/docs/en/env-vars) turns
compaction off. The zero-turn result of a held message is observed behavior,
so the core checks it on every run.

### Codex images

These rows run with `gpt-6-luna` at low effort. Set
`AGENT_SUBPROCESS_LIVE_IMAGE_INPUT_CODEX` to the absolute path of a signed-in
Codex CLI and use the command above. The hook canary and the pins row change
`config.toml` and restore it. They run only with
`AGENT_SUBPROCESS_LIVE_CODEX_CONFIG=1`, on lab hosts. The managed hook row
needs `AGENT_SUBPROCESS_LIVE_MANAGED_HOOK`, the path of the file that the
hook writes.

| Row | What must happen | macOS | Linux | Windows |
| --- | --- | --- | --- | --- |
| Stills | One PNG, one JPEG, portrait, four with a repeated one, about 1.5 MiB of base64 and one over 2,048 pixels are answered in order. | Pass | Pass | Pass |
| Refusals | A broken still, a cancel during the hold and a withheld confirmation send no prompt. | Pass | Pass | Pass |
| Defaults | An omitted model and effort come from the catalog. | Pass | Pass | Pass |
| Long turn | A turn over 60 seconds after the release still succeeds. | Pass | Pass | Pass |
| Residue | No file under `CODEX_HOME` or the temporary folder holds the images, the prompt or the instructions, and `config.toml` is unchanged. | Pass | Pass | Pass |
| MCP and `notify` canary | Neither runs in an isolated thread, and both run in the control. | Pass | Pass | Pass |
| Hook canary | Trusted user hooks do not run in an isolated thread, and run in the control. | Not run | Pass | Pass |
| Pins through the product | A user configuration that inflates or compacts images has no effect. | Not run | Pass | Not run |
| Managed hook | It runs, and the image run is answered. | Not run | Pass | Not run |

On December 23, 2026 the rows ran on macOS (arm64), on a lab Linux host
(x86-64) and on a lab Windows 11 host (x64), with codex-cli 0.180.0 and
release builds of `e5d510fd`. Codex confirmed the images 0.87 to 2.73 seconds
after the launch and returned every still unchanged. The residue row searched
the files changed since the start of the run for plain and base64 pieces, so
it would not find a compressed copy. Both providers share the fixture, so
the Claude rows ran again on all three systems that day and passed. On Linux
the row with four stills needed a second try.

The JPEG row and the row with four stills failed on Linux and Windows until
the JPEG had 1024x512 pixels, as described below. The rows that had passed
before were not repeated after that change, so the tests come from different
commits:

| Tests | macOS | Linux | Windows |
| --- | --- | --- | --- |
| `e5d510fd` | None | All other rows | All other rows |
| Uncommitted, between `e5d510fd` and `1124e17a` | None | Hook canary, managed hook | None |
| `1124e17a` | All other rows | None | Hook canary |
| `00c2df83` | One JPEG, four stills, long turn | One JPEG, four stills, pins | One JPEG, four stills |

The uncommitted versions differ from `e5d510fd` in the picture margin and the
question. Both rows that used them send one PNG.

Models other than `gpt-6-luna` are not live-tested. The refusal for models
without image input is covered by fake App Server tests only.

#### Misread stills

Codex kept the stills unchanged and in order in every misread library run
below. The first tries failed because the model misread the pictures:

1. Dot matrix digits, as in the Claude rows: misread in 12 of 12 runs on
   macOS. The stills show four colored squares since then.
2. A JPEG of 512x128, then of 512x256 with a margin, with ordinary Huffman
   tables and with a clearer question: the JPEG row and the row with four
   stills failed all three tries, on Linux with both sizes and on Windows
   with 512x256.
3. The same picture at 1024x512, because the macOS runs in this table
   showed that the model misreads 512x256 as a PNG and through `codex exec` too.

| Squares | Route | macOS | Linux | Windows | Read right |
| --- | --- | --- | --- | --- | --- |
| JPEG 512x128 | Library | Not run | 1 of 6 | Not run | 1 of 6 |
| JPEG 512x256 | Library | Not run | 0 of 9 | 0 of 6 | 0 of 15 |
| JPEG 512x256 | Plain `codex exec --image` | 0 of 3 | Not run | Not run | 0 of 3 |
| PNG 512x256 | Library | 0 of 2 | Not run | Not run | 0 of 2 |
| PNG 512x256 | Plain `codex exec --image` | 0 of 1 | Not run | Not run | 0 of 1 |
| JPEG 1024x512 | Library | 4 of 5 | 3 of 3 | 2 of 2 | 9 of 10 |

The table counts the JPEG or the single PNG of a run, not the other stills
beside it. In the one miss at 1024x512, the answer left out the line for the
JPEG, and the second try passed. Both routes sent the image part in the same
form: the right media type, the unchanged file bytes and no `detail`. These
counts are small and do not show why the model misreads a still.

#### Hooks on macOS

There is no hook canary on macOS, because it would change the owner's Codex
configuration. The evidence there is indirect: a spike with codex-cli 0.180.0,
in which Codex reported no hook in the isolated thread and two runs of the
trusted user hooks in the control, and the Codex source, which limits
isolated threads to managed hooks.

#### Configuration overrides

On December 23, 2026 direct App Server runs on a lab Linux host with
codex-cli 0.180.0 checked the three configuration overrides against a user
configuration with the opposite values. Four stills with 112 KB of base64
came back as a record of 49.5 MB without the overrides and unchanged with
them. The user values compacted the thread before the prompt and after the
answer, and the overrides prevented both. Codex still reported the
compacted turns as completed, so the core stops on the compaction itself.

### Image rows with other features

Combining images with the usage guard stays closed. It needs proof that quota
expiry prevents delivery while the prompt write is blocked, and on Windows
that the deadline holds through completion of the overlapped pipe write.

The contained JPEG validator uses `zune-jpeg` 0.5.17 with strict mode and
platform SIMD disabled. It adds `zune-core` 0.5.5. The previous
`jpeg-decoder` 0.3.2 is in maintenance mode. The crate registry records
new stable zune JPEG and core releases in December 2026. RustSec showed
no applicable advisory for the selected versions.
[zune-jpeg registry](https://index.crates.io/zu/ne/zune-jpeg)
[zune-core registry](https://index.crates.io/zu/ne/zune-core)
[jpeg-decoder maintenance notice](https://github.com/image-rs/jpeg-decoder)
[RustSec](https://github.com/RustSec/advisory-db)
[Claude message contract](https://code.claude.com/docs/en/agent-sdk/typescript#sdkusermessage)
