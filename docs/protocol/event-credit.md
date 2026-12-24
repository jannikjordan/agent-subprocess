# Negotiated event credit

Negotiate a bounded event window and validate the terminal command barrier.

```mermaid
sequenceDiagram
    participant SDK
    participant Core
    SDK->>Core: open_session with event_window
    Core-->>SDK: session_event
    SDK->>Core: event_credit after consumption
    Core-->>SDK: commands_done
    Core-->>SDK: remaining events
    Core-->>SDK: finished
```

## Negotiated interactive event credit

- A core lists `interactive_event_credit` in `hello.features`.
- An SDK opts in by adding `event_window: {"frames":512,"bytes":34603008}` to
  `open_session`.
- Both fields are required: frames is 1-512 and bytes is 33,554,432-34,603,008.
- Counts introduced by this extension require unsigned decimal integer tokens, without
  fractions or exponents.
- Duplicate recognized fields, missing fields, wrong types and arithmetic overflow are
  invalid.
- Unknown fields remain ignored.
- Invalid windows fail with `invalid_request` before provider launch.
- A valid window takes effect before startup output, including preparation failure.
- Without advertisement or selection, the complete legacy behavior applies and neither
  peer sends extension frames.

## Credit accounting

- Every non-droppable `session_event` except `command_result` consumes one frame and its
  exact encoded byte count, including LF and final sequence.
- The core reserves both atomically before writing and keeps an outstanding FIFO ledger.
- The window includes partial writes, pipe contents, decoded events and credit in
  transit.
- A blocked event stays at the FIFO head; receipts remain eligible.
- Sequence is assigned on selection, so intervening receipts can change the encoded
  size.
- Each legal core frame fits the minimum empty byte window.
- No queue lock is held during pipe I/O.

## Return credit

On public consumption the SDK sends credit through its sole stdin writer.

```jsonl
{"type":"event_credit","session_ref":"s1","through":17}
```

- The through value is 1 through unsigned 64-bit maximum and must name an outstanding
  credited event.
- It cumulatively acknowledges that exact FIFO prefix.
- Identity mismatch, unsolicited credit, duplicates, stale credit and future or
  noncredited sequences are invalid frames.
- Credit creates no command ID, receipt or event sequence.
- The core processes it before command admission.
- The SDK keeps only the latest unsent acknowledgement and services commands and credit
  fairly.
- Decoding stdout never waits for a credit write.

## SDK queues and receipts

- The SDK uses one FIFO bounded by the negotiated counts.
- Droppable events use only spare capacity and consume no credit.
- Before accepting a credited arrival, it evicts enough droppable events, suppresses
  further affected updates and emits one local `stream_truncated` immediately after that
  turn's terminal.
- Local notices return no credit.
- Validated receipts settle waiters immediately and have an independent limit of 16,385
  frames of 2,048 UTF-8 bytes each, including LF.
- Cancelling a waiter does not remove its public receipt.
- Iteration merges FIFO heads by wire sequence.
- Oversized rejected receipts replace only `error.message` with `The command was rejected.` after final sequence assignment.
- Identity, outcome, code and reason remain intact.
- A receipt still oversized after message replacement is a core framing failure.
- SDKs reject oversized receipts before settling waiters.
- Confirmed title writes use 256 independent permits, reserved before native dispatch
  and released after writing titles.
- Title permit saturation rejects the command with `cancelled/event_backlog_full`; command permits
  end after receipt writes.

## Terminal command barrier

After provider settlement, command rejection, turn completion and cleanup, the
core atomically seals receipt production. It finishes the current write,
flushes queued receipts, then emits exactly one priority barrier:

```jsonl
{"type":"commands_done","session_ref":"s1","provider":"codex","last_sequence":18,"ordinary_count":2,"close_id":null,"status":"failed","error_code":"provider_error"}
```

All fields are required. The barrier consumes no sequence.

| Field | Range | Meaning |
| --- | --- | --- |
| `type` | `commands_done` | Terminal receipt barrier |
| `session_ref`, `provider` | Session identity | Match open operation |
| `last_sequence` | 0 to unsigned 64-bit maximum | Preceding event sequence |
| `ordinary_count` | 0-16,385 | Independently recorded admitted ordinary command prefix, including command-limit rejection |
| `close_id` | Command ID or null | Separately admitted priority close |
| `status` | Session enum | Terminal status |
| `error_code` | Session error enum or null | Null exactly for `closed` |

- The SDK checks identity, sequence, the exact receipt set for that prefix and priority
  close, and terminal consistency.
- Unadmitted commands racing provider exit may remain unanswered; missing admitted
  receipts are errors.
- Successful explicit close requires its accepted receipt; idle closure needs none.
- Duplicate barriers, unsolicited barriers, receipts after the barrier and negotiated
  `finished` without a barrier are frame errors.

## Drain after the barrier

- On the barrier the SDK stops admission and policy submission, retires credit and
  settles unsent or unadmitted waiters with terminal failure or `session_closing`,
  preserving settled outcomes.
- The core permanently disables credit gating and drains remaining events in FIFO order,
  then writes `finished` last with matching status and error code.
- Valid acknowledgements already in transit can retire their outstanding ledger
  prefixes.
- No further stdin participation is required.
- EOF and ordinary provider exit preserve lossless events.
- During terminal reader backpressure the SDK pauses the ordinary exit watchdog, while
  an abandoned consumer retains the bounded stall failure.
- Explicit close or cancellation switches to counted draining even during that wait,
  merging discard accounting into one local `events_discarded` notice.
- Protected core frames and close grace remain unchanged.
- Malformed transport and unexpected stdout EOF retain the existing failure and cleanup
  behavior.

## Configured runs

- Configured `run` requests also select `interactive_event_credit` with the same
  optional `event_window`.
- Credits identify the run through `session_ref=run_id`.
- The bounded control reader accepts credit grants independently of approval replies;
  other interactive commands remain invalid for a one-turn run.
- Approval events use the shared event window and receipts use the independent command
  reserve.
- Ordinary run events retain their existing lossy 128-event SDK allowance.

- Configured runs seal commands with the same `commands_done` barrier before draining
  remaining events.
- A successful run uses `closed` in this control barrier and `succeeded` in its final
  run result; the SDK validates their equivalent outcomes.
- Failed run barriers carry the final error code.
- Configured run barriers accept the shared error codes, `limit_unsupported` and model
  selection errors.
- Older cores without the advertised credit capability keep the legacy configured
  control path.
