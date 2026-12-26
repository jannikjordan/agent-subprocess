# SDK cases

Run scripted core scenarios against the SDK transport and public API.

- `tests/conformance/sdk/<area>/<name>.json` follow [`sdk-case.schema.json`](../../src/protocol/schema/sdk-case.schema.json).
- They test an SDK's side of protocol 1 against [fake core](fake-core.md#fake-core), so
  no real core and no provider takes part.
- They sit outside `cases/`, which the wire harnesses and the Python runner read, and
  none of those loads them.
- The areas are `handshake` (the `hello` frame and the order of writes), `frames` (frame
  errors and ordering after `hello`), `settle` (EOF, exit, watchdog and cancellation)
  and `public` (what the public events show).

## Validation

- A runner validates every case it discovers against the schema before it routes the
  case by `scope`, with the validator the Rust schema tests use (`fake-core --check-sdk-cases`), and fails a case the schema rejects.
- It then fails a valid case with a member, value or variant it cannot execute, so no
  obligation passes unchecked.

## Case fields

- A case names the `operation`, its `request` and the `core` the SDK starts: a fake-core
  `scenario`, a path with nothing behind it (`missing`), or a file that cannot be
  executed (`not_executable`).
- `fake` adds one fake CLI scenario per provider as that provider's override, `control`
  says what the runner does besides starting the operation, and `expect` lists what is
  checked.
- A runner puts the SDK's own run ID where a scenario says `{run_id}`, so the scenario
  can echo it.
- Scenarios start with `stdin: on_demand`, `hello` and `read_stdin` for one byte, which
  waits until the SDK wrote its request, so a frame the core sends is usually a reply to
  it.
- `handshake/reply_right_after_hello` omits the barrier on purpose, and the handshake
  failure cases never reach it.
- A `transport` run request can list `opt_in` fields. The runner passes these through an SDK transport test hook.
- A name without a matching opt-in field stands for a feature of that name. This tests the `hello.features` gate with a synthetic feature before any public field opts in.

## Scope

- `scope` says what a runner needs.
- A `transport` case needs only the SDK's core process layer and is judged by the
  settled `result` and what fake-core saw.
- A `public` case needs the public queue and models and also judges the `events`; the
  runner checks that their sequence numbers run from 1 without gaps.
- Each runner asserts that it ran every case of its scope.

## Transport observations

Checks beyond the result and the events. They are obligations of the
runner, observed at the SDK's own transport layer, not guessed from what
fake-core read:

- `core.stdin` is `untouched` when the SDK wrote no byte, so no operation frame, and
  `request_prefix` when everything the core read, to EOF, is a nonempty strict prefix of
  the operation frame with no `cancel` frame.
  - `core.stdin_closed` and `core.flood` (a `flood` step finished, so the SDK kept
    draining) read the fake-core records `eof` and `flood_done`.
- `sdk_first_write` is the runner's own record of the SDK's write
  attempts, counted where the SDK calls write: `after_hello` (the first
  attempt came after the complete `hello` had been received) or `none` (no
  attempt at all). The fake core's `checkpoint` and `first_output` stay
  diagnostics.
- `core.reaped_by_sdk` means the runner observed the SDK terminate a live core and reap
  it before the runner released the scenario.
  - Every such scenario ends in (or waits at) a `wait_for_file` barrier on a release
    file the runner creates only after the operation settled (`touch_after_result`, or
    `touch_on_sdk_write.first` where the case needs an earlier release).
  - The fake's own exit, a failed read, or the barrier timing out does not count as
    proof.
  - The barrier timeout (20 s) is longer than the runner's own bound for such a case (10
    s at most), so a core that outlives the bound fails the case instead of passing by
    expiry.
  - Every spawned handshake failure checks it.

### Settlement fields

| `settle` member | Values or meaning |
| --- | --- |
| `armed_by` | `deadline`, `cancel`, `stdin_close`, `core_exit`; before `hello`, `terminate` (first cause of SDK kill) |
| `at` | `finished`, `expiry`, `eof_and_exit` |
| `core_alive` | Core still running at result |
| `stdout_closed` | SDK closed read handle at watchdog expiry |
| `once` | Settled exactly once |

Match the arm to its cause's trace record. The kill can follow much later during pending launch.

