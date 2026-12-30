# Session flow control

Implement bounded session queues and ordered shutdown.

## Backpressure, draining and order

[Negotiated event credit](event-credit.md#negotiated-interactive-event-credit) changes stdout
selection and SDK buffering. The provider backlog and cleanup bounds below
apply in both modes; the queue-and-reserve SDK rules describe the legacy path. The
core still serves it to older SDKs, the current Python SDK always uses credit.

- The core reads provider output at all times, also while the SDK does not read, so the
  provider's replies to control requests (an interrupt acknowledgement, a control
  response) are always read and acted on.
- It keeps two outbound lanes for the SDK and one writer that drains them:

- The control lane holds `command_result` frames, the priority frames in legacy mode:
  each is written ahead of queued events, after the frame being written.
  - The core reserves a result slot before admitting each command and returns it after
    writing the result.
  - The core admits at most `session_queue_frames` ordinary commands ahead of their written
    results.
  - The first `close` has its own admission and result slots.
  - The bounded stdin queue reserves a slot for an overflow marker.
  - After overflow the reader still recognizes the first `close`, `cancel`, EOF, and
    frame errors.
  - If the driver reaches the overflow marker first, it ends the session with
    `core_error`.
  - An earlier frame error takes precedence over a stop.
  - Turn boundaries use independent capacity reserved before accepting a `send`.
- The event lane holds every other `session_event` in the order the core produced it, so
  each turn's events stay in order and its `turn_finished` is never written ahead of
  them.
  - The event lane has `session_queue_frames` slots (`runner.json`) for ordinary events.
  - The event lane also reserves one `turn_finished`, one `session` event, a discard `notice`, and
    one `approval_resolved` for each published approval.
  - The writer emits these frames in event order.

## Full event lane

When the event lane is full the core keeps reading and parsing provider
output:

- Droppable frames (`answer_delta`, `tool_call` `updated`, `approval_review_started`) are discarded
  and counted. A completed tool call carries its full capped output, and
  the turn's `answer_snapshot` its full text, so nothing is lost but the
  progress.
- A provider control reply is handled at once and never queued: an
  interrupt acknowledgement ends the turn, and a command whose result
  depends on the provider gets its `command_result` in the control lane.
- During a turn, a non-droppable event that does not fit ends the turn to bound memory:
  1. Deny open approvals and interrupt the provider.
  2. Discard remaining turn events.
  3. End turn `failed` with code `cancelled`, reason `event_backlog_full`; `turn_finished` uses its reserved slot.
  - The session stays open.
- With no active turn, a session-level event that does not fit (`plan`,
  `usage`, `title`, `notice`) is discarded and counted; a `session` event
  uses its reserved slot, replacing a queued one that was not written
  yet.
- Discarded frames are counted, and the count goes out in one `notice`
  in the reserved notice slot: `updates_dropped` for droppable frames,
  `events_discarded` for others. While that slot is taken, further counts
  accumulate and go out in the next notice once it is free.
- The core rejects a `send` with `cancelled` and reason
  `event_backlog_full` while the previous `turn_finished` is still queued.
  The writer frees that slot when it takes the frame from the queue, before
  making it visible to a client that can immediately send another turn.

## Draining

Draining starts at `close`, `cancel`, stdin EOF, startup or control timeout, provider exit or core failure.

1. Stop forwarding droppable kinds. While provider input remains writable, deny all known and newly arriving approval requests.
2. Request an interrupt for an active turn.
3. Request stdin closure after the interrupt acknowledgement or halfway through `close_grace_seconds`. An idle session requests it immediately.
4. The adapter sends any pending refusals before closing stdin and confirms the cutoff.
5. For explicit or idle close, allow the provider the remainder of the grace period to exit after stdin closes. Other drain causes allow a short exit window after EOF.
6. If the provider is still running at the deadline, use the same process-tree cleanup as a run.

If a provider disconnects during explicit close before confirming the stdin cutoff, the session reports `provider_error`.

### Protected frames

- Protected frames are never discarded by the core: the `command_result`
  of every command read before draining (the `close` result included),
  the `turn_finished` of a running turn, each published approval's
  `approval_resolved`, and `finished`.
