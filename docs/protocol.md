# Core protocol

Status: version 1. The Rust core implements it and the Python SDK speaks it
from 0.4. The [conformance suite](#conformance-suite) took its reference
behavior from the Python package 0.3, which ran the session logic in
process.

The JSON Schemas in [`protocol/schema`](../protocol/schema) are the
normative message definitions. This page explains how the messages fit
together. Where the two disagree, fix whichever is wrong in the same change.

## Overview

An SDK starts one core process per operation, by absolute path, with no
arguments. A release core started with any argument writes one line to
stderr and exits with status 2 before `hello`; it reads no stdin and starts
no provider. A debug build does the same for every command line except its
discovery probe (see Conformance suite). An operation is one run or one
provider inventory. The SDK and the core exchange JSON lines over the
core's stdin and stdout:

1. The core writes `hello`.
2. The SDK checks `hello`, then writes one operation message: `run` or
   `list_providers`.
3. For a run, the core writes zero or more `event` frames.
4. The core writes one `finished` frame after provider cleanup and exits.
5. At any time after the operation message, the SDK can write `cancel` or
   close the core's stdin to request cancellation.

## Framing

- Each frame is one UTF-8 JSON object on one line, terminated by `\n`.
  Every frame has a string `type` field.
- The core writes only protocol frames to stdout. It writes diagnostics to
  stderr, which the SDK drains continuously and discards unless the caller
  enables a debug option. Diagnostics never contain prompt text, provider
  output or account data by default.
- Frame caps include the terminating newline:

  | Direction | Cap | Covers |
  | --- | --- | --- |
  | SDK to core | 8 MiB | A 1 MiB prompt after worst-case JSON escaping |
  | Core to SDK | 32 MiB | A 4 MiB answer snapshot after worst-case JSON escaping |

- A frame is invalid when it is over the cap, the final line is
  unterminated, it is not UTF-8 or not a JSON object, its `type` is unknown
  or out of order, or it does not match its schema.

### Frame errors

| Reader | When | Outcome |
| --- | --- | --- |
| SDK | Before a valid `hello` | `core_error`, or `timed_out` when the deadline ended the wait and `cancelled` when the caller cancelled first. No provider has started, so the SDK kills the core on every platform. |
| SDK | After `hello`, before a valid `finished` | The SDK discards that frame and every later byte, but keeps draining stdout until EOF so a blocked core write cannot stop the core from exiting. It closes the core's stdin, which requests cancellation and cleanup, and settles as described under [watchdog](#watchdog): `cancelled` if the caller had cancelled, `timed_out` if the deadline had passed, otherwise `failed` with `core_error`. |
| SDK | After a valid `finished` | Ignored. The result is already settled. |
| Core | The operation frame, attributable | A `run` frame with a valid `run_id` and `provider`, or any `list_providers` frame: the core writes a failed `finished` with `invalid_request` and starts no provider. For an inventory both entries carry `invalid_request`. |
| Core | The operation frame, not attributable | The core writes nothing more and exits with status 2. The SDK sees a core that exits without `finished` and reports `core_error`. |
| Core | After the operation frame, before `finished` | Not a cancellation. The core stops every provider process it started, waits for cleanup, and writes a failed `finished` with `invalid_request` (for an inventory, on both entries). This also holds while the core is still cleaning up after a `cancel`. |
| Core | After `finished` | Ignored. The core is exiting. |

An SDK that follows this page never sends an invalid frame, so the core
rows guard against SDK defects and protect the provider processes.

## Versioning

- `hello.protocol` carries the protocol major version. This page and the
  schemas describe version 1. The schema IDs end in `/v1/`.
- Within a major version, changes only add optional fields. Readers ignore
  fields they do not know. Removing or retyping a field, or changing a
  rule on this page, needs a new major version. These rules apply from the
  first release of protocol version 1.
- The core, the protocol and every SDK release together under one version
  number, and each SDK pins the exact core version it bundles. A new error
  code or activity name is therefore a minor contract change: it is listed
  in the changelog, and an SDK only ever meets the values of its pinned core.
- `hello.core_version` is the core's release version.
- New request features are opt-in. The core lists the request features it
  implements on the wire in `hello.features` (`output_schema`, `session`,
  `reports`; the core lists `session`). The SDK sends an opt-in request field only when the
  core listed its feature (`resume_session_id` belongs to `session`), and
  the core sends an opt-in value only for a request that carried its field:
  the `report` event kind and the `report` member on any event (`reports`),
  `structured_output` and the `output_invalid` code (`output_schema`), and
  the `session_not_found` code (`resume_session_id`; a fresh `session`
  request never gets it). An SDK treats an unsolicited opt-in value as a
  frame error. Two additions are
  always on: `hello.features` and the inventory entry's `features`.
  Requests without opt-in fields see the same statuses, codes, events,
  result fields and provider arguments as before.

## Handshake

The SDK sends nothing until it has read and checked `hello`. The handshake
counts against the caller's deadline, and the outcome depends on what ends
it:

- The deadline passes before `hello` arrives: `timed_out` with `timeout`.
- The caller cancels before `hello` arrives: `cancelled` with `cancelled`.
- Otherwise `core_error`: the first frame is malformed, oversized or not
  `hello`, `protocol` is not the major version the SDK implements,
  `features` does not list a feature the request opts into (a missing list
  is empty), or the core exits or closes stdout without writing `hello`.

No provider process starts before the operation message, so in each of
these cases the SDK kills the core on every platform and has made no write
attempt. Conformance cases assert both, and that no fake CLI was launched.

The first of these causes wins, in the order the SDK observed them; a
deadline that falls on the same clock tick as an observation counts first.
A cause does not interrupt a launch still in progress: the launch stays
pending, and a core that attaches after a cause is killed at once, on POSIX
too. Only watchdog expiry abandons a launch that never attaches. The result
settles once the core has exited. The first cause, or an earlier exit of
the core, arms the [watchdog](#watchdog): when the OS refuses the kill, or a
descendant keeps stdout open after the core exited, expiry settles the
operation as `failed` with `core_error`.

## Messages

| Direction | Frame | Schema | Content |
| --- | --- | --- | --- |
| core to SDK, first | `hello` | [hello](../protocol/schema/hello.schema.json) | `protocol`, `core_version`, `features` |
| SDK to core | `run` | [run](../protocol/schema/run.schema.json) | `run_id`, `provider`, `cwd`, `prompt`, `model`, `effort`, `permissions`, `deadline_seconds`, optional `executable`, opt-in `session`, `resume_session_id` |
| SDK to core | `list_providers` | [list-providers](../protocol/schema/list-providers.schema.json) | `include_usage`, `deadline_seconds`, optional `executables` per provider |
| SDK to core | `cancel` | [cancel](../protocol/schema/cancel.schema.json) | No fields |
| core to SDK | `event` | [event](../protocol/schema/event.schema.json) | `run_id`, `provider`, `sequence`, `kind`, `text`, `activity` |
| core to SDK, last | `finished` | [finished](../protocol/schema/finished.schema.json) | A run `result` and optional `truncated`, or the inventory `providers` |

[`message.schema.json`](../protocol/schema/message.schema.json) accepts any
single frame. [`common.schema.json`](../protocol/schema/common.schema.json)
holds the shared types.

### Run

The SDK assigns the run ID before it starts the core, so it can route
events and cancellation from the first moment. The core echoes the ID in
every event and in the result. `prompt` is text: the SDK reads prompt files
(a regular file, at most 1 MiB plus one byte read, strict UTF-8) and the
core never opens them. `deadline_seconds` is the remaining budget when the
SDK writes the frame; the core counts it from its receipt of the complete
request frame (see [deadlines](#deadlines-and-cancellation)). An SDK rejects a deadline that is not a finite
number above zero with `invalid_request` before it starts the core, because
JSON cannot carry infinity or NaN.

The core validates the remaining values: the working directory must exist,
`model` and `effort` must be plain identifiers, the prompt must be nonempty
UTF-8 within 1 MiB and free of NUL, and the permission profile must be
supported on this host. Each failure is a `finished` result, never a
protocol error.

`session` (opt-in feature `session`) is `ephemeral`, the default, or
`persistent`. An ephemeral run keeps no native session (Claude
`--no-session-persistence`, Codex `--ephemeral`). A persistent run drops
only that flag, so the CLI stores the session and the result's
`native_session_id` names it, also when the run failed or was cancelled
after the ID was observed. Claude persistent runs also send
`--system-prompt-snapshot off`, so each launch's own restrictions apply.
`resume_session_id` continues such a session: it needs `persistent` and a
lowercase canonical UUID, otherwise `invalid_request` before any launch.
Claude gets `--resume <id>`; Codex gets every option of a fresh run, then
`-C <cwd>`, then `resume <id> -`, and each side is checked against its own
help (`codex exec`, `codex exec resume`, whose usage line must name that
subcommand and its `SESSION_ID`). A resumed run is held to its
permission profile exactly like a fresh one. The CLI looks the ID up in
the selected provider's own session store. When it reports at startup that
it found no session with that ID, the run ends `failed` with
`session_not_found`; the same text later in a run, or naming another ID,
is an ordinary failure. A UUID can exist in more than one store, so the
core cannot tell whose ID it is: callers bind each stored ID to the
provider, account and workspace that created it and resume only there.
A request that carries `resume_session_id` must send a string; `null` is
`invalid_request`. A persistent Claude run reports the session ID from its
first record, so a run refused for its tools still returns it.
A provider without passing live evidence for sessions answers a
persistent request with `unsupported_setting` before any launch.

```jsonl
{"type":"hello","protocol":1,"core_version":"0.4.0","features":["session"]}
{"type":"run","run_id":"6f1c2a9e","provider":"claude","cwd":"/work/analysis","prompt":"Read task.md and follow its instructions.","model":"haiku","effort":"low","permissions":"workspace_read","deadline_seconds":118.5}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":1,"kind":"started","text":null,"activity":null}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":2,"kind":"activity","text":null,"activity":"turn_started"}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":3,"kind":"answer_delta","text":"Read","activity":null}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":4,"kind":"answer_snapshot","text":"Ready.","activity":null}
{"type":"finished","result":{"run_id":"6f1c2a9e","provider":"claude","status":"succeeded","text":"Ready.","error":null,"native_session_id":"test-session","actual_model":"test-model","usage":{"output_tokens":2}}}
```

A cancelled run whose core writer queue overflowed:

```jsonl
{"type":"cancel"}
{"type":"finished","result":{"run_id":"6f1c2a9e","provider":"codex","status":"cancelled","text":null,"error":{"code":"cancelled","message":"The run was cancelled."},"native_session_id":null,"actual_model":null,"usage":null},"truncated":true}
```

### Provider inventory

An inventory has no events. `finished.providers` always holds two entries,
`codex` then `claude`, each with its own `error`, `limits` and
`usage_status`. `resets_at` is an RFC 3339 UTC time or null.

```jsonl
{"type":"list_providers","include_usage":true,"deadline_seconds":15,"executables":{"codex":["/opt/tools/codex"]}}
{"type":"finished","providers":[{"provider":"codex","executable":"/opt/tools/codex","version":"codex-cli 0.171.0","compatible":true,"auth_status":"signed_in","plan":"plus","limits":[{"kind":"session","used_percent":0.0,"resets_at":"2026-11-07T02:40:00+00:00","window_minutes":300}],"usage_status":"available","error":null},{"provider":"claude","executable":null,"version":null,"compatible":false,"auth_status":"unknown","plan":null,"limits":[],"usage_status":"unavailable","error":{"code":"cli_missing","message":"Install the requested official provider CLI."}}]}
```

### Executable overrides

`run.executable` and `list_providers.executables` keep the semantics of the
Python `executables` option: an absolute executable path, optionally
followed by fixed launcher arguments, as a list. The core passes the list
directly to the OS, never through a shell, and appends the provider
arguments. On Windows the executable must be a native `.exe`. Without an
override the core runs discovery on its own trusted environment.

## Ordering

- `hello` is the first frame from the core and `finished` is the last.
  Both operations end with exactly one `finished`, after provider cleanup,
  including on timeout, cancellation and startup failure. The core exits
  after writing it.
- `event` frames carry `sequence` numbers that start at 1 and have no gaps
  among the frames the core actually wrote.
- Counts are unsigned 64-bit integers: `sequence`, the `usage` values and
  `window_minutes` range up to 18446744073709551615. A reader rejects a
  larger value, and the schemas carry the same maximum. JSON numbers that
  equal an integer, such as `1.0`, are accepted for these fields.
- If stdin closes before the operation message arrives, the core starts
  nothing and exits without `finished`.

## Public events

The SDK turns frames into the public session contract:

- Each `event` frame becomes one public event of the same kind.
  `finished` becomes the public `finished` event carrying the result, and
  settles the result at once. The SDK reaps the core process separately
  and never makes the caller wait for its exit.
- The SDK renumbers public events so their sequence numbers start at 1 and
  stay contiguous, whatever either side dropped.
- The SDK queue holds 128 pending public events. When it first overflows,
  the SDK drops further live updates. The core's own writer queue holds at
  most 256 frames. When it is full, the core drops further `activity` and
  `answer_delta` frames, keeps the latest `answer_snapshot` and a reserved
  slot for `finished`, and sets `truncated: true` on `finished`. It never
  reports truncation as an event: `stream_truncated` is reserved for the
  SDK, and the event schema rejects it from the core.
- If either side truncated, the SDK emits exactly one `activity` event with
  `stream_truncated` immediately before `finished`. The result stays
  authoritative.

## Deadlines and cancellation

- The SDK starts a monotonic deadline when the public operation is called,
  so startup and the handshake count. It sends as `deadline_seconds` the
  budget left at the write, measured on its own clock. The core starts its
  clock when it has received the complete request frame, not at `hello`.
  Each side counts the time before the write once, on its own clock: time
  the SDK spends before reading `hello` or before writing does not shorten
  the run a second time. Only pipe transit of the request goes uncounted.
- The frame is encoded before the core starts and the budget is stamped
  into a fixed-width slot. The last clock check before the write only
  authorizes it: a deadline that passes before that check means no request
  is written and the operation times out.
- The core checks the deadline before anything else in the request. A
  budget that ran out before the core acts on the frame times out (for an
  inventory, in both entries) before any setting, path or override is
  validated and before any provider process starts.
- A request still not fully written when the deadline passes is aborted:
  the SDK closes stdin, so the core sees a truncated first frame and exits
  without `finished`, and the operation settles `timed_out` at EOF and exit.
- The deadline bounds provider processes and the output that decides
  their result, not the cleanup after them. The core accepts output only
  before the deadline, by the clock, even when it runs late, and a CLI's
  exit counts only when the core observed it within the budget. A
  descendant can hold the output streams open after the exit: the core
  reads them until they end, the deadline passes, or the forced stop
  leaves them open.
- A CLI whose exit the core observes only after the deadline times out.
  After an exit observed in time, a run with a terminal record decoded in
  time keeps that result however the drain ends, even when the drain,
  settling orphans or writing `finished` ends after the deadline. Without
  one it times out at the deadline, or fails with `protocol_error` for a
  stream left open. Such a
  `finished` is within the budget by these rules, so the SDK accepts it
  when it reads it after its own deadline, up to watchdog expiry.
- Required probes (help and account status) fail the same way when their
  output is incomplete. Optional metadata does not fail the operation: the
  version is left out, and Codex usage is reported without limits when the
  plan was read.
- The core enforces the budget on every provider process, including the
  version and account probes. It confirms provider cleanup before it
  writes `finished`.
- A `cancel` frame and stdin EOF both request cancellation. Further
  `cancel` frames, and any frame after `finished`, have no effect. The
  core reads stdin and writes stdout on separate tasks, so cancellation,
  deadlines and cleanup never wait on a stalled stdout reader.
- Stdin EOF also covers a dead SDK host: the core requests termination
  of every provider process it owns at once, and exits once that cleanup
  is confirmed.

## Watchdog

The watchdog is defined by what the SDK can observe: frames it has read
and validated, and the core process exiting. It cannot observe when the
core writes a frame.

- The SDK starts one 30 second watchdog at the first of: the deadline
  passing, the SDK writing `cancel`, the SDK closing the core's stdin (for
  caller cancellation, after a [frame error](#frame-errors) or at stdout
  EOF), or the core exiting.
- Process exit alone never settles the operation. A core can write
  `finished` and exit before the SDK has read the frame, so after the core
  exits the SDK keeps reading stdout until EOF.
- The operation settles at the first of these observations:
  1. The SDK reads and validates `finished` before the watchdog expires.
     That frame is the result.
  2. Stdout reached EOF without a valid `finished` (none arrived, or an
     invalid frame came first and everything after it was discarded), and
     the core has exited. The SDK closes the core's stdin when stdout ends
     and waits for the exit. It then synthesizes the result: `cancelled`
     when the caller cancelled, `timed_out` when the deadline had passed,
     otherwise `failed` with `core_error`.
  3. The watchdog expires. This takes precedence over every other outcome:
     the result is `failed` with `core_error`, the SDK closes the core's
     stdin, stops reading its stdout and closes its stdout read handle.
     With the read end closed, a core still writing gets `EPIPE` (or
     `SIGPIPE`) instead of blocking on a full pipe, so it can finish
     cleanup and exit. This also covers a core that exited while a leaked
     descendant holds stdout open.
- Whenever the SDK stops draining stdout, at EOF or at watchdog expiry, it
  closes its read handle. It never keeps an undrained handle open.
- After an invalid frame the SDK discards the frame and every later byte,
  `finished` included, but keeps draining stdout until EOF. A core blocked
  on a full pipe could otherwise never finish cleanup and exit.
- A settled result is final. A `finished` frame that arrives after the
  watchdog expired is never read as a result.
- Settling ends the caller's wait, not the watchdog. After a `finished`
  frame the SDK closes the core's stdin, which arms the watchdog if nothing
  did before, and the watchdog runs until the core has exited and stdout is
  closed. A core that stays alive past expiry is given up as above, closed
  pipes and, on Windows, the kill, while the settled result stays as it was.
  The same holds after the SDK settled on its own failure.
- After a successful handshake, watchdog expiry on POSIX does not kill the
  core, so the core stays the owner of provider cleanup until it exits on
  its own. (Before `hello` the SDK kills the core on every platform, as
  described under the handshake.) On Windows the SDK kills the core at
  watchdog expiry, and the core's job object ends the provider tree.
- Partial answer text never turns an interrupted run into a success, and
  public sequence numbers stay contiguous.
- For an inventory, a core failure yields the usual two entries, `codex`
  then `claude`, each with `error.code` `core_error`.

## Error codes

| Code | Meaning |
| --- | --- |
| `cli_missing` | No usable provider CLI was found or the override does not exist. |
| `invalid_request` | A request value is invalid: deadline, working directory, prompt, model, effort or session. |
| `unsupported_setting` | CLI without a required option, permission profile, host or setting rejected by the CLI. |
| `permission_denied` | The host denied access, the workspace has project Codex configuration, or the provider exposed or used a tool outside the profile. |
| `auth_required` | The CLI is not signed in. |
| `subscription_required` | The account is not a supported subscription. |
| `auth_check_failed` | The CLI returned an unreadable account status. |
| `quota_exceeded` | The provider reported a usage or rate limit. |
| `provider_error` | The provider reported a failure, or the host could not run or contain the CLI. |
| `protocol_error` | The provider CLI broke its output contract, including record and answer caps. |
| `timeout` | The deadline ended the run. Status `timed_out`. |
| `cancelled` | The caller cancelled. Status `cancelled`. |
| `session_not_found` | Opt-in (`resume_session_id`). The CLI found no session with the requested ID. |
| `core_error` | New in protocol 1. The core is missing, failed the handshake, broke this protocol, or missed the watchdog. The Python package reports it from 0.4; 0.3 never does. |

Error messages are short fixed summaries. They never contain raw provider
records, stderr, prompt text or account identity.

## Conformance suite

Cases live in `protocol/conformance/cases/<area>/<name>.json` and follow
[`conformance-case.schema.json`](../protocol/schema/conformance-case.schema.json).
Every SDK and the core must pass them. Areas:

| Area | Covers |
| --- | --- |
| `argv` | Provider arguments, prompt delivery, environment allowlist, working directory |
| `decode` | Native event decoding, split records, invalid and missing terminal output |
| `errors` | Error classification, request validation, version and sign-in checks |
| `inventory` | `list_providers` results, usage normalization and probe behavior |
| `lifecycle` | Cancellation, deadlines, process cleanup, queue overflow, record and answer caps |
| `discovery` | CLI search order on a simulated host layout, and a run that falls back past unusable and incompatible CLIs without an override |

A second area, `sdk`, lives next to `cases/` and is described under
[SDK cases](#sdk-cases).

A case names an `operation`, an optional `setup`, the `request`, an
optional `control` for how the runner consumes a run, one fake CLI
scenario per provider in `fake`, and the `expect`ed events, result,
observations and released locks. Expectations list only what they check:
an omitted key is unchecked, and an explicit `null` must be null.
`redacted` strings must not appear in any public event, result or
provider entry. Cases use synthetic data only.

`tags` limit a case to some hosts: `posix_only`, `windows_only`,
`macos_only`, `linux_only` and `non_macos`. A runner skips a case whose tags
exclude its host and reports the skip.

`requires` lists the opt-in features a case needs (see
[versioning](#versioning)); the schema requires it for every opt-in
request field (`output_schema`, `session` and `resume_session_id`,
`reports`), and the runners pass those fields to the core as given. Such a
case can expect `result.structured_output` and `report` events with their
`report`. The Rust harness runs every case and checks, on every case, that
the core sends no opt-in value the request did not opt into. An SDK runner
keeps one set of the features it supports, skips exactly the cases whose
`requires` is not a subset, names them, and asserts that its skips equal
that rule's set.

### Fake CLI

`core/crates/fake-cli` is a scripted stand-in for both CLIs. A runner writes
each provider's scenario to a file and passes the fake as an executable
override with the scenario path as its fixed launcher argument, because the
provider environment is allowlisted. For discovery without an override, a
copy of the fake reads the sidecar `<executable>.scenario.json` next to it
instead, and every argument is a provider argument. The fake classifies
each invocation:

| Kind | Arguments | Behavior |
| --- | --- | --- |
| `version` | `--version` | Prints `version`, or never answers for `{"hang": true}`. |
| `help` | `... --help` | Prints that subcommand's file from `protocol/conformance/help`, changed by `help`. |
| `account` | `app-server ...` | Answers the Codex App Server `initialize`, `initialized` and `account/read` handshake, then an optional `account/rateLimits/read` from `usage`. |
| `account` | `... auth status --json` | Prints the Claude status from `account` and exits 1 when `loggedIn` is false. |
| `usage` | `--input-format stream-json` | Answers the Claude `initialize` and `get_usage` control requests from `usage`. |
| `run` | anything else | Runs the `run.steps` script. |

Steps can read and check stdin, emit JSON records (whole, repeated or split
into byte chunks), write raw stdout or stderr, sleep, ignore SIGTERM, close
stdio, hold a file lock, write its PID to a file, start a new session, end its main thread while
another thread runs (Linux), wait for a file, record whether a file descriptor
is open, and spawn a grandchild that shares the output pipes. An `account` section can run `before` steps ahead of its
answer, for example to start such a helper during a probe.
`expect_argv` checks the received arguments; in `equals`, `{cwd}` stands
for the fake's working directory and `{cwd_json}` for it as a JSON string. `run.record_file_arg` names
an option whose next argument is a file; the fake records that path and
the file's text at launch, and a case's `observed.<provider>.recorded_file`
compares the text as JSON (`json`) and checks that the path is gone once
the run has finished (`absent_after`). The fake
appends what it observed (arguments, working directory, parent PID and
parent executable, stdin, probe progress and failed assertions) to its
observations file. `ppid` and `parent_exe` come from the operating system on
macOS, Linux and Windows (`null` when it cannot say), so a test can prove
which process started the fake. It records
only the environment variables the scenario lists in `record_env` (a
value that is not Unicode as `{"hex": ...}` with its exact bytes), and a
case may only assert variables it declared there. A failed assertion fails
the case. The schema is
[`fake-cli-scenario.schema.json`](../protocol/schema/fake-cli-scenario.schema.json).

The fake bounds its work so a mistaken scenario fails instead of
exhausting memory: scenarios up to 4 MiB, stdin records up to 2 MiB,
control messages up to 1 MiB, one generated string or raw write up to
16 MiB, 64 MiB of expanded text per emitted record and 100,000 repeated
records per step. It checks a size before allocating. A step over a limit
is a failed assertion. Paths a scenario names (`touch`, `wait_for_file`,
`hold_lock`, `write_pid`, `observe`) must be relative and stay inside the
scenario's directory, also after resolving symbolic links and junctions;
anything else fails the step.

### Fake core

The second binary in `core/crates/fake-cli`, `fake-core`, stands in for
`agent-subprocess-core`, so an SDK's side of protocol 1 can be tested
without a real core or a provider: the handshake, the frame codec, the
watchdog, settling and cancellation. It is a test tool and is not part of
any release asset. An SDK starts the core by path alone, so a runner copies
`fake-core` next to its scenario and names the scenario in the sidecar
`<executable>.scenario.json`; `fake-core <scenario.json>` works for direct
use. The schema is
[`fake-core-scenario.schema.json`](../protocol/schema/fake-core-scenario.schema.json).

The fake runs `steps` in order and then exits with code 0. It shares the
fake CLI's `emit`, `stdout`, `stderr`, `sleep_ms`, `touch`, `wait_for_file`
and `exit` steps (a delayed `hello` is `sleep_ms` before `emit`) and adds:

| Step | Effect |
| --- | --- |
| `stdout_hex` | Raw bytes from hex digits, for invalid UTF-8. A line without LF is a `stdout` step; a line longer than one step's 16 MiB limit is several `stdout` steps. |
| `flood` | Whole copies of one frame until a byte count (at most 1 GiB) is out; blocks while nobody drains stdout, then records `flood_done` (or `flood_stopped` when the reader went away). |
| `read_stdin` | With `bytes` (`"stdin": "on_demand"` only): lets the reader take exactly that many bytes, waits until they are logged, fails when stdin ends first, and records `prefix_read` with the bytes still pending in the pipe. With `lines` (same condition, at least 1): reads one byte at a time until that many line feeds were read, so it ends right after the last one, and fails when stdin ends first. Without either: reads to EOF. |
| `check_frame` | Validates the first complete line read (kept only in a scenario with this step, at most 8 MiB) against the message schema and records `frame_checked` (`valid`, `errors`). The registry and validator options come from `fake_cli::schemas`, which the Rust schema tests use too, over the schema files built into the binary. Fails when no complete line was read. |
| `close_stdout` | Closes stdout while the process keeps running. Closing twice is harmless, and the descriptor stays occupied so later files cannot receive output. |
| `spawn` | Starts a child that inherits stdout and stderr and keeps them open until the `release` file exists or `hold_ms` has passed, and creates the `ready` file once it holds them, so stdout stays open after the fake exits. With `acknowledge` it writes one line to that stdout after it saw the release file, never after a timeout. With `done` it then closes stdout and stderr and creates the `done` file, so a fixture knows the pipes are free without watching the process. |

Control numbers (counts, durations, exit codes, `$repeat` counts) are read
as integers whatever their spelling (`5.0` is 5). A value that is present
but not a fitting non-negative integer, an exit code outside 32 bits, or a
whole number at or above 2^53 (a float cannot hold it exactly) fails the
step; it never behaves like an omitted field. Numbers inside emitted
payloads are copied as parsed, so `1e2` stays valid there. The scenario is
parsed as ordinary JSON, so a literal such as `5.0000000000000001` reads as 5;
that is acceptable for a test fixture.

The reader thread starts at the first step that writes stdout or reads stdin
(`"stdin": "continuous"`, the default, takes every byte as it arrives;
`"on_demand"` takes only what `read_stdin` steps allow, so a scenario
without them never reads). It reads without a buffer, so bytes beyond an
allowed prefix stay in the pipe, and it reads only when stdin has data or has
ended, so shutdown never waits on an open pipe: the fake stops the reader
after the read in progress is logged. On Windows a console, a socket or
another device besides the null device gives no such signal (a console read
waits for Enter), so the reader records `stdin_unsupported` and stops before
its first read: an output-only run goes on, and a `read_stdin` step fails at
once. A pipe that cannot be peeked fails the run. Every inbound chunk is a
`read` record with its bytes in `hex`.

No fake can catch every early write. Three records make one visible (a fourth, `write_failed`, is below):

- `checkpoint` is a diagnostic snapshot taken before the reader starts: its
  `pending` is the number of bytes already in the stdin pipe (`null` when
  stdin is not a pipe, for example the null device, so output-only scenarios
  need no pipe). Above 0 means the SDK wrote before it saw any output. It
  cannot see bytes sent after the snapshot.
- `first_output` is writer-side evidence: it is recorded after the first
  step whose output was flushed to the pipe successfully and nonempty
  (`bytes` says how much; a raw step can end mid-frame, so no complete frame
  is claimed), with the `pending` count at that moment. An empty write, or
  one whose reader is gone, records nothing. With `"stdin": "on_demand"` and
  no read step running, it holds every byte the SDK sent so far, so a write
  between the checkpoint and `hello` shows here. The SDK may already have
  read the output and replied by then, so a positive count is a lead to
  weigh against the `read` records, not proof alone. An SDK runner must
  record its own first stdin write against receipt of the complete `hello`.
- `write_failed` records the first stdout step whose pipe refused the
  output, with the `error_kind` (`BrokenPipe` once the SDK closed its read
  end), so a late reply nobody reads is visible.
- `seq` numbers the records in the order they were appended to the file; it
  says nothing about when bytes crossed the pipe. Each stdout-writing step
  records a `write` first, so a `read` with a lower `seq` than the first
  `write` is early input too.

Not detectable: with a running reader, bytes that arrive after the `write`
record and before the frame is flushed look like a reply to the frame's
first bytes.

Other records: `eof`, `stdin_unsupported`, `closed_stdout`, `spawned` (`child_pid`),
`flood_done`, `flood_stopped`, `assertion_failed`, and `exit` (with `code`
and `unread`, the bytes still in the pipe). Everything the reader took is
logged before `exit`, so `read` bytes plus `unread` account for everything
sent. A failure to write observations or to read stdin fails the run with
exit code 99 and a message on stderr. Scenario paths must stay inside the
scenario directory after symbolic links and junctions are resolved. That
check guards against fixture mistakes in the test-owned temporary directory
the fake runs in; it is not a defence against someone racing the file
system, and it does not re-check a path between validation and use.

### Runners

- Each case runs in a fresh temporary directory that only the current user
  can open. Scenarios and observations live there and are removed after
  the case.
- A provider without a scenario gets an override that points to a missing
  absolute path, so no case can reach an installed CLI.
- `setup.path_executables` runs a provider without an override. Each entry
  becomes a directory on `PATH`, in order, holding an unusable file or a
  copy of the fake with a sidecar scenario. `expect.observed_path` checks
  what each entry saw. Inventory cases override every executable and
  cannot use this setup.
- Every process case confines discovery to its directory: `PATH`, home,
  install and package manager roots point into it, and the fixed system
  and application directories are replaced. A guard fails the case if
  discovery yields any candidate outside it, and never launches one.
- Before the first case that leaves a provider to discovery, an SDK runner
  proves the confinement once: the core named by
  `AGENT_SUBPROCESS_CORE_PATH` has the SHA-256 that the build identity
  manifest (`AGENT_SUBPROCESS_FIXTURES_MANIFEST`) records for a debug build,
  and the debug core's discovery probe (`--test-discover <provider>`, only
  in builds with debug assertions) keeps an inert candidate on a `PATH`
  entry inside the case and reports one outside it as dropped. Otherwise
  those cases fail without launching; in local runs without a manifest
  they are skipped and reported as fixture skips.
- `released_locks` name files a fake process locked. The runner checks
  them once, when it receives the terminal result (for a case that leaves
  the run scope early, when the scope exit settles it), with no grace
  period. This proves that the leader and its descendants are gone before
  the result settles.
- Discovery cases describe files, environment and platform. They run
  through a test hook into discovery rather than the wire protocol. The
  Python runner patches the platform the way
  `sdks/python/tests/test_discovery.py` does.
- A release core honors no test hook, so a harness that runs a hook-free
  core applies one eligibility rule: a wire case (`run` or
  `list_providers`) is eligible when it has no `setup.path_executables`
  and its `setup.host_env` sets no `AGENT_SUBPROCESS_CORE_TEST_` variable.
  A core is hook-free when `AGENT_SUBPROCESS_RELEASE_CORE` names it or when
  cargo built it without debug assertions (`cargo test --release`); both
  entry points skip the same set. Every provider of an eligible case gets
  an explicit absolute override, the fake or a missing path, and explicit
  overrides bypass discovery. `PATH` and every environment-based discovery
  root point to an empty directory of the case, and a case's `host_env` may
  not set them. The fixed system directories (such as `/usr/local/bin` and
  `/Applications`) are not environment-based and stay reachable in a
  release binary, which is why no eligible case relies on discovery. The
  other wire cases need the debug core and are skipped and listed; the Rust
  harness asserts that the skipped set equals the rule's set. Discovery
  cases call discovery in process with a simulated host and start no core,
  so the Rust harness runs them in every build. A runner that cannot drive
  that hook skips them and says why.
- The Python runner is `sdks/python/tests/test_conformance.py`.
  `sdks/python/tests/_binaries.py fixtures --github-env` builds the debug
  core, the fake CLI and fake-core, writes their manifest and exports
  `AGENT_SUBPROCESS_CORE_PATH`, `AGENT_SUBPROCESS_FAKE_CLI`,
  `AGENT_SUBPROCESS_FAKE_CORE` and `AGENT_SUBPROCESS_FIXTURES_MANIFEST`.
  With `AGENT_SUBPROCESS_REQUIRE_CASES=1` (CI) every fixture must come from
  its variable; locally a missing fixture without cargo skips the cases
  that need it and the run reports them as fixture skips. At the end the
  runner requires the passed cases to equal exactly the cases without an
  exclusion reason (host, release, feature, scope or fixture skip); the
  release smoke compares its reason-coded unpassed cases with the Rust
  record through `scripts/package.py`. The features a runner supports come
  from `sdks/<sdk>/supported-features.json`.

`cargo test` in `core/` validates every schema against JSON Schema 2020-12,
every case file against its case schema (`cases/` and `sdk/`) and every
frame in the `jsonl` samples on this page against the message schema. It
also asserts that no `sdk` case is read as a wire case.

### SDK cases

`protocol/conformance/sdk/<area>/<name>.json` follow
[`sdk-case.schema.json`](../protocol/schema/sdk-case.schema.json). They test
an SDK's side of protocol 1 against [fake core](#fake-core), so no real
core and no provider takes part. They sit outside `cases/`, which the wire
harnesses and the Python runner read, and none of those loads them. The
areas are `handshake` (the `hello` frame and the order of writes), `frames`
(frame errors and ordering after `hello`), `settle` (EOF, exit, watchdog
and cancellation) and `public` (what the public events show).

A runner validates every case it discovers against the schema before it
routes the case by `scope`, with the validator the Rust schema tests use
(`fake-core --check-sdk-cases`), and fails a case the schema rejects. It
then fails a valid case with a member, value or variant it cannot execute,
so no obligation passes unchecked.

A case names the `operation`, its `request` and the `core` the SDK starts:
a fake-core `scenario`, a path with nothing behind it (`missing`), or a
file that cannot be executed (`not_executable`). `fake` adds one fake CLI
scenario per provider as that provider's override, `control` says what the
runner does besides starting the operation, and `expect` lists what is
checked. A runner puts the SDK's own run ID where a scenario says
`{run_id}`, so the scenario can echo it. Scenarios start with `stdin:
on_demand`, `hello` and `read_stdin` for one byte, which waits until the SDK
wrote its request, so a frame the core sends is usually a reply to it.
`handshake/reply_right_after_hello` omits the barrier on purpose, and
the handshake failure cases never reach it. A `transport` run request can
list `opt_in` request fields, which the runner passes through a test hook
of the SDK's transport layer; a name that is no opt-in field stands for a
feature of that name, so the `hello.features` gate is tested with a
synthetic feature before any public field opts in.

`scope` says what a runner needs. A `transport` case needs only the SDK's
core process layer and is judged by the settled `result` and what fake-core
saw. A `public` case needs the public queue and models and also judges the
`events`; the runner checks that their sequence numbers run from 1 without
gaps. Each runner asserts that it ran every case of its scope.

Checks beyond the result and the events. They are obligations of the
runner, observed at the SDK's own transport layer, not guessed from what
fake-core read:

- `core.stdin` is `untouched` when the SDK wrote no byte, so no operation
  frame, and `request_prefix` when everything the core read, to EOF, is a
  nonempty strict prefix of the operation frame with no `cancel` frame.
  `core.stdin_closed` and `core.flood` (a `flood` step finished, so the SDK
  kept draining) read the fake-core records `eof` and `flood_done`.
- `sdk_first_write` is the runner's own record of the SDK's write
  attempts, counted where the SDK calls write: `after_hello` (the first
  attempt came after the complete `hello` had been received) or `none` (no
  attempt at all). The fake core's `checkpoint` and `first_output` stay
  diagnostics.
- `core.reaped_by_sdk` means the runner observed the SDK terminate a live
  core and reap it before the runner released the scenario. Every such
  scenario ends in (or waits at) a `wait_for_file` barrier on a release file
  the runner creates only after the operation settled (`touch_after_result`,
  or `touch_on_sdk_write.first` where the case needs an earlier release). The
  fake's own exit, a failed read, or the barrier timing out does not count as
  proof. The barrier timeout (20 s) is longer than the runner's own bound for
  such a case (10 s at most), so a core that outlives the bound fails the
  case instead of passing by expiry. Every spawned handshake failure checks
  it.
- `settle` names how the operation settled: `armed_by` (what armed the
  watchdog: `deadline`, `cancel`, `stdin_close` or `core_exit`, and before
  `hello` `terminate`, the first cause that made the SDK kill the core; the
  runner matches the arm to that cause's own trace record, not to the kill,
  which can follow much later during a pending launch), `at` (what
  settled it: `finished`, `expiry`, or `eof_and_exit`), `core_alive` (the
  core still ran when the result returned), `stdout_closed` (the SDK had
  closed its read handle when the watchdog expired) and `once` (it settled
  exactly once). `within_watchdog` means the result arrived no later than the
  watchdog period (`watchdog_seconds` or 30 s, plus the runner's scheduling
  slack) after the event that armed it, measured from the observed stdin
  abort for a partly written request, so a settlement that depends on a
  drained stdin cannot hang until the test timeout. The runner checks the
  order trigger, arm, expiry, settlement: the arm is at its trigger's
  instant (for the deadline, the deadline itself, even when its timer ran
  late), and the expiry exactly one watchdog period after the arm. `late_reply: refused` follows a `wait_for_file` that precedes a
  late `finished`. On POSIX fake-core's `write_failed` record must show
  `BrokenPipe` for that emit; on Windows the runner must have seen the SDK
  terminate the core before the release. Either way the operation does not
  settle a second time. A runner
  holds the processes at the barriers a scenario sets and fails a case whose
  SDK settled at another point.
- `transport_events` lists the event kinds the transport layer handed to
  its sink, finished included. A frame after `finished` never shows.
- `truncation` says how many live events the public stream kept before the
  one `stream_truncated` that immediately precedes `finished`. Exactly one
  such marker over the whole stream is part of the check itself.
- `sdk_frame` makes the runner check the complete operation frame the SDK
  wrote. The scenario reads that line and runs `check_frame`, so every SDK
  is judged by the validator of the Rust schema tests; the runner requires a valid
  verdict, requires the line fake-core received to equal the bytes the SDK
  attempted to write, and checks that each listed field is present with the
  given value.
- `result.text_repeat` compares a succeeded result's text too large to write
  out.
- `provider_launched: false` needs a `fake` scenario and means no fake CLI
  recorded an invocation. Every handshake failure case checks it and
  `core.stdin: untouched`.

`control.cancel` cancels at the start or once the core created a file,
`touch_after_result` creates a file once the operation settled so the core
can act after the result, `touch_on_sdk_write.first` creates a file when
the runner sees the SDK's first write attempt (the early-write case tests
that attempt itself), `touch_on_sdk_abort` creates a file when the runner
sees the SDK abort stdin, after the cancel's readiness file appeared, so a
scenario resumes reading only after the abort, `watchdog_seconds` shortens the 30 second watchdog, and
`consume` is the one of the other cases. `hold_frame_until_exit` makes the
runner keep draining the core's stdout and deliver `hello` and live events
as usual, and hold only the complete terminal `finished` frame at the
validation boundary. Once it holds the frame it creates the `held` file,
which the scenario waits for before it exits, then waits until the SDK has
observed the process exit, releases the frame and asserts that order (held,
exit seen, frame validated, settled), so a frame is always buffered before
the exit is known. A core that
must exit on a `cancel` frame reads through the request and cancel line
feeds with `read_stdin {lines: 2}` and then ends, so it releases only after
the frame reached its own stdin, whatever the SDK does with stdin
afterwards.

The cases cover: `hello` missing, delayed past a cancel, of the wrong type,
without or with an ill-typed `core_version`, for another protocol, not UTF-8,
not an object, unterminated, with an invalid byte inside an otherwise
valid field (so replacement decoding would accept it), at exactly 32 MiB including the line feed
(accepted) and one byte over (rejected), and after another frame; a reply
sent right after `hello` and a `hello` released only by an early SDK write; a
missing and a non-executable core; frames with the wrong `run_id` or
`provider`, a gap in `sequence`, `stream_truncated` activity from the core,
an event after `finished`, a `finished` of the wrong shape for the
operation, reversed or missing inventory entries, invalid frames, a
`finished` frame buffered before the exit, a valid inventory with
distinct values, and an invalid frame followed by a flood; stdout EOF with a live core, an exit with stdout held by a child,
`finished` followed by a hung exit, a `finished` after the watchdog, an
exit without `finished` with no cancel, after a cancel and after the
deadline (also with partial answer text), a cancel while the request is
only partly written to a core that does not read, and a core `truncated`
flag merged with the SDK's queue overflow, and the overflow alone, each
giving 128 live events and one `stream_truncated`.