- `within_watchdog` checks result arrival within `watchdog_seconds` (or 30 s) plus runner scheduling slack of the arming event.
- For a partly written request, measure from observed stdin abort. Settlement depending on drained stdin cannot hang until the test timeout.
- The runner checks the order trigger, arm, expiry, settlement: the arm is at its
  trigger's instant (for the deadline, the deadline itself, even when its timer ran
  late), and the expiry exactly one watchdog period after the arm.
- `late_reply: refused` follows a `wait_for_file` that precedes a late `finished`.
- On POSIX fake-core's `write_failed` record must show `BrokenPipe` for that emit; on
  Windows the runner must have seen the SDK terminate the core before the release.
- Either way the operation does not settle a second time.
- A runner holds the processes at the barriers a scenario sets and fails a case whose
  SDK settled at another point.

### Other checks

- `transport_events` lists the event kinds the transport layer handed to
  its sink, finished included. A frame after `finished` never shows.
- `truncation` says how many live events the public stream kept before the
  one `stream_truncated` that immediately precedes `finished`. Exactly one
  such marker over the whole stream is part of the check itself.
- `sdk_frame` makes the runner check the complete operation frame the SDK wrote.
  - The scenario reads that line and runs `check_frame`, using the validator of the Rust schema tests for every SDK.
  - Require a valid verdict, exact equality between the line received and bytes the SDK attempted to write, and each listed field with its expected value.
- `result.text_repeat` compares a succeeded result's text too large to write
  out.
- `provider_launched: false` needs a `fake` scenario and means no fake CLI
  recorded an invocation. Every handshake failure case checks it and
  `core.stdin: untouched`.

## Runner controls

| Control | Effect |
| --- | --- |
| `control.cancel` | Cancel at startup or once core creates a file. |
| `touch_after_result` | Create file once operation settles, allowing core to act after result. |
| `touch_on_sdk_write.first` | Create file on first SDK write attempt; early-write case tests attempt itself. |
| `touch_on_sdk_abort` | Create file after SDK aborts stdin, after cancel readiness file appears; scenario resumes reading only after abort. |
| `watchdog_seconds` | Shorten 30 second watchdog. |
| `consume` | Same as other cases. |

- `hold_frame_until_exit` makes the runner keep draining the core's stdout and deliver
  `hello` and live events as usual, and hold only the complete terminal `finished` frame
  at the validation boundary.
- The runner creates the `held` file once it holds the terminal frame. The scenario waits for this file before exiting.
- Wait for SDK observation of exit, release the frame and assert order: held, exit seen, frame validated, settled. This ensures buffering before exit is known.
- A core that must exit on a `cancel` frame reads through the request and cancel line
  feeds with `read_stdin {lines: 2}` and then ends, so it releases only after the frame
  reached its own stdin, whatever the SDK does with stdin afterwards.

- With `deadline_after_started`, the runner starts a new deadline when it receives the
  fake core's `started` event after the request read.
- The optional `touch_on_deadline` file releases a scenario waiting for the SDK to
  observe the deadline.
- A transport case with `core.scenario` can use `deadline_after_file` to time a wait
  before `hello`.
- The runner keeps the normal launch budget until the SDK has attached the core and the
  runner has observed the named file relative to the scenario.
- At that file observation, the runner replaces the operation deadline.
- A case can specify only one of `deadline_after_started` and `deadline_after_file`.

## Coverage

| Area | Cases |
| --- | --- |
| `hello` | Missing, delayed past cancel, wrong type, absent or ill-typed `core_version`, wrong protocol. |
| `hello` framing | Non-UTF-8, non-object, unterminated, invalid byte within valid field (replacement decoding would accept), after another frame. |
| Size | `hello` exactly 32 MiB including LF accepted; one byte over rejected. |
| Handshake order | Reply immediately after `hello`; `hello` released only by early SDK write. |
| Startup | Missing or non-executable core. |
| Frame identity | Wrong `run_id` or `provider`, sequence gap. |
| Frame kinds | Core `stream_truncated` activity, event after `finished`, wrong `finished` shape for operation. |
| Inventory | Missing or reversed entries, valid inventory with distinct values. |
| Invalid frames | Invalid output, invalid output followed by flood. |
| Settlement | Buffered `finished` before exit, stdout EOF with live core, exit with child holding stdout. |
| Watchdog | `finished` then hung exit, `finished` after watchdog. |
| Exit without terminal | Without cancel, after cancel, after deadline (including partial answer). |
| Cancellation | Partly written request to nonreading core. |
| Truncation | Core `truncated` combined with SDK overflow, and SDK overflow alone: each yields 128 live events and one `stream_truncated`. |
