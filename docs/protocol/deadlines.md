# Deadlines and cancellation

Implement deadlines, cancellation, process cleanup and the watchdog.

- The SDK starts a monotonic deadline when the public operation is called, so startup
  and the handshake count.
  - It sends as `deadline_seconds` the budget left at the write, measured on its own
    clock.
  - The core starts its clock when it has received the complete request frame, not at
    `hello`.
  - Each side counts the time before the write once, on its own clock: time the SDK
    spends before reading `hello` or before writing does not shorten the run a second
    time.
  - Only pipe transit of the request goes uncounted.
- The frame is encoded before the core starts and the budget is stamped
  into a fixed-width slot. The last clock check before the write only
  authorizes it: a deadline that passes before that check means no request
  is written and the operation times out.
- The core checks the deadline before anything else in the request.
- Expired budget times out before setting, path or override validation or provider launch. Both inventory entries time out.
- A request still not fully written when the deadline passes is aborted:
  the SDK closes stdin, so the core sees a truncated first frame and exits
  without `finished`, and the operation settles `timed_out` at EOF and exit.

## Provider output and cleanup

- The deadline bounds provider processes and the output that decides their result, not
  the cleanup after them.
  - The core accepts output only before the deadline, by the clock, even when it runs
    late, and a CLI's exit counts only when the core observed it within the budget.
  - A descendant can hold the output streams open after the exit: the core reads them
    until they end, the deadline passes, or the forced stop leaves them open.
  - Each stop round allows 250 ms of reader idle time.
  - The idle window starts once every unfinished reader has been polled after exit and
    returned Pending (no bytes available to that read call).
  - A reader that has not been polled cannot start the idle clock.
  - Consuming stdout records or stderr bytes restarts the window.
  - The operation deadline and cancellation still bound every phase.
  - Two idle windows leave an open-stream error even when the writer escaped the process
    group or holds a duplicated handle outside the Windows job.
  - Empty containment does not extend the drain to the deadline.

Configured Codex runs share a 15-second close budget for stdout EOF, zero exit
and descendant settlement. The session allows 20 seconds for close and verdict
publication. The run deadline and cancellation can end that wait earlier.

If a configured Codex run has already failed when closing starts, Codex gets two seconds.

## Result at the deadline

- A CLI whose exit the core observes only after the deadline times out.
  - After an exit observed in time, a run with a terminal record decoded in time keeps
    that result however the drain ends, even when the drain, settling orphans or writing
    `finished` ends after the deadline.
  - Without one it times out at the deadline, or fails with `protocol_error` for a
    stream left open.
  - Such a `finished` is within the budget by these rules, so the SDK accepts it when it
    reads it after its own deadline, up to watchdog expiry.
- Required probes (help and account status) fail the same way when their
  output is incomplete. Optional metadata does not fail the operation: the
  version is left out, and Codex usage is reported without limits when the
  plan was read.
- The core enforces the budget on every provider process, including the
  version and account probes. It confirms provider cleanup before it
  writes `finished`.

## Cancellation

- A `cancel` frame and stdin EOF both request cancellation. Further
  `cancel` frames, and any frame after `finished`, have no effect. The
  core reads stdin and writes stdout on separate tasks, so cancellation,
  deadlines and cleanup never wait on a stalled stdout reader.
- Stdin EOF also covers a dead SDK host: the core requests termination
  of every provider process it owns at once, and exits once that cleanup
  is confirmed.

## Watchdog

The watchdog is defined by what the SDK can observe: frames it has read
and validated, and the core process exiting. It cannot observe when the
core writes a frame.

- The SDK starts one 30 second watchdog at the first of: the deadline
  passing, the SDK writing `cancel`, the SDK closing the core's stdin (for
  caller cancellation, after a [frame error](transport.md#frame-errors) or at stdout
  EOF), or the core exiting.
- Process exit alone never settles the operation. A core can write
  `finished` and exit before the SDK has read the frame, so after the core
  exits the SDK keeps reading stdout until EOF.
- The operation settles at the first of these observations:
  1. The SDK reads and validates `finished` before the watchdog expires.
     That frame is the result.
  2. Stdout reached EOF without a valid `finished` (none arrived, or an invalid frame
     came first and everything after it was discarded), and the core has exited.
     - The SDK closes the core's stdin when stdout ends and waits for the exit.
     - It then synthesizes the result: `cancelled` when the caller cancelled, `timed_out`
      when the deadline had passed, otherwise `failed` with `core_error`.
  3. The watchdog expires.
     - This takes precedence over every other outcome: the result is `failed` with
      `core_error`, the SDK closes the core's stdin, stops reading its stdout and closes
      its stdout read handle.
     - With the read end closed, a core still writing gets `EPIPE` (or `SIGPIPE`) instead
      of blocking on a full pipe, so it can finish cleanup and exit.
     - This also covers a core that exited while a leaked descendant holds stdout open.
- Whenever the SDK stops draining stdout, at EOF or at watchdog expiry, it
  closes its read handle. It never keeps an undrained handle open.
- After an invalid frame the SDK discards the frame and every later byte,
  `finished` included, but keeps draining stdout until EOF. A core blocked
  on a full pipe could otherwise never finish cleanup and exit.
- A settled result is final. A `finished` frame that arrives after the
  watchdog expired is never read as a result.
- Settling ends the caller's wait, not the watchdog.
  - After a `finished` frame the SDK closes the core's stdin, which arms the watchdog if
    nothing did before, and the watchdog runs until the core has exited and stdout is
    closed.
  - A core that stays alive past expiry is given up as above, closed pipes and, on
    Windows, the kill, while the settled result stays as it was.
  - The same holds after the SDK settled on its own failure.
- After successful handshake on POSIX, watchdog expiry leaves the core alive to own provider cleanup until it exits.
- Before `hello`, the SDK kills the core on every platform, as described under handshake.
- An event loop closed without running again leaves no core that got no request: its owner
  thread kills and reaps it.
- On Windows, the SDK kills the core at watchdog expiry; its job object ends the provider tree.
- Partial answer text never turns an interrupted run into a success, and
  public sequence numbers stay contiguous.
- For an inventory, a core failure yields the usual two entries, `codex`
  then `claude`, each with `error.code` `core_error`.