- On an ordinary end (provider exit, end of turn, stdin EOF) buffered
  non-droppable provider events and turn completion are written before
  `finished`.
- On `close` or `cancel` the core may discard queued events other than
  protected frames that it cannot deliver within `close_grace_seconds`;
  it counts them and reports the count in one `notice` with reason
  `events_discarded` in the reserved notice slot, written before
  `finished`.
- The core processes dispatch receipts already published at the drain
  deadline before reporting any unresolved write as lost.
- `finished` is the last frame, written after cleanup.

## SDK queue and reserve

Legacy SDK side, the same rules in every SDK:

- Its public queue drops droppable kinds only, and its overflow is sticky
  until the next `turn_finished`; then it emits one `notice` with reason
  `stream_truncated` and that `turn_id`, a reason the core never sends.
- When its public queue holds only non-droppable events and no command
  awaits a result, it stops reading the core, which then applies the
  rules above.
- While a command awaits its result, or after `close`, it keeps reading.
  - A `command_result` settles its awaiting command as soon as it is read.
  - All frames enter the public stream in read order. Beyond the queue bound, they enter a reserve at its tail, including protected frames.
  - Reserve bounds: `control_reserve_bytes` (at least frame cap plus 1 MiB) and `session_queue_frames` frames.
  - So events from many turns that nobody reads cannot accumulate, and a `turn_finished`
    never overtakes an earlier event.
  - When dropping an update frees an ordinary slot, the first frame from the reserve
    moves into that slot before the new event is queued.
- After `close` was written and before its result has been read, an
  event that fits neither
  the queue nor the reserve is discarded and counted, while a protected
  frame that does not fit means the consumer has stalled (below).
- After reading the `close` result, no result is pending. Discard and count all frames that fit neither queue nor reserve, including protected frames.
  End stream with one `events_discarded` notice carrying core and SDK counts.
  - No stall handling applies after that point.
- If a matching `command_result` settles the last pending command outside close draining
  and has nowhere to fit, the SDK holds that frame and applies backpressure before
  reading another frame.
  - The settled command keeps its result.
  - If a frame cannot fit while a result is still pending, the SDK fails the await with
    `consumer_stalled`, a code only SDKs use, closes the core's stdin (the core drains
    as on stdin EOF) and keeps draining and discarding stdout until EOF.
  - Settle under the [watchdog](deadlines.md#watchdog), as for runs.
  - POSIX: never kill the core, which owns provider cleanup. Close pipes at expiry.
  - Windows: kill core at expiry; its job object ends the provider tree.
- One writer serializes the SDK's commands; a command after `close` is a
  local error. The SDK holds no approval state and forwards replies
  unchanged.

## Session bounds

No session deadline exists.

| Bound | Effect |
| --- | --- |
| `startup_timeout_seconds` | Optional, default 120 s; bounds the session start |
| `approval_timeout_seconds` | Optional; denies an unanswered approval request. No timeout without it. |
| Provider control request | 30 s wall clock from start of write to reply, including blocked write; expiry is provider failure and drains. |
| `turn_deadline_seconds` | Optional; interrupts turn. |
| `idle_close_seconds` | Optional; closes idle session. A running sub-agent means the session is not idle. |

- The watchdog applies from `close`, `cancel` or stdin close as for a run.

## Frame errors in a session

- The rules of [frame errors](transport.md#frame-errors) apply with the session as the
  operation.
- A command after a run's or an inventory's operation frame, an `open_session` after the
  operation frame, a command that fails its schema or reuses a `command_id`: the core
  stops or drains the operation and writes a failed `finished` with `invalid_request`.
- A command as the first frame is not attributable: the core writes nothing more and
  exits with status 2.
- A command that repeats a recognized member receives a rejected `command_result` with
  `invalid_request` if its first `command_id` is valid and unused.
- For a repeated recognized member with a valid unused ID, the core leaves the session open and sends nothing to the provider for that command.
- Unknown members are ignored.
- A command value the schema accepts but the core does not offer receives a rejected
  `command_result`.
