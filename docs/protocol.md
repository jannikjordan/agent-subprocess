# Core protocol

Status: version 1, specified. The Rust core and the SDKs that speak it
arrive in later phases of the [architecture plan](architecture.md). The
Python package 0.3 runs the same session logic in process and is the
reference behavior for the [conformance suite](#conformance-suite).

The JSON Schemas in [`protocol/schema`](../protocol/schema) are the
normative message definitions. This page explains how the messages fit
together. Where the two disagree, fix whichever is wrong in the same change.

## Overview

An SDK starts one core process per operation, by absolute path, with no
arguments. An operation is one run or one provider inventory. The SDK and
the core exchange JSON lines over the core's stdin and stdout:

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

- The SDK treats an oversized frame, an unterminated final line, invalid
  UTF-8, invalid JSON, or a frame that does not match its schema as a
  `core_error`, then cleans up as for a core that exits without `finished`.
- The core treats a bad operation message as an invalid request. If the
  frame parses and names a `run_id` and `provider` (for `run`), or is a
  `list_providers` frame, the core answers with a failed `finished` that
  carries `invalid_request`. Otherwise it exits with status 2 and writes
  nothing more, which the SDK reports as `core_error`. After the operation
  message, the core treats any oversized, malformed or unknown frame as a
  `cancel`.

## Versioning

- `hello.protocol` carries the protocol major version. This page and the
  schemas describe version 1. The schema IDs end in `/v1/`.
- Within a major version, changes only add optional fields. Readers ignore
  fields they do not know. Removing or retyping a field, or changing a
  rule on this page, needs a new major version.
- The core, the protocol and every SDK release together under one version
  number, and each SDK pins the exact core version it bundles. A new error
  code or activity name is therefore a minor contract change: it is listed
  in the changelog, and an SDK only ever meets the values of its pinned core.
- `hello.core_version` is the core's release version. `hello.cli_versions`
  is the exact `--version` output the core accepts for each provider CLI.

## Handshake

The SDK sends nothing until it has read and checked `hello`. The handshake
counts against the caller's deadline. The SDK fails with `core_error` when:

- the core does not write `hello` within the remaining budget,
- the first frame is malformed, oversized or not `hello`,
- `protocol` is not the major version the SDK implements.

No provider process starts before the operation message, so in each of
these cases the SDK kills the core on every platform. Conformance cases
assert that no fake CLI was launched.

## Messages

| Direction | Frame | Schema | Content |
| --- | --- | --- | --- |
| core to SDK, first | `hello` | [hello](../protocol/schema/hello.schema.json) | `protocol`, `core_version`, `cli_versions` |
| SDK to core | `run` | [run](../protocol/schema/run.schema.json) | `run_id`, `provider`, `cwd`, `prompt`, `model`, `effort`, `permissions`, `deadline_seconds`, optional `executable` |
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
SDK writes the frame. An SDK rejects a deadline that is not a finite
number above zero with `invalid_request` before it starts the core, because
JSON cannot carry infinity or NaN.

The core validates the remaining values: the working directory must exist,
`model` and `effort` must be plain identifiers, the prompt must be nonempty
UTF-8 within 1 MiB and free of NUL, and the permission profile must be
supported on this host. Each failure is a `finished` result, never a
protocol error.

```jsonl
{"type":"hello","protocol":1,"core_version":"0.4.0","cli_versions":{"codex":"codex-cli 0.171.0","claude":"2.1.330 (Claude Code)"}}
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
  reports truncation as an event.
- If either side truncated, the SDK emits exactly one `activity` event with
  `stream_truncated` immediately before `finished`. The result stays
  authoritative.

## Deadlines and cancellation

- The SDK starts a monotonic deadline when the public operation is called
  and sends the remaining budget, so startup and the handshake count.
- The core enforces the budget on every provider process, including the
  version and account probes. It confirms provider cleanup before it
  writes `finished`.
- A `cancel` frame and stdin EOF both request cancellation. Further
  `cancel` frames, and any frame after `finished`, have no effect. The
  core reads stdin and writes stdout on separate tasks, so cancellation,
  deadlines and cleanup never wait on a stalled stdout reader.
- Stdin EOF also covers a dead SDK host: the core stops every provider
  process it owns and exits.

## Watchdog

A core that has not written `finished` 30 seconds after the deadline or
after the SDK requested cancellation is a core defect.

- Watchdog expiry takes precedence over every other outcome. The SDK
  reports one `failed` result with `core_error` and closes the core's
  stdin. The synthetic result is final: a later `finished` frame is
  discarded.
- On POSIX the SDK never kills a live core, so the core stays the owner of
  provider cleanup until it exits on its own. On Windows the SDK kills the
  core, and the core's job object ends the provider tree.
- If the core exits, or its stdout fails, without a valid `finished` before
  the watchdog expires, the SDK synthesizes the result: `cancelled` when
  the caller cancelled, `timed_out` when the deadline forced the stop,
  otherwise `failed` with `core_error`. Partial answer text never turns an
  interrupted run into a success.
- For an inventory, a core failure yields the usual two entries, `codex`
  then `claude`, each with `error.code` `core_error`.

## Error codes

| Code | Meaning |
| --- | --- |
| `cli_missing` | No usable provider CLI was found or the override does not exist. |
| `invalid_request` | A request value is invalid: deadline, working directory, prompt, model or effort. |
| `unsupported_setting` | Unsupported CLI version, permission profile, host or setting rejected by the CLI. |
| `permission_denied` | The host denied access, the workspace has project Codex configuration, or the provider exposed or used a tool outside the profile. |
| `auth_required` | The CLI is not signed in. |
| `subscription_required` | The account is not a supported subscription. |
| `auth_check_failed` | The CLI returned an unreadable account status. |
| `quota_exceeded` | The provider reported a usage or rate limit. |
| `provider_error` | The provider reported a failure, or the host could not run or contain the CLI. |
| `protocol_error` | The provider CLI broke its output contract, including record and answer caps. |
| `timeout` | The deadline ended the run. Status `timed_out`. |
| `cancelled` | The caller cancelled. Status `cancelled`. |
| `core_error` | New in protocol 1. The core is missing, failed the handshake, broke this protocol, or missed the watchdog. The Python package 0.3 never reports it. |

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
| `discovery` | CLI search order on a simulated host layout |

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

### Fake CLI

`core/crates/fake-cli` is a scripted stand-in for both CLIs. A runner writes
each provider's scenario to a file and passes the fake as an executable
override with the scenario path as its fixed launcher argument, because the
provider environment is allowlisted. The fake classifies each invocation:

| Kind | Arguments | Behavior |
| --- | --- | --- |
| `version` | `--version` | Prints `version`. |
| `account` | `app-server ...` | Answers the Codex App Server `initialize`, `initialized` and `account/read` handshake, then an optional `account/rateLimits/read` from `usage`. |
| `account` | `... auth status --json` | Prints the Claude status from `account` and exits 1 when `loggedIn` is false. |
| `usage` | `--input-format stream-json` | Answers the Claude `initialize` and `get_usage` control requests from `usage`. |
| `run` | anything else | Runs the `run.steps` script. |

Steps can read and check stdin, emit JSON records (whole, repeated or split
into byte chunks), write raw stdout or stderr, sleep, ignore SIGTERM, close
stdio, hold a file lock, wait for a file and spawn a grandchild that shares
the output pipes. `expect_argv` checks the received arguments. The fake
appends what it observed (arguments, working directory, environment, parent
PID, stdin, probe progress and failed assertions) to its observations file.
A failed assertion fails the case. The schema is
[`fake-cli-scenario.schema.json`](../protocol/schema/fake-cli-scenario.schema.json).

### Runners

- A provider without a scenario gets an override that points to a missing
  absolute path, so no case can reach an installed CLI.
- `released_locks` name files a fake process locked. The runner checks
  that no process holds them after the operation, which proves cleanup of
  descendants.
- Discovery cases describe files, environment and platform. They run
  through a test hook into discovery rather than the wire protocol. The
  Python runner patches the platform the way `tests/test_discovery.py`
  does.
- The Python runner is `tests/test_conformance.py`. It builds the fake with
  cargo, or uses the binary named by `AGENT_SUBPROCESS_FAKE_CLI`, and skips
  the process cases when neither is available.

`cargo test` in `core/` validates every schema against JSON Schema 2020-12,
every case file against the case schema and every frame in the `jsonl`
samples on this page against the message schema.

Handshake, frame cap, writer overflow and watchdog cases need the core and
arrive with it in phase 2.
