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
and `scripts/package.py check-source` on Linux, Windows and macOS 26
(Apple Silicon). These jobs use fake executables and synthetic account
responses.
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

## Interactive release evidence

Both adapters implement `auto_review` and `full_access` and cover them
with fake CLI tests. Version 0.5.0 keeps all four provider/mode pairs out
of release inventory. The host lacked authorized controls to grant
credentials to the provider process alone and to track and confirm exit
of all descendants, including detached ones. The four elevated live
checks remain unverified. Release conformance checks both providers'
inventory and `unsupported_setting` refusals using fake executables.

The separate Codex `ask` cold-resume check passed on CLI 0.177.0. A fresh
App Server resumed the native thread ID. Its resume response included
`environments`. The core verified the local workspace and exact runtime
roots with a same-connection metadata read before the first turn,
which completed. Fake CLI tests cover the fallback when the resume
response omits `environments`. [Provider versions](providers.md#interactive-compatibility)

## Live checks

Live checks confirm behavior that fake CLI cases already cover. They run on
macOS, never in CI, on the maintainer's normal signed-in Claude Code and
Codex with their real user configuration, so the user's hooks, MCP servers
and plugins start. Claude Code runs only with `--model haiku` selected
explicitly, Codex only with `gpt-6-luna` and low effort. Workspaces hold
synthetic files only. The harness and the checks never write, move or
delete anything in `~/.claude`, `~/.claude.json` or `~/.codex`; the CLIs
write their own session stores. Evidence records versions, outcomes and
counts, never transcripts, session or thread IDs, titles, file contents or
anything from the user's configuration.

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

To diagnose the Claude TLS and Codex backend gates from the same terminal,
run both probes from the checkout:

```sh
python3 -B scripts/live-claude-probe tls; python3 -B scripts/live-run probe-codex-backend
```

The TLS probe sends a credential-free HTTPS HEAD through the harness
proxy under Seatbelt. It prints the exit code, error class and furthest
observed stage. On failure it also classifies the first stderr line without
printing its text. The proxy reports whether it received a CONNECT, allowed
the host and connected upstream. Redacted paths are grouped by run root,
invoking home, system temp area (`/private/var/folders`) or other.
If the probe sees a denial for an allowlisted trust service, it can
repeat the failed request with that service enabled.

The Codex probe checks the default backend in a child with the
watchdog's environment and process settings. It prints the backend
and booleans for the checks it reached, including where it found an
additional config layer. It checks credential metadata
and reads the user config to select the backend. To check a specific
row's workspace layers, pass its root (the parent of `ws`) with
`--row-root`. The default uses a fresh row name under the fixed Codex
workspace without creating it. Neither probe spends the launch budget.

#### Stopped launch interlock

The harness keeps the elevated launch record in
`~/.agent-subprocess-live/elevated-lease`. A guard failure, an unfinished
lease, or a late settlement leaves the record in place. It survives a
supervisor restart and blocks launches, status auth probes, and archive
helpers. `status` still reports the run's counters before reporting the
stop. Preserve the control record and scratch directory for diagnosis.

Inspect a retained record from the same environment as the campaign:

```sh
scripts/live-run recover --holder <campaign-holder> --dry-run
```

Independent settlement evidence must cover credential and proxy
revocation, all tracked exits, and a passing comparison of guarded
configuration. The inspection checks recorded process groups and reports
the last launch kind. Keep the record if any settlement evidence is missing.
After verification, the authorized maintainer uses the same campaign
holder to clear the interlock and finish:

```sh
scripts/live-run recover --holder <campaign-holder> --attest-settled
scripts/live-run finish --holder <campaign-holder>
```

If using the Orchestrator kit, take its live-cli lock before recovery.
The recovery command acquires the exclusive launch lock and leaves
scratch and archives for `finish`.
These probes use a synthetic broker and fixture processes. Signed-in
elevated launches require separately verified host controls.

Use `python3 -B scripts/live-claude-probe keychain` to compare the
watchdog's IPC audit with the broader PID-matched log for Claude's
signed-out probe and the system security fallback. The probe prints
IPC classes and redacted denials. It uses a disposable home and gives
neither process Keychain IPC access. The campaign prints a fixed stage
on each failed row.

Run `scripts/live-elevated --holder <campaign-holder> --probe-only` to
reproduce the native campaign's backend probes. This uses the same
watchdog, scratch layout, configuration guard, and IPC audit. It stops
after signed-out backend and Keychain IPC discovery, before any
credential read grant, and needs no SDK core. Output includes the
recorded IPC classes and the assembly step for a refused probe profile.
The security fallback uses one launch and can briefly recheck its closed
log window for a delayed kernel denial. The audit accepts coalesced kernel
reports for the exact probe PID in the current window. Both campaign modes
report the probe's exit and block status, the security probe's Mach and read
grants, and its PID source.
Codex initialize failures include a fixed error class and the App Server's
Seatbelt denial operation and target categories from its audit window, plus
whether it created its installation ID. When the reducer sees a permission
error on stderr, it also reports fixed path and operation labels from the
first matching line. Codex help, version, and signed-out backend probes use
a disposable home that the watchdog removes after settlement. The signed-out
probe sets `CODEX_HOME` explicitly and allows writes to its exact
installation ID and private temp subtree.
Native Codex profiles grant the named disk-space query used by SQLite
and read access to the exact package manifest if present. Package
discovery also gets metadata access to the two exact helper and
resource directories. Codex gets metadata access to `/etc` and
`/private/etc` so it can resolve the macOS alias. It gets read access to
the exact `codex/config.toml`, `codex/requirements.toml` and
`codex/managed_config.toml` files under both spellings. A bare startup
permission error is reported as `managed-config-denied` if opening one
of those admin paths also returns a permission error. The elevated
campaign separately requires a host without managed configuration.
The campaign subscribes to the Seatbelt log before starting either
Codex probe and reduces records for the App Server PID within that
window. The signed-in probe also watches for Keychain helper activity.

Open a terminal on the macOS host and start the Seatbelt log stream.

```sh
/usr/bin/log stream --predicate 'sender == "Sandbox"'
```

From the checkout in a second terminal, generate a fresh bundle and run it.

```sh
bundle="$(mktemp -d "${TMPDIR:-/tmp}/codex-backend.XXXXXX")/probe"
python3 -B scripts/live-run dump-probe-profile codex-backend --out "$bundle" --backend file
python3 -I -B "$bundle/run.py"
```

Use `--backend keychain` if the campaign selected that backend. The exporter
uses the argument to select the probe's backend without looking up a login.
The bundle contains `profile.sb`, `launch.json` with the Seatbelt command,
its working directory and clean environment, and `run.py`. The driver
binds a loopback proxy that rejects every destination, refreshes the
reducer deadline and runs the command with the captured profile. The
campaign reducer sends the same requests and prints the native PID and
any fixed error labels. Exit 1 means signed out. On exit 81, the driver
reports which startup files appeared. If the installation ID is absent,
a second process under the same profile checks the exact file creation,
locking, mode change and write, then the driver removes the test file.
Use a fresh bundle for each cold start. Keep the bundle on the host
because its files contain absolute paths.

Run `python3 -I -B "$bundle/run.py" --trace` on a fresh bundle to set
`RUST_LOG=trace` for the native App Server. The driver saves native stderr
to the private `native-stderr.log` and prints its last 30 lines with home
and bundle paths redacted. A failed initialize also runs named startup
checks under the same profile. The native config check uses Codex's
`--print-startup-config` and reduces its response to a status.

Use `dump-probe-profile codex-auth --out "$bundle" --backend file` to
replay the signed-in auth stage’s profile with a disposable home and a
synthetic pre-existing installation ID. The replay has no credential file
or Keychain grants. Its driver reports the reducer’s exit and stage and
prints only a redacted stderr tail from memory. Exit 1 at `account-read`
is expected because the replay has no subscription login.

The campaign's signed-in probe runs Codex App Server over stdio with
`account/read` and `refreshToken=false`. It uses the owner's default
Codex store for the chosen login backend and a private scratch directory
for the startup databases. The profile lets Codex normalize the existing
installation ID to mode 0644. The campaign collects the version before
running its auth gate and includes fixed auth-stage diagnostics in the
row summary. Signed-in Codex can create the exact `tmp` directory and
manage helpers under `tmp/arg0-macos`. The profile also allows reading
`/dev/urandom`, listing the exact packaged `bin` directory, and checking
metadata for its optional `codex-code-mode-host`. If initialization
fails without a specific error and the audit sees a denial on one of
these targets, the row reports `initialize-with-sandbox-denials` and
the redacted denial list.

These are the phases of Codex 0.177.4 stdio startup before the state DB.

1. The native loader starts the process. Codex loads the disposable
   home’s optional `.env`, discovers its package layout, and tries to
   create and chmod its arg0 helper directory, take its lock and make
   helper symlinks. Alias setup errors become warnings. It then builds
   the runtime and parses the CLI flags.
   [Arg0 startup](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/arg0/src/lib.rs#L150-L237)
2. The App Server validates the stdio transport settings, resolves and
   canonicalizes `CODEX_HOME`, determines the startup working directory
   and runtime executable paths, then loads local, project and managed
   configuration. Managed startup loads the selected auth store,
   resolves managed configuration and reloads the effective settings.
   The server validates and initializes auth again and synchronizes the
   default client residency setting.
   [App Server startup](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server/src/lib.rs#L487-L579)
   [Managed startup](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server/src/config_manager.rs#L486-L550)
3. Codex prepares code-mode and HTTP options, discovers environments
   from the disposable home or environment variables, and prepares
   telemetry before calling SQLite initialization. On stdio the daemon
   `setrlimit`, socket startup lock and daemon stderr file maintenance
   are skipped. The standard local environment does not spawn an exec
   helper during discovery. SQLite initializes before the stderr trace
   subscriber is installed, so a failed pre-DB launch can produce only
   warnings and the final native error even with tracing enabled.
   [CLI stdio dispatch](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/cli/src/main.rs#L1282-L1327)
   [Environment discovery](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/exec-server/src/environment.rs#L180-L206)
   [State and tracing initialization](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server/src/lib.rs#L580-L734)

The config layer reader can propagate a permission error without the
path. `CODEX_HOME` lookup and the environment config reader add path
context to their errors. The reduced probe error class alone cannot
identify the failing operation.
[Config layer I/O](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/config/src/loader/layer_io.rs#L140-L179)
[Home lookup](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/utils/home-dir/src/lib.rs#L20-L45)
[Environment config I/O](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/exec-server/src/environment_toml.rs#L312-L326)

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
  for the same thread, turn and item.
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
