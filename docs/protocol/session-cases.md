# Interactive case format

Drive scripted interactive cases and raw wire checks.

- The debug core advertises `x_test_interactive_control` for approval and shutdown
  cases.
- The Rust driver can pause wire reads until the adapter acknowledges an interrupt or a
  fake provider releases an OS lock.
- The Rust runner checks wire-byte bounds through settlement.
- The Python runner checks reserve and discard accounting in the SDK queue.

Session cases live in `protocol/conformance/cases/session/` (operation
`session`) and raw wire cases in `protocol/conformance/cases/frames/`
(operation `frames`), defined by
[`session-case.schema.json`](../../protocol/schema/session-case.schema.json).

- `request` is the public `SessionRequest` without `cwd` and
  `permissions`: the runner opens the session in the case's workspace with
  `user_cli`, and `workspace_trusted` defaults to true.
- `fake` gives each provider a fake CLI scenario, as in run cases.
  - Seam cases (`requires: ["x_test_interactive"]`) give an `adapter` instead: its
    `start` actions run when the provider starts, then one entry of `turns` per accepted
    `send` (a turn without an entry completes at once).
  - Approvals follow the wire's per-kind rules (the `approval` definition of `session-event.schema.json`).

  | Adapter action | Meaning |
  | --- | --- |
  | `report` | Provider-reported mode and workspace; omitted members equal request. |
  | `event` | Emit event. |
  | `updates` | Droppable frames as fast as core takes them. |
  | `snapshots` | `count` non-droppable `answer_snapshot` events of `text_bytes` each. |
  | `approval` | Named by `as`. |
  | `await_reply`, `withdraw`, `finish` | Approval or turn actions. |
  | `await_interrupt` | `await_interrupt_request` then `ack_interrupt`; case can separate them. |
  | `await_core` | Seam barrier for command admission or queuing `turn_finished` or `command_result`. |
  | `assert_core_pending` | Fail if milestone already occurred. |

  - `startup_control` reports the start or reply of a startup control request.
  - `stop_reading` leaves the control input open, `close_control` closes only that
    input, and `exit` ends the provider.
  - File and time actions are `sleep_ms`, `touch` and `wait_for_file`.

## Public API script

- `script` lists the runner's steps. They run in order through the public API:
  - `send`, `interrupt`, `set_mode`, `set_title`, `close`, `reply`: each named by `as`. `wait: false` sends without awaiting result; `await_command` waits later.
  - `await_event`: read until match; optionally `capture` request, call or turn ID under an alias.
  - `consume`: `stop` or `resume` public stream reading.
  - `cancel` (language idiom), `touch`, `wait_for_file`.
  - Every event read is part of the recorded stream; after the last step the runner
    reads to `finished`.
- A `reply` names a captured request (`request`) or a literal
  `request_id`. Event matches compare `kind`, the turn alias and the listed
  `data` members recursively; `{"$alias": name}` matches a captured ID.
- Adapter handoff: the runner writes `{"adapter": ..., "case_dir": ...}` to
  `adapter.json` in the case directory and names that file in
  `AGENT_SUBPROCESS_CORE_TEST_ADAPTER` for a debug core, whose seam runs it; file
  actions resolve inside `case_dir`.
  - A runner without the handoff fails an adapter case instead of running it without its
    adapter.

## Expected results

- `expect` checks the session result and:
  - `events`: exact `kinds`, subsequence `in_order`, `absent`, `counts` per kind.
  - `commands`: exactly one `command_result` per named command: `accepted` without error, `rejected` with code and optional reason, or `local_error` with `consumer_stalled` when SDK failed the call without one.
  - `core_stdin_closed`; `adapter` (received decisions, whether interrupted, number of started turns).
  - `observed`, `released_locks`, `redacted` as for runs.
  - In the Rust runner, `expect.timing` measures settlement from the operation write or
    from `from_command`, within `epsilon_seconds` and `slack_seconds`.

## Raw frames

- A `frames` case writes its `request.frames` as raw lines, the first one the operation
  frame.
  - No frame at any position is `list_providers`, whose cases confine discovery through
    the inventory operation; the runner refuses one before it starts the core.
  - It replaces `{run_id}`, `{session_ref}` and `{cwd}`.
  - Entries without `type` are runner steps: `wait_for_file`, `await_frame` (read until
    a frame read so far in the case matches), `touch`, `release_with_frame` (releases an
    SDK send and adapter completion from one file barrier), and `release_reading`, with
    paths confined to the case directory.
  - With `hold_reading` the runner reads nothing after `hello` until `release_reading`
    or the last step, so the core's writes block and its event lane fills.
  - A case with `held_control_result` parks the writer after it flushes `turn_started`,
    then queues the control results.
  - The reader samples the unread pipe and reads through `turn_started` before releasing
    the writer.
  - Every ordinary frame ahead of the named result must fit in the sampled prefix.
  - The interrupt case also requires a queued delta after the close result to prove the
    writer resumed before the discard cutoff.
  - The runner keeps stdin open until the core's stdout ends, within one budget that
    also bounds every write, fails on a write error, and stops reading past
    `MAX_RAW_FRAMES` frames or `MAX_RAW_BYTES` bytes, so a flood during a barrier stays
    bounded.
  - Validate every core output frame before checking expectations:
    1. Valid core-to-SDK variant and identity: `session_event` and session `finished` for `open_session`, otherwise `event` and run `finished`.
    2. Sequence starts at 1 without gaps.
    3. At most one `command_result` per command, never before its command was written (early reply cannot satisfy later `await_frame`).
    4. Exactly one `finished`, last.
  - In seam cases, the core records the IDs it admitted in `admitted-commands.json`, so
    the runner can require a result for each.
  - Every accepted `send` must have one pair of turn boundaries.
  - Then the raw runner checks `finished` (whose `type` is always `finished`) or
    `no_output`, `frames` (an ordered subsequence before `finished`), `counts` per event
    kind, `commands` (a list permits any listed outcome for a race), `exit_status` and
    `observed`, and the discovery confinement checks of run cases.
  - `no_output` excludes the frame expectations `finished`, `frames`, `commands` and
    `counts`; it combines with `exit_status` and `observed`, as in
    `command_as_first_frame`.
  - Only the Rust harness runs them; SDK runners route them like `discover` and count
    them in `HOST_EXCLUDED`.
- A run case whose result is `timed_out` settles no earlier than its
  deadline less `epsilon_seconds` and no later than the deadline plus
  `slack_seconds`, measured from the request write; the harness's own
  give-up budget only stops a hung core.

## SDK cases

- Public SDK session cases in `protocol/conformance/sdk/` use a scripted fake core.
- An optional `script` drives public session commands and event waits using the same
  step format as the interactive cases.
- When a script is present, `expect.events` can check the event sequence, counts, absent
  kinds and ordered patterns.
- These cases check the SDK's wire contract.
- [SDK case schema](../../protocol/schema/sdk-case.schema.json)
