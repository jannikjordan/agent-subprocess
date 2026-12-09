# SDK runner contract

Status: partial. This page is the shared contract of the SDK runners
(Python, C#, Node.js) for the [conformance suite](protocol.md#conformance-suite).
It starts with the parts the interactive session needs: the feature
vocabulary (S6), the runner constants (S7), the codec vector format (S8)
and the interactive amendments. The remaining sections of the runner
contract (fixtures, routing, confinement, outcome accounting, lifecycle
rows, CI triggers, sizes, API differences, prompt files) move here in a
later change; until then `docs/protocol.md` "Runners" and
"SDK cases" are the source. Where this page and `docs/protocol.md`
disagree, the protocol page wins and this page is fixed.

## S6 Feature vocabulary

- `requires` values are exactly the wire features a core lists in
  `hello.features`: `output_schema`, `session`, `reports` and
  `interactive`, plus the test-only `x_test_interactive` (below). Provider
  inventory flags are a separate vocabulary and never `requires` values.
- A runner keeps one supported set, read from
  `sdks/<sdk>/supported-features.json`; at each merge point it is the set of
  features whose public API that SDK has merged. A case whose `requires` is
  not a subset is `FEATURE_SKIPPED` and named.
- Test-only features start with `x_test_`. They are never in a
  `supported-features.json`, never compared with a production core's
  `hello.features`, and a runner admits such a case only through an
  internal test seam and counts it in its own `SEAM_CASES`. Until its
  seam exists a runner reports such a case as `FEATURE_SKIPPED`.
- [`protocol/conformance/core-features.json`](../protocol/conformance/core-features.json)
  lists the features each core build (`release`, `debug`) must advertise.
  Runners check the core under test against it and skip by it, never by
  the core's own `hello.features`, so a core that stops listing a shipped
  feature fails instead of skipping that feature's cases.
- A missing feature defers only the obligations it gates: the runner
  still checks every other member of the case and refuses one it cannot
  exercise.

## S7 Runner constants

[`protocol/conformance/runner.json`](../protocol/conformance/runner.json),
schema [`runner.schema.json`](../protocol/schema/runner.schema.json), holds
the values every runner reads instead of copying: `slack_seconds`,
`epsilon_seconds`, `reap_bound_seconds`, `close_bound_seconds`,
`run_deadline_seconds`, `inventory_deadline_seconds`, `discovery_roots`,
`trace_names` and `rust_only_operations` (the operations SDK runners and
the package smoke exclude as host-excluded), and for interactive sessions
`close_grace_seconds`, `control_reserve_bytes` and `session_queue_frames`.
Runners read these values and keep no copies; a harness-local budget
against hangs is not one of them. Barrier timeouts stay case-local. A flaky timing case gets two focused attempts, never a wider
tolerance for one runner.

## S8 Codec vectors

`protocol/conformance/codec/*.json` follow
[`codec-vectors.schema.json`](../protocol/schema/codec-vectors.schema.json).
Each vector is `inbound` (the SDK decodes core output from the file's
`context.start`: `before_hello`, an unopened decoder whose first frame
is the handshake, or `after_open`, the default, after a valid `hello`
and the operation frame) or `outbound` (the SDK encodes the same values into exactly the
given bytes, or rejects them). Input is raw frame text in `input`, bytes
in `input_base64`, or `generate` (`prefix`, `repeat` times `count`,
`suffix`) for large frames, so no runner's JSON parser rounds a number
before the codec sees it. `frames` holds an ordered list of such inputs
for a stateful vector. `expect` is `{"accept": bool, "code"?,
"fields"?}`: `core_error` for a rejected inbound frame, `invalid_request`
for a rejected outbound one, and every field value a decimal or plain
string compared as text after the SDK's exact conversion. The file's
`context` names the run or session identity the SDK expects. A stateful
list feeds a frame after `finished` to the decoder, which must reject it;
that tests the codec only, since a transport stops reading after
`finished`.

Outbound encoding: compact JSON, members in the order of the outbound
vectors, strings escaped as Python `json.dumps(..., ensure_ascii=False)`
(`\"`, `\\`, `\b`, `\f`, `\n`, `\r`, `\t`, other U+0000 to U+001F as
lower-case `\u00xx`, everything else raw UTF-8); a lone surrogate is
`invalid_request`; frame plus line feed at most 8 MiB.

## Interactive sessions

These amendments make the [interactive session](protocol.md#interactive-sessions)
part of the runner contract. Python carries them from its interactive
bundle (I5), C# from D5i, Node.js from N5i.

### S6 additions

- `interactive` gates every interactive case. `x_test_interactive` is the
  seam feature of the session loop: a debug core advertises it, so
  provider-neutral session cases run against a scripted adapter instead of
  a provider CLI.
- The Rust harness runs every case whose `requires` its build ships
  (`core-features.json`) and reports the others as skipped by feature.

### S8 additions

`protocol/conformance/codec/session.json` holds the session vectors:
every `session_event` kind and the session `finished` (accepted with exact
field expectations), `truncated` on capped frames, counts at the u64
bounds in `usage` and notices, unknown enumeration values from the core
(rejected: a core pinned to the SDK never sends them), the SDK-only values
(`consumer_stalled`, a `stream_truncated` notice) when a core sends them
(rejected), the `turn_id` rules, and the outbound encoding of
`open_session` and each command (member order and bytes, open identifiers
passed through unchanged).

### S9 session rows

Each SDK proves these with an open session on the scripted adapter or a
fake provider tree, taking the same four observations in every row:

- (a) the public result, read through the API, and when it settled,
  measured from the triggering step;
- (b) the core's exit, observed apart from stdout EOF, within
  `close_bound_seconds` of the trigger;
- (c) the provider tree's end: every lock the case lists is released and
  no recorded provider process is alive at (b);
- (d) the transport: stdin closed by the SDK where the row says so, and
  stdout drained to EOF or abandoned at watchdog expiry, never killed
  on POSIX.

Timings use `slack_seconds` and `epsilon_seconds` from S7.

| Situation | Observable outcome |
| --- | --- |
| Host death with an open approval | Stdin EOF reaches the core, which denies the request (`approval_resolved` with `draining` where the provider can still be written to), ends the tree and exits within `close_bound_seconds`. |
| `close` during a turn | One accepted `command_result`, the turn ends `interrupted`, `finished` with `closed` is last, no provider left. |
| Cancellation before the session is ready | The session settles `cancelled` before any `send`; no provider left. |
| Stalled consumer with only non-droppable frames queued | The SDK stops reading the core; an awaited command still gets its result from the reserve, or fails with `consumer_stalled` once the reserve is full; `close()` returns and `finished` arrives. |
| Provider exit while draining | No deny is sent to a provider that is gone; `finished` is last and the result names the failure. |

### S12 additions

The session surface maps one to one; deviations are allowed only in the
cancellation idiom, as for runs:

| Operation | Python | C# | Node.js |
| --- | --- | --- | --- |
| Open | `await client.open_session(request)` | `await client.OpenSessionAsync(request, ct)` | `await client.openSession(request)` |
| Events | `async for event in session.events()` | `await foreach (var e in session.Events(ct))` | `for await (const e of session.events())` |
| Send, reply | `await session.send(text)`, `await session.reply(...)` | `SendAsync`, `ReplyAsync` | `send`, `reply` |
| Interrupt, mode, title | `interrupt`, `set_approval_mode`, `set_title` | `InterruptAsync`, `SetApprovalModeAsync`, `SetTitleAsync` | `interrupt`, `setApprovalMode`, `setTitle` |
| Close | `await session.close()`, `async with` | `CloseAsync`, `await using` | `close`, `await using` |
| Cancel | task cancellation | `CancellationToken` | `AbortSignal` |

The C# and Node.js names are planned (D5i, N5i); each SDK's parity map
confirms them when its interactive surface lands.

### S14 interactive case format

Session cases live in `protocol/conformance/cases/session/` (operation
`session`) and raw wire cases in `protocol/conformance/cases/frames/`
(operation `frames`), defined by
[`session-case.schema.json`](../protocol/schema/session-case.schema.json).

- `request` is the public `SessionRequest` without `cwd` and
  `permissions`: the runner opens the session in the case's workspace with
  `user_cli`, and `workspace_trusted` defaults to true.
- `fake` gives each provider a fake CLI scenario, as in run cases. Seam
  cases (`requires: ["x_test_interactive"]`) give an `adapter` instead: its
  `start` actions run when the provider starts, then one entry of `turns`
  per accepted `send` (a turn without an entry completes at once).
  Approvals follow the wire's per-kind rules (the `approval` definition of
  `session-event.schema.json`).
  Actions: `report` (the mode and workspace the provider reports; omitted
  members equal the request), `event`, `updates` (droppable frames as fast
  as the core takes them), `snapshots` (`count` non-droppable
  `answer_snapshot` events of `text_bytes` each), `approval` (named by `as`), `await_reply`,
  `withdraw`, `finish`, `await_interrupt` (`await_interrupt_request`
  then `ack_interrupt`, which a case can separate), `await_core` (a seam
  barrier: the core queued the turn's `turn_finished` or a command's
  `command_result`, or discarded a frame of a full event lane),
  `stop_reading`, `exit`,
  `sleep_ms`, `touch` and `wait_for_file`.
- `script` lists the runner's steps, in order, through the public API:
  the commands `send`, `interrupt`, `set_mode`, `set_title`, `close` and
  `reply` (each named by `as`; `wait: false` sends without awaiting the
  result, `await_command` awaits it later), `await_event` (reads events
  until one matches and may `capture` its request, call or turn ID under
  an alias), `consume` (`stop` or `resume` reading the public stream),
  `cancel` (the language's idiom), `touch` and `wait_for_file`. Every event
  read is part of the recorded stream; after the last step the runner
  reads to `finished`.
- A `reply` names a captured request (`request`) or a literal
  `request_id`. Event matches compare `kind`, the turn alias and the listed
  `data` members recursively; `{"$alias": name}` matches a captured ID.
- Adapter handoff: the runner writes `{"adapter": ..., "case_dir": ...}`
  to `adapter.json` in the case directory and names that file in
  `AGENT_SUBPROCESS_CORE_TEST_ADAPTER` for a debug core, whose seam runs
  it; file actions resolve inside `case_dir`. A runner without the handoff
  fails an adapter case instead of running it without its adapter.
- `expect` checks the session result, `events` (`kinds` exactly,
  `in_order` as a subsequence, `absent`, `counts` per kind), `commands`
  (exactly one `command_result` per named command: `accepted` without an
  error, `rejected` with its code and optional reason; or `local_error`
  with `consumer_stalled` when the SDK failed the call without one),
  `core_stdin_closed`,
  `adapter` (the decisions the adapter received, whether it was
  interrupted, how many turns it started), `observed`, `released_locks`
  and `redacted`, as for runs.
- A `frames` case writes its `request.frames` as raw lines, the first one
  the operation frame (never `list_providers`, whose cases confine
  discovery through the inventory operation), replacing `{run_id}`,
  `{session_ref}` and `{cwd}`. Entries without `type` are runner steps:
  `wait_for_file`, `await_frame` (read until a frame read so far
  matches), `touch` and `release_reading`, with paths confined to the
  case directory. With `hold_reading` the runner reads nothing after
  `hello` until `release_reading` or the last step, so the core's writes
  block and its event lane fills. The runner keeps
  stdin open until the core's stdout ends, all within one case budget,
  fails on a write error, and first checks every frame the core wrote:
  a valid core-to-SDK frame of the operation's identity, sequences from 1
  without gaps, at most one `command_result` per command and exactly one
  `finished`, last. Then it checks `finished` (or `no_output`), `frames`
  (an ordered subsequence before `finished`), `counts` per event kind,
  `commands`, `exit_status`
  and `observed`, and the discovery confinement checks of run cases. Only the Rust harness runs them; SDK
  runners route them like `discover` and count them in `HOST_EXCLUDED`.

### SI2 session rules in every SDK

- The droppable set and every closed wire enumeration come from the
  schemas through `scripts/gen_protocol_tables.py`, which writes each
  SDK's table into its source; a drift test per SDK runs its `check`.
- The public queue of a session drops droppable kinds only; the overflow
  is sticky until the next `turn_finished`, then one `notice` with reason
  `stream_truncated` and that `turn_id` follows. With only non-droppable
  events queued the SDK stops reading the core.
- One serialized writer for commands; a command after `close` is a local
  error with a fixed message; the SDK holds no approval state and forwards
  replies unchanged.
- While a command awaits its result, or after `close`, the SDK keeps
  reading into a reserve at the tail of the public queue, bounded by
  `control_reserve_bytes` and by `session_queue_frames` frames, so frames
  of unread turns cannot accumulate and keep their order.
- Once the `close` result has been read, every frame that fits neither
  the queue nor the reserve is discarded and counted, protected frames
  included, and the stream ends with one `events_discarded` notice
  carrying the core's and the SDK's counts.
- A reserve that fills while a command awaits its result fails the await
  with `consumer_stalled`, closes the core's stdin and settles under the
  watchdog: on POSIX the SDK never kills the core; on Windows it kills the
  core at expiry.
