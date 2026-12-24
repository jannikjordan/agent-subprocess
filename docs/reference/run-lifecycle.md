# Run lifecycle

Understand startup, deadlines, cancellation and process cleanup.

## Run and cancellation

- Every operation runs on one `agent-subprocess-core` process: the core that the
  platform wheel bundles, or the absolute path in `AGENT_SUBPROCESS_CORE_PATH`.
- That variable is trusted deployment input, it takes precedence over the bundled core,
  and the core is never searched on PATH.
- An empty or relative value raises `ValueError` from `Client()` and from a directly
  built `Session`; a core that is missing or cannot start gives `core_error` and starts
  no provider.
```mermaid
flowchart TD
    start[Start operation] --> check[Check request and launch requirements]
    check -->|ready| run[Run provider and drain output]
    check -->|failure| cleanup[Settle managed processes]
    run -->|result, cancellation or deadline| cleanup
    cleanup --> finished[Publish terminal outcome]
```

The SDK watchdog can settle a failed result before the core finishes cleanup. Image runs have their own bounded cleanup reporting.

### Executable selection

- `Client()` resolves the official CLI using PATH and the known locations in the
  [provider guide](discovery-and-versions.md#binary-discovery).
- The optional `executables` mapping selects a trusted absolute path or a tuple with the
  absolute executable path followed by fixed launcher arguments.
- Choose executables in deployment configuration.
- A directly built `Session(request, executable)` also accepts a relative program.
- Windows uses native `.exe` launchers and the default Proactor event loop.
- Each run checks that the CLI declares the options it needs and the subscription
  sign-in before sending the prompt.
- See [compatibility checks](discovery-and-versions.md#compatibility-checks).
### Start a run

- Use `await client.run(request)` to get a `RunResult` without a streaming consumer.
- `async with client.start(request) as session` starts a run.
- Use `session.events()` for one async event iterator, `await session.wait()` for the
  result and `await session.cancel()` to request cancellation.
- Events and `wait()` refer to the same run.
- A directly built `Session` resolves a relative program against the host's working
  directory.
- The SDK captures it with one synchronous `os.getcwd()` call on the session's first
  loop step, before another loop turn can change it.
- The owner thread resolves paths, converts request path objects, checks the executable
  and creates the core process.
- Leaving the context requests cleanup of a still-active run.
- Expected startup failures yield a session with a failed result and a `finished` event.
- A request the wire cannot carry (an invalid deadline, prompt text or run ID, an
  unknown provider, a permission profile that is not text) settles that way before the
  core starts, so no process is launched for it.
- A request rejection recorded by the owner before the watchdog expires takes priority
  over expiry.
### Startup bounds and ownership

- Startup guarantees bounded caller waiting, finite SDK-controlled startup waits and
  retries, and eventual owner termination once external operations return and the OS
  permits cleanup.
- Alongside the working directory snapshot, the event loop makes short synchronous calls
  to start the owner thread and attach pipes through asyncio.
- On POSIX, attachment includes inspecting the descriptors and setting them to
  nonblocking mode.
- A caller's `__fspath__()` or process creation can occupy the owner thread
  indefinitely.
- The owner keeps supervising a child even when cleanup outlasts the watchdog.
- If a kill is refused and stdin fails to close, a child waiting for EOF can stay alive.
- The owner retries once if it still owns an open stdin.
- On Windows, a failed close can leave a child-side pipe descriptor open and prevent
  EOF.
- If a paused loop has begun registering a pipe, the owner leaves that handle with the
  loop until it resumes or closes.
### Event loop shutdown

- A valid `finished` from the core settles the run at once, even while the core is still
  exiting; the SDK reaps it in the background under the watchdog below.
- If the event loop shuts down first (`asyncio.run` cancels remaining tasks), the SDK treats this as cancellation.
- It serves the core until exit or watchdog expiry. Shutdown waiting is bounded by that watchdog.
- Even an unawaited session publishes its terminal `finished` and result for a later loop.
- The core process has one owner from launch until it is reaped and its pipes are
  closed, a thread of the SDK's own that reaps it on every platform whether or not the
  event loop still runs, so asyncio's child watcher is never involved.
- If the caller closes the loop before the SDK closed the core's pipes, that owner
  closes them.
- A POSIX core still running at expiry keeps running to finish its provider cleanup: the
  SDK closes its pipes and drops the operation's state, and the owner reaps the core
  later, even after the loop closed, without calling back into a closed loop.
- On Windows the SDK kills the core at expiry and keeps serving it until the exit
  confirms the kill; a core the OS refuses to kill is left to its owner the same way as
  on POSIX.
- Use an application-owned run ID to route events and cancellation. The
  library supplies its own run ID for correlation. The native session ID has
  meaning only to its provider.
### Windows pipe drain

- For Windows probes and one-shot runs, a pending named-pipe read can be awaiting an
  IOCP completion with data already in flight.
- After CLI exit and after requesting job termination, the core waits for output EOF,
  cancellation or the operation deadline.
- Session preflight probes use the session startup deadline.
- An idle grace period cannot prove that these pipes have no unread output.
- A pipe that never completes its read reaches the deadline rather than a grace timeout.
- Established interactive sessions use separate close and stderr-drain bounds.
### Configured run settlement

- Configured one-turn close checks allow two seconds for provider scheduling after the
  answer.
- Codex shares that bound across stdout EOF, zero exit and descendant settlement, capped
  by the session close deadline.
- Claude gets the same exit and settlement allowance after stdout drain, capped by the
  run deadline.
- Exceeding the close bound is a `protocol_error`; cleanup must still confirm the
  provider tree has stopped before completion is reported.
### Event and answer bounds

- The core continually drains provider stdout and stderr, and the SDK drains the core.
- A client waiting without reading events can still finish.
- If the queue fills at 128 pending events, the remaining live updates are dropped and
  `stream_truncated` precedes `finished`.
- The core bounds its own output buffer too, so a reader that stalls the core can also
  get `stream_truncated` while the SDK queue still had room; it is one marker either
  way.
- The final result remains authoritative.
- The runner caps native records at 1 MiB and total emitted answer text at 4 MiB.
- Configured Claude runs apply a 4 MiB cumulative limit to answer previews and a
  separate 4 MiB limit to the reconciled final snapshot.
### Cancellation and provider cleanup

- Cancellation and deadline handling stop the managed process group on POSIX or the
  Win32 Job Object on Windows, then resolve the same terminal outcome for both readers.
- On POSIX the group leader stays unreaped until cleanup ends, so its group ID cannot be
  reused while the group is signalled.
- As in the Rust core, cleanup ends only once the process table shows the group gone:
  after the grace period every check follows a forced stop, and a refused signal is
  retried rather than reported.
- A provider process that cannot be ended therefore keeps the run from finishing for as
  long as it lives.
- A host where the library cannot list its own process group (on Linux, a `/proc` from
  another PID namespace) gets `provider_error` before any CLI starts.
- Process ownership is supported on Linux, macOS and Windows only; other POSIX systems
  fail with `provider_error` the same way.
- An exit status above 255 counts by its low byte, as `waitpid` reports it.
### SDK watchdog

- Watchdog exception: from the first of cancellation, the deadline, a broken protocol,
  the core's exit or the closing of its stdin, the SDK waits 30 s for its `finished`.
- If none comes, the result is `failed` with `core_error` and the SDK stops waiting.
- On Windows it kills the core, whose Job Object ends the provider tree, and waits for
  that exit.
- On POSIX, or when Windows refuses the kill, cleanup then stays with the core and is
  not awaited: the SDK closes its pipes to the core, drops the operation's state and
  leaves the process to its owner thread, which outlives the event loop.
- During startup, cancellation waits for the owner to confirm that no child was created
  or that it was reaped.
- If startup exceeds the watchdog, the SDK settles and releases the operation.
- The owner still kills and reaps any child whose process creation or pipe attachment
  outlasts the watchdog, even if the loop has stopped.
