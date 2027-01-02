# Fake CLI

Script provider behavior through the fake CLI for offline tests.

- `src/core/crates/fake-cli` is a scripted stand-in for both CLIs.
- A runner writes each provider's scenario to a file and passes the fake as an
  executable override with the scenario path as its fixed launcher argument, because the
  provider environment is allowlisted.
- For discovery without an override, a copy of the fake reads the sidecar
  `<executable>.scenario.json` next to it instead, and every argument is a provider
  argument.
- The fake classifies each invocation:

| Kind | Arguments | Behavior |
| --- | --- | --- |
| `version` | `--version` | Prints `version`, or never answers for `{"hang": true}`. |
| `help` | `... --help` | Prints that subcommand's file from `tests/conformance/help`, changed by `help`. |
| `session` | `app-server ...` or `--input-format stream-json`, when the scenario has a `session` section whose `select_argv` accepts them (all of them without one) | Runs the scripted interactive session (below). |
| `account` | other `app-server ...` | Answers the Codex App Server `initialize`, `initialized` and `account/read` handshake, then an optional `account/rateLimits/read` from `usage`. |
| `account` | `... auth status --json` | Prints the Claude status from `account` and exits 1 when `loggedIn` is false. |
| `agents` | `... agents ... --json` | Prints the list in `agents` (or `raw`) after its `before` steps. |
| `usage` | other `--input-format stream-json` | Answers the Claude `initialize` and `get_usage` control requests from `usage`. |
| `run` | anything else | Runs the `run.steps` script. |

## Session scripts

- A `session` serves the Claude stream-json mode and the Codex App Server mode with one
  engine.
- The required `script` consumes stdin frames in wire order.
  - `expect` takes the next frame, which must contain its pattern or equal it with `exact`.
  - Other frames fail the run except those named by a `defer` pattern. Those wait for later steps (Claude queues a user frame sent during a turn).
- `capture` keeps values by JSON pointer, `send` writes a frame, `expect_eof` waits for
  stdin to close, `stop_reading` stops reading so the writer's pipe fills, and `spawn`
  starts a grandchild that shares the output pipes, as in run steps.
- Frames may use `$var`, `$concat` and `$template`, the frame shapes recorded from
  Claude Code 2.1.340 and codex-cli 0.175.0 in `src/core/crates/fake-cli/src/templates.json`, adjusted by a JSON merge patch.
- After the script the fake waits `eof_timeout_ms` for EOF.
- Input the script never consumed fails the run (exit 99) unless `allow_unexpected` is
  set, also before a scripted `exit`.
- With `allow_late_stops`, a well-formed stop after the script is accepted and the fake
  keeps waiting for EOF: Claude's `interrupt`, or a Codex `turn/interrupt` of a thread
  and a turn that the script names.
- The fake records each received frame as `received`, and each step as `step` before it runs.
- Only a script that runs to its end records `completed` with its exit code. This proves a finished conversation; the last `step` shows where a killed fake stopped.

## Run steps and observations

Steps can:

- Read and check stdin; emit JSON records whole, repeated or split into byte chunks; write raw stdout or stderr.
- Sleep, ignore SIGTERM, close stdio, hold a file lock, write its PID to a file, start a new session.
- End its main thread while another thread runs (Linux), wait for a file, record whether a file descriptor is open, spawn a grandchild sharing output pipes.

Other scenario fields and records:

- An `account` section can run `before` steps ahead of its answer, for example to start
  such a helper during a probe.
- `expect_argv` checks the received arguments; in `equals`, `{cwd}` stands for the
  fake's working directory and `{cwd_json}` for it as a JSON string.
- `run.record_file_arg` names an option whose next argument is a file; the fake records
  that path and the file's text at launch, and a case's
  `observed.<provider>.recorded_file` compares the text as JSON (`json`) and checks that
  the path is gone once the run has finished (`absent_after`).
- The fake appends what it observed (arguments, working directory, parent PID and parent
  executable, stdin, probe progress and failed assertions) to its observations file.
- `ppid` and `parent_exe` come from the operating system on macOS, Linux and Windows
  (`null` when it cannot say), so a test can prove which process started the fake.
- It records only the environment variables the scenario lists in `record_env` (a value
  that is not Unicode as `{"hex": ...}` with its exact bytes), and a case may only
  assert variables it declared there.
- A failed assertion fails the case.
- The schema is [`fake-cli-scenario.schema.json`](../../src/protocol/schema/fake-cli-scenario.schema.json).

## Fixture bounds

The fake bounds work to fail mistaken scenarios before exhausting memory.

| Item | Limit |
| --- | --- |
| Scenario | 4 MiB |
| Stdin record | 2 MiB |
| Control message | 1 MiB |
| Generated string or raw write | 16 MiB |
| Expanded text per emitted record | 64 MiB |
| Repeated records per step | 100,000 |

- The fake checks a size before allocating.
- A step over a limit is a failed assertion.
- Paths a scenario names (`touch`, `wait_for_file`, `hold_lock`, `write_pid`, `observe`)
  must be relative and stay inside the scenario's directory, including after resolving
  symbolic links and junctions.
- The fake reserves `.fake-observations` for its lock and staging file.
- If a writer is killed mid-record, the next writer reclaims the staging file under the
  lock before appending.
