# Transport and handshake

Encode JSON lines and validate the core handshake before sending an operation.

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
| SDK | Before valid `hello` | Kill the core on every platform. See handshake outcomes below. |
| SDK | After `hello`, before valid `finished` | Discard invalid frame and all later bytes. Close stdin and drain stdout to EOF. |
| SDK | After valid `finished` | Ignore: result already settled. |
| Core | Attributable operation frame | Failed `finished` with `invalid_request`; no provider launch. |
| Core | Unattributable operation frame | No more frames; exit status 2. SDK reports `core_error`. |
| Core | After operation, before `finished` | Stop every provider, wait for cleanup, write failed `finished` with `invalid_request`. |
| Core | After `finished` | Ignore: core is exiting. |

An invalid operation is attributable for a `run` with valid `run_id` and `provider`, or any `list_providers` frame.
For inventory errors, both entries carry `invalid_request`.
Mid-operation errors are failures, even during cleanup after `cancel`.

After an SDK frame error, keep draining so a blocked write cannot prevent core exit.
Closing stdin requests cancellation and cleanup. The [watchdog](deadlines.md#watchdog) determines settlement.

| Cause | SDK settlement |
| --- | --- |
| Caller cancelled | `cancelled` |
| Deadline passed | `timed_out` |
| Otherwise | `failed` with `core_error` |

An SDK that follows the protocol pages never sends an invalid frame, so the core
rows guard against SDK defects and protect the provider processes.

- Run frames reject repeated recognized members before selector and mode validation.
- Escaped keys with the same decoded spelling count as repeated.
- Unknown members remain ignored.
- The Python encoder never emits repeated run members.

## Handshake

The SDK sends nothing until it has read and checked `hello`. The handshake
counts against the caller's deadline, and the outcome depends on what ends
it:

- The deadline passes before `hello` arrives: `timed_out` with `timeout`.
- The caller cancels before `hello` arrives: `cancelled` with `cancelled`.
- Otherwise `core_error`:
  - First frame malformed, oversized or other than `hello`.
  - Wrong `protocol` major version.
  - Missing required opt-in feature in `features` (missing list is empty).
  - Core exits or closes stdout without `hello`.

No provider process starts before the operation message, so in each of
these cases the SDK kills the core on every platform and has made no write
attempt. Conformance cases assert both, and that no fake CLI was launched.

- The first of these causes wins, in the order the SDK observed them; a deadline that
  falls on the same clock tick as an observation counts first.
- A cause does not interrupt a launch still in progress: the launch stays pending, and a
  core that attaches after a cause is killed at once, on POSIX too.
- Only watchdog expiry abandons a launch that never attaches.
- The result settles once the core has exited.
- The first cause, or an earlier exit of the core, arms the
  [watchdog](deadlines.md#watchdog): when the OS refuses the kill, or a descendant keeps
  stdout open after the core exited, expiry settles the operation as `failed` with
  `core_error`.
