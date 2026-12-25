# Session vectors and lifecycle checks

Check interactive codec vectors, lifecycle and the public API mapping.

## Interactive sessions

Python runs these cases through its interactive API or the named debug
test seam. The planned C# and Node.js runners will test the same behaviors.
[Interactive protocol](sessions.md#interactive-sessions)

### Interactive features

- `interactive` gates every interactive case on a provider CLI.
- `x_test_interactive` is the seam feature of the session loop: a debug core
    advertises it, so provider-neutral session cases run against a scripted adapter
    instead of a provider CLI.
  - Seam cases require `x_test_interactive`.
  - A raw (`frames`) seam case opens with `open_session`.
- `x_test_interactive_control` is an additional debug-only requirement for
  approvals, draining and control priority cases.
- The Rust harness runs every case whose `requires` its build ships
  (`core-features.json`) and reports the others as skipped by feature.

### Session codec vectors

`protocol/conformance/codec/session.json` covers:

| Vector | Expectation |
| --- | --- |
| Every `session_event` kind and session `finished` | Accepted, exact fields |
| Capped frames | `truncated` |
| Usage and notice counts | u64 bounds |
| Unknown core enumeration values | Rejected; pinned core never sends them |
| SDK-only `consumer_stalled` and `stream_truncated` from core | Rejected |
| `turn_id` | Wire identity rules |
| `open_session` and every command | Outbound member order and bytes, open identifiers unchanged |

- The same vectors cover the aggregate tool-data limit, deep structured JSON and
  mismatched error codes and reasons.

### Session lifecycle checks

- Each SDK proves these with an open session on the scripted adapter or a fake provider
  tree.
- The runner is the observer that always survives: it starts the SDK host (for host
  death, as a child process it can kill) and reads the provider tree's records and the
  core's process ID that the host reports at start.
- Every situation takes the same observations, each measured from the situation's trigger:

- (a) settlement: the public result, read through the API, and when it
  settled. In the host-death situation no public result exists; the runner
  records the moment it killed the host instead.
- (b) cleanup at settlement: at the moment (a) settles, every lock the case lists is
  released and no recorded provider process is alive.
  - The core confirms cleanup before it writes `finished`, so a result that settles
    while the core still owes cleanup fails, even when the tree ends later.
  - The one exception is settlement at watchdog expiry on POSIX, where the core stays
    the owner of cleanup: that situation checks (b) at (c) instead.
- (c) core exit: the core process exits, observed apart from stdout EOF,
  within `close_bound_seconds` plus `slack_seconds` of the trigger.
- (d) transport: stdin closed by the SDK where the situation says so, and
  stdout drained to EOF, or abandoned once the SDK watchdog expires (no
  earlier than the watchdog less `epsilon_seconds`, no later than the
  watchdog plus `slack_seconds`); never killed on POSIX.

Timings use `slack_seconds` and `epsilon_seconds` from the
[runner constants](runner-contract.md#runner-constants).

| Situation | Trigger | Observable outcome |
| --- | --- | --- |
| `close` during a turn | `close()` while the adapter runs a turn. | One accepted `command_result`, the turn ends `interrupted`, `finished` with `closed` is last; (b) at settlement. |
| Cancellation before the session is ready | Cancel while the adapter delays its report. | The session settles `cancelled` before any `send`; (b) at settlement. |
| Provider exit while draining | The adapter exits after `close`. | No deny is sent to a provider that is gone (adapter records); `finished` is last and the result names the failure; (b) at settlement. |

#### Host death with an open approval

**Trigger**

The runner kills the SDK host while the adapter holds an approval request.

**Observable outcome**

- (a) is the kill.
- Stdin EOF reaches the core, which denies the request (`approval_resolved` with
  `draining` where the provider can still be written to, in the adapter's records); (b)
  holds at (c): the tree has ended and the locks are released when the core exits within
  the bound.

#### Stalled consumer, normal close

**Trigger**

With only non-droppable frames queued and the consumer no longer reading events, the runner calls `close()`; the clock starts at that call, not when consumption stopped.

**Observable outcome**

- An awaited command gets its result from the reserve; `close` is accepted.
- `finished` with `closed` arrives and settles before watchdog expiry. (b) holds at settlement, so settlement before confirmed cleanup fails.
- (c) holds within `close_bound_seconds` plus `slack_seconds` of the call.

#### Stalled consumer, watchdog expiry

**Trigger**

The reserve fills while a command awaits its result: the SDK fails the await with `consumer_stalled` and closes the core's stdin, which arms the watchdog; the clock starts at that close. The adapter holds cleanup past the watchdog.

**Observable outcome**

- No `finished` is read; the session settles `failed` with `core_error` at expiry, no
  earlier than the watchdog less `epsilon_seconds` and no later than the watchdog plus
  `slack_seconds`, and (d) shows stdout abandoned then.
- On POSIX, the SDK must leave the core alive. Check (b) at (c).
- Start the (c) clock when the runner releases adapter cleanup after expiry. The core exits on its own within `close_bound_seconds` plus `slack_seconds`, with all locks released and no provider alive.
- On Windows the SDK kills the core at expiry and (b) holds at settlement.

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
