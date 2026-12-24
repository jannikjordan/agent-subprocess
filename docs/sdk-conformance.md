# SDK runner contract

The Python SDK uses this runner contract. The planned C# and Node.js
runners will use it as well. The protocol guide defines fixtures,
routing, confinement, outcome accounting, run lifecycle checks, CI
triggers, size limits, API differences and prompt files.
[Protocol conformance suite](protocol.md#conformance-suite)

## Feature vocabulary

- The [case schema](../protocol/schema/conformance-case.schema.json) defines
  the feature names allowed in `requires`. The
  [core feature manifest](../protocol/conformance/core-features.json) lists
  the `hello.features` expected from release and debug builds.
- Provider inventory flags never appear in `requires`.
  `interactive_auto_review` and `interactive_full_access` indicate verified
  modes for a specific provider. The SDK uses the wire feature
  `interactive_permission_modes` before requesting either mode.
  [Core feature negotiation](protocol.md#versioning)
- A runner keeps one supported set, read from
  `sdks/<sdk>/supported-features.json`, with the features available in the
  SDK's public API. A case whose `requires` is
  not a subset is `FEATURE_SKIPPED` and named.
- Test-only features start with `x_test_`. They are never in a
  `supported-features.json`, never compared with a production core's
  `hello.features`, and a runner admits such a case only through an
  internal test seam and counts it in its own `SEAM_CASES`. Until its
  seam exists a runner reports such a case as `FEATURE_SKIPPED`. Against
  a release core such a case is not a feature skip: it needs the debug
  core, like a hook case, and joins the release skip set (protocol.md,
  release rule), so a strict release comparison still admits no feature
  skip of a production feature.
- [`protocol/conformance/core-features.json`](../protocol/conformance/core-features.json)
  lists the features each core build (`release`, `debug`) must advertise,
  and in `debug_only` the test seam features no release build lists.
  Runners check the core under test against it and skip by it, never by
  the core's own `hello.features`, so a core that stops listing a shipped
  feature fails instead of skipping that feature's cases.
- A missing feature defers only the obligations it gates for the case's
  scope and operation: the runner still checks every other member of the
  case and refuses one it cannot exercise.

The `answer_deltas` bit covers a true run selector. Cases that request it
declare `requires: ["answer_deltas"]`, including clean refusals. False is
omitted by SDKs and needs no feature. The fake-core transport cases prove
negotiation without enabling production evidence. Exact error fixtures use
`expect.result.error.message`; both runners compare the whole string,
including punctuation. Claude D's fake route uses the existing confined debug
fixture hook, the producer barrier and calibrated timing observer. The
production evidence table enables only the verified Claude routes listed
in the [provider guide](reference/results-and-events.md#provider-delta-support). Clean Codex delta
requests and all Claude report requests remain refused.

Observer calibration uses one locked sequence journal for native forwarding
and public delivery. It runs with fine clock samples, 15.6 ms ticks and a
constant tick, so causal ordering never depends on clock resolution.
Cross-process contention must retain one unique sequence. Clock samples
remain diagnostic; the run deadline bounds timeliness.

The `reports` bit covers the `report` event and its request field. Cases
that request it declare `requires: ["reports"]`, including refusals, and
runners adapt the case's `reports.reports` array to the SDK's public types.

The `output_schema` bit covers the wire vocabulary. Cases that request
it declare `requires: ["output_schema"]`, including refusals. Use
`output_schema_json` and `structured_output_json` for exact numeric
comparisons, and `output_schema_members` for Rust wire cases with repeated
field names. Inventory checks use explicit overrides in shared cases.
The confined Rust two-binary test checks run capability and interactive
fallback on separate installations.

## Runner constants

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

## Codec vectors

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

Python runs these cases through its interactive API or the named debug
test seam. The planned C# and Node.js runners will test the same behaviors.
[Interactive protocol](protocol.md#interactive-sessions)

### Interactive features

- `interactive` gates every interactive case on a provider CLI.
  `x_test_interactive` is the seam feature of the session loop: a debug
  core advertises it, so provider-neutral session cases run against a
  scripted adapter instead of a provider CLI. Seam cases require
  `x_test_interactive`.
  A raw (`frames`) seam case opens with `open_session`.
- `x_test_interactive_control` is an additional debug-only requirement for
  approvals, draining and control priority cases.
- The Rust harness runs every case whose `requires` its build ships
  (`core-features.json`) and reports the others as skipped by feature.

### Session codec vectors

`protocol/conformance/codec/session.json` holds the session vectors:
every `session_event` kind and the session `finished` (accepted with exact
field expectations), `truncated` on capped frames, counts at the u64
bounds in `usage` and notices, unknown enumeration values from the core
(rejected: a core pinned to the SDK never sends them), the SDK-only values
(`consumer_stalled`, a `stream_truncated` notice) when a core sends them
(rejected), the `turn_id` rules, and the outbound encoding of
`open_session` and each command (member order and bytes, open identifiers
passed through unchanged). The same vectors cover the aggregate tool-data
limit, deep structured JSON and mismatched error codes and reasons.

### Session lifecycle checks

Each SDK proves these with an open session on the scripted adapter or a
fake provider tree. The runner is the observer that always survives: it
starts the SDK host (for host death, as a child process it can kill) and
reads the provider tree's records and the core's process ID that the host
reports at start. Every row takes the same observations, each measured
from the row's trigger:

- (a) settlement: the public result, read through the API, and when it
  settled. In the host-death row no public result exists; the runner
  records the moment it killed the host instead.
- (b) cleanup at settlement: at the moment (a) settles, every lock the
  case lists is released and no recorded provider process is alive. The
  core confirms cleanup before it writes `finished`, so a result that
  settles while the core still owes cleanup fails, even when the tree
  ends later. The one exception is settlement at watchdog expiry on
  POSIX, where the core stays the owner of cleanup: that row checks (b)
  at (c) instead.
- (c) core exit: the core process exits, observed apart from stdout EOF,
  within `close_bound_seconds` plus `slack_seconds` of the trigger.
- (d) transport: stdin closed by the SDK where the row says so, and
  stdout drained to EOF, or abandoned once the SDK watchdog expires (no
  earlier than the watchdog less `epsilon_seconds`, no later than the
  watchdog plus `slack_seconds`); never killed on POSIX.

Timings use `slack_seconds` and `epsilon_seconds` from the
[runner constants](#runner-constants).

| Situation | Trigger | Observable outcome |
| --- | --- | --- |
| Host death with an open approval | The runner kills the SDK host while the adapter holds an approval request. | (a) is the kill. Stdin EOF reaches the core, which denies the request (`approval_resolved` with `draining` where the provider can still be written to, in the adapter's records); (b) holds at (c): the tree has ended and the locks are released when the core exits within the bound. |
| `close` during a turn | `close()` while the adapter runs a turn. | One accepted `command_result`, the turn ends `interrupted`, `finished` with `closed` is last; (b) at settlement. |
| Cancellation before the session is ready | Cancel while the adapter delays its report. | The session settles `cancelled` before any `send`; (b) at settlement. |
| Stalled consumer, normal close | With only non-droppable frames queued and the consumer no longer reading events, the runner calls `close()`; the clock starts at that call, not when consumption stopped. | An awaited command still gets its result from the reserve; `close` gets its accepted result, `finished` with `closed` arrives before the watchdog expires and settles the session; (b) at settlement, so a session that settles before the core confirmed cleanup fails; (c) within `close_bound_seconds` plus `slack_seconds` of the call. |
| Stalled consumer, watchdog expiry | The reserve fills while a command awaits its result: the SDK fails the await with `consumer_stalled` and closes the core's stdin, which arms the watchdog; the clock starts at that close. The adapter holds cleanup past the watchdog. | No `finished` is read; the session settles `failed` with `core_error` at expiry, no earlier than the watchdog less `epsilon_seconds` and no later than the watchdog plus `slack_seconds`, and (d) shows stdout abandoned then. On POSIX the core is not killed and (b) is checked at (c), whose clock starts when the runner lets the adapter's cleanup finish, after expiry: the core exits on its own within `close_bound_seconds` plus `slack_seconds` of that release, every lock is released and no provider is alive. On Windows the SDK kills the core at expiry and (b) holds at settlement. |
| Provider exit while draining | The adapter exits after `close`. | No deny is sent to a provider that is gone (adapter records); `finished` is last and the result names the failure; (b) at settlement. |

### Public API mapping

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

The C# and Node.js APIs are planned. Each SDK's parity map will record
the public names.

### Interactive case format

The debug core advertises `x_test_interactive_control` for approval and
shutdown cases. The Rust driver can pause wire reads until the adapter
acknowledges an interrupt or a fake provider releases an OS lock.
The Rust runner checks wire-byte bounds through settlement.
The Python runner checks reserve and discard accounting in the SDK queue.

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
  barrier for command admission or for queuing `turn_finished` or
  `command_result`), and `assert_core_pending` (fails if the milestone
  already occurred). `startup_control` reports the start or reply of a
  startup control request. `stop_reading` leaves the control input open,
  `close_control` closes only that input, and `exit` ends the provider.
  File and time actions are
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
  and `redacted`, as for runs. In the Rust runner, `expect.timing`
  measures settlement from the operation write or from `from_command`,
  within `epsilon_seconds` and `slack_seconds`.
- A `frames` case writes its `request.frames` as raw lines, the first one
  the operation frame. No frame at any position is `list_providers`, whose
  cases confine discovery through the inventory operation; the runner
  refuses one before it starts the core. It replaces `{run_id}`,
  `{session_ref}` and `{cwd}`. Entries without `type` are runner steps:
  `wait_for_file`, `await_frame` (read until a frame read so far in the
  case matches), `touch`, `release_with_frame` (releases an SDK send and
  adapter completion from one file barrier), and `release_reading`, with
  paths confined to the case directory. With `hold_reading` the runner
  reads nothing after `hello` until `release_reading` or the last step,
  so the core's writes block and its event lane fills. A case with
  `held_control_result` parks the writer after it flushes `turn_started`,
  then queues the control results. The reader samples the unread pipe
  and reads through `turn_started` before releasing the writer. Every
  ordinary frame ahead of the named result must fit in the sampled
  prefix. The interrupt case also requires a queued delta after the
  close result to prove the writer resumed before the discard cutoff.
  The runner keeps
  stdin open until the core's stdout ends, within one budget that also bounds every
  write, fails on a write error, and stops reading past `MAX_RAW_FRAMES`
  frames or `MAX_RAW_BYTES` bytes, so a flood during a barrier stays
  bounded. It first checks every frame the core wrote: a valid
  core-to-SDK frame of the operation's variant (`session_event` frames and
  a session `finished` for `open_session`, `event` frames and a run
  `finished` otherwise) and identity, sequences from 1 without gaps, at
  most one `command_result` per command, never one for a command it has
  not written yet (so an early reply cannot satisfy a later
  `await_frame`), and exactly one `finished`, last. In seam cases, the
  core records the IDs it admitted in `admitted-commands.json`, so the
  runner can require a result for each. Every accepted
  `send` must have one pair of turn boundaries. Then the raw runner checks
  `finished` (whose `type` is always `finished`) or `no_output`, `frames`
  (an ordered subsequence before `finished`), `counts` per event kind,
  `commands` (a list permits any listed outcome for a race),
  `exit_status` and `observed`, and the discovery confinement
  checks of run cases. `no_output` excludes the frame expectations
  `finished`, `frames`, `commands` and `counts`; it combines with
  `exit_status` and `observed`, as in `command_as_first_frame`. Only the
  Rust harness runs them; SDK runners route them like `discover` and count
  them in `HOST_EXCLUDED`.
- A run case whose result is `timed_out` settles no earlier than its
  deadline less `epsilon_seconds` and no later than the deadline plus
  `slack_seconds`, measured from the request write; the harness's own
  give-up budget only stops a hung core.

Public SDK session cases in `protocol/conformance/sdk/` use a scripted
fake core. An optional `script` drives public session commands and event
waits using the same step format as the interactive cases. When a script
is present, `expect.events` can check the event sequence, counts, absent
kinds and ordered patterns. These cases check the SDK's wire contract.
[SDK case schema](../protocol/schema/sdk-case.schema.json)

### Session queue rules

- The droppable set and every closed wire enumeration come from the
  schemas through `scripts/gen_protocol_tables.py`, which writes each
  SDK's table into its source; a drift test per SDK runs its `check`.
- The run-mode rules (`x-run-mode-rules` in `run.schema.json`) and the
  static run evidence (`protocol/run-evidence.json`) go through the same
  generator into each SDK and into the core (`run_rules/table.rs`). The
  generator refuses an unknown selector, feature, code or message field,
  a feature without its label, subject and remedy clauses, a duplicate
  rule or route (also one repeated under a new id), a fallback rule with
  any condition besides `unverified`, `min_features` outside the feature
  count, a singular `{subject}` in a rule that can name several features,
  and an evidence row without a receipt. Every remedy clause comes from the
  table, so no evaluator spells a setting.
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
- When the matching result settles the last pending command and the public
  queue and reserve are full, the SDK holds the result frame and pauses
  reads until there is room. The command settles on receipt.
- A reserve that fills while a command still awaits its result fails the await
  with `consumer_stalled`, closes the core's stdin and settles under the
  watchdog: on POSIX the SDK never kills the core; on Windows it kills the
  core at expiry.

The Python session conformance tests exercise the private queue. Unread
turns exercise each reserve limit with decoded wire frames.
The `close_without_consumer` fixture waits for event
lane overflow before closing. Its wire reader resumes at the debug adapter's
`cleanup-started` marker, after the discard cutoff. The Rust runner uses
`held_terminal_max_bytes` to bound the wire bytes through `finished` above
the sampled pipe prefix and the rest of one in-flight ordinary frame.
The debug writer records whether adapter cleanup completed at publication.
The Python test checks that record and the provider lock on receipt, then
drains the public queue and checks the combined discard notice.


The S8 codec vectors in `protocol/conformance/codec/event-credit.json` are
mandatory for Python, C# and Node.js on all three supported operating systems.
A context with `event_credit: true` selects the negotiated extension after
hello and open. `sent_commands` records command IDs and the priority-close flag
in actual stdin transmission order before inbound frames are decoded. These
vectors require exact prefix and receipt-set validation, strict counts and
terminal barrier consistency. The legacy session vectors require rejection
of an unsolicited barrier.
