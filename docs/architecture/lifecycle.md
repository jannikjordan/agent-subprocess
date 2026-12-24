# Deadlines and failure handling

How operations settle and how the core handles failure.

## Deadlines and cancellation

### Normal operation

1. The SDK starts a monotonic deadline at operation entry.
   It sends the remaining budget in `run` or `list_providers`, including startup and handshake time.
2. The core enforces that budget on the provider process and confirms cleanup before sending `finished` and exiting, as in 0.3.
3. A validated `finished` settles the public result immediately.
   The SDK reaps the core separately without making the caller wait.

Both operations end with exactly one `finished` after cleanup, including timeout, cancellation and startup failure.

### Watchdog

The SDK starts a 30 second watchdog on the first of these:

- Deadline passes.
- Cancellation is requested by a `cancel` frame or closing stdin.
- Core exits.

If the SDK has yet to receive and validate `finished` when the watchdog expires, it treats the core as defective.
Receipt counts because the SDK cannot observe when the core writes the frame.

Watchdog expiry takes precedence over every other outcome.
The SDK reports one `failed` result with `core_error` and closes the core's stdin.
It stops draining stdout and closes its read handle so a core still writing cannot block on a full pipe.

| Platform | Cleanup at watchdog expiry |
| --- | --- |
| POSIX | SDK never kills a live core. The core owns cleanup until it exits on its own. |
| Windows | SDK kills the core. The job ends the provider tree. |

The synthetic result is final. Discard any later terminal frame.
Tests cover `finished` before a hung exit and a late `finished` after the watchdog.

### Stalled reader

The core reads stdin and writes stdout on separate tasks.
Cancellation, deadlines and cleanup never wait on a stdout write.

| Writer queue | Behavior |
| --- | --- |
| Capacity | 256 frames |
| Full | Drop further `activity` and `answer_delta` frames |
| Retained | Latest `answer_snapshot` and reserved slot for `finished` |
| Result | Set `truncated: true` on `finished`. The final result stays authoritative. |

### Exit without a valid result

Process exit alone cannot settle a result. The SDK reads stdout to EOF first, since a buffered `finished` may still arrive.

If stdout ends without a valid `finished`, or after an invalid frame, the SDK closes stdin.
It drains and discards bytes after an invalid frame.
It waits for core exit or watchdog expiry.

On exit, the SDK synthesizes one public terminal result:

| Stop reason | Status |
| --- | --- |
| Caller cancelled | `cancelled` |
| Deadline forced the stop | `timed_out` |
| Other | `failed` with `core_error` |

Partial text keeps the interrupted status. Sequence numbers stay contiguous.

## Failure cases

| Case | Handling |
| --- | --- |
| Core binary missing, not executable or wrong platform | Failed result with `core_error` and an actionable message. No provider process starts. |
| Core failure during `list_providers` | The usual two entries, `codex` then `claude`, each with `error.code` `core_error`. |
| `hello` missing within the budget, malformed or incompatible | `core_error`. No provider process has started, so the SDK kills the core on every platform. |
| Core exits without `finished` | The SDK synthesizes the terminal result described under deadlines and cancellation. Provider cleanup follows [process containment](containment.md#process-containment), including its residual risk. |
| Oversized or unterminated frame from the core | `core_error`, then cleanup. |
| Oversized or malformed frame from the SDK | `invalid_request` from the core, after cleanup when a provider was running. See [frame errors](../protocol/transport.md#frame-errors). |
| SDK host dies | stdin EOF reaches the core, which kills every provider group or closes its job, then exits. |
| Consumer stops reading events | The SDK keeps draining core stdout and applies `stream_truncated`. |
| Deadline | Enforced by the core, which confirms provider cleanup before `finished`. The SDK's 30 second ceiling catches a hung core. |

The core cutover added `core_error` as a minor contract change recorded in the changelog.
