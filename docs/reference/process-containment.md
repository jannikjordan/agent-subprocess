# Process containment

Process ownership and cleanup guarantees by operating system.

## Process containment in the Rust core

The `agent-subprocess-core` binary in `src/core/crates/core` implements protocol version 1 and holds the adapters, compatibility checks and discovery. The Python SDK runs every operation on it.

It cleans up every provider process on the paths it controls: completion, cancellation,
deadline, protocol errors, stdin EOF (the SDK host died) and a Rust panic, which aborts
after signalling every live provider group.

The core writes `finished` only after it has confirmed that the process tree is gone. After the grace period every check follows a forced stop of the whole tree, and a failed stop or check is retried.

A provider process that cannot be ended therefore keeps the core running for as long as it lives. The SDK watchdog then reports `core_error`, but the core still owns the cleanup until it ends.

On macOS and Linux every invocation, including version and account probes,
runs in its own process group:

- **Start:**
  - The child creates its group and reports ready.
  - The core registers the group, then lets the child continue.
  - The child marks every inherited descriptor above stderr close-on-exec, so the CLI
    gets no unrelated SDK handles.
  - It then starts the CLI with `execve`, which never searches PATH and never hands a
    file the OS refuses to execute to `/bin/sh`.
  - If the core dies before it lets the child continue, the child exits without running
    the CLI.
  - The core waits for the child's reports without blocking, so cancellation and the
    deadline also interrupt a start-up that hangs; a child that never passed the gate is
    killed and reaped directly.
- **Descriptors:**
  - The core lists its open descriptors before the fork (`/proc/self/fd` on Linux,
    `proc_pidinfo` on macOS) and the child marks exactly those.
  - Linux also applies `close_range(CLOSE_RANGE_CLOEXEC)` in the child when the kernel
    supports it, which covers the whole table at exec time.
  - On Linux either the list or `close_range` is enough; the run fails with
    `provider_error` only without both.
  - On macOS it fails without a complete list.
  - A descriptor the child cannot mark also fails the run with `provider_error` before
    the CLI starts, unless it was closed since the listing.
  - On macOS a descriptor that another core thread opens without close-on-exec between
    the listing and the fork would still be inherited.
  - The core's own code opens every descriptor close-on-exec, so only descriptors the
    SDK passed in at start-up need the listing.
- **Terminal:**
  - The core starts its own session, so no provider, probe or installer can open the
    host's terminal.
  - Terminal sign-in and the sign-in inventory keep the caller's session.
  - ⚠️ A core that already leads a process group when it starts cannot start a session and
    keeps the terminal. Examples are a job of an interactive shell or a launcher that sets
    the group.
  - The Python SDK starts the core in a new session itself.
- **Visibility:**
  - Before launch, the core checks it can list its own process group (`/proc` on Linux, `proc_listpids` on macOS).
  - Linux checks that `/proc` belongs to its PID namespace: `/proc/self` names its PID. On Linux 4.1 and later, `NStgid` in `/proc/self/status` must list that PID alone when reported.
  - Without that it fails with `provider_error`.
  - On Linux, `getpgid` locates processes with unreadable status, including `hidepid=1`, `hidepid=2` and non-dumpable processes.
  - Processes outside a provider group are skipped regardless of owner. Processes inside count as running unless `waitid`, without reaping, shows an exited child of the core, such as an adopted orphan. Cleanup retries for running processes.
  - The orphan drain reaps exited children.
  - With `hidepid=2` a process can be missing from `/proc` altogether, which the child
    subreaper below covers.
  - The leader's exit is proven by `waitid`, not by `/proc`, so a non-dumpable leader
    hidden even as a zombie still completes cleanup.
- **Confirmation:**
  - The group leader stays unreaped until the group is confirmed empty, so its group ID
    cannot be reused while the core or its panic hook may still signal it.
  - On Linux, group SIGKILL and fork complete atomically. After SIGKILL, the group is empty when only zombies remain with thread counts of at most one in `/proc/<pid>/stat`.
  - A zombie leader can still have a live thread, for example one stuck in kernel I/O.
  - Process status is read as bytes, so an unusual name of any process cannot break the
    scan.
  - On macOS a dying member can still finish a fork, so the listing must show the leader
    and nothing else.
- **Descendants outside the group (Linux):**
  - The core is a child subreaper, so every descendant whose parent died, also one that
    started its own session, becomes the core's child, whatever `/proc` shows of it.
  - Every such child descends from one of the operation's provider trees, so the core
    owns it.
  - Once per operation, after every provider tree is confirmed and released and before `finished`, the core drains adopted children.
  - The core reaps exited children with `waitid(P_ALL)`. It kills living children named in `/proc/self/task/*/children` (readable under `hidepid`) and the process groups they lead.
  - It repeats this until `waitid` reports no child left.
  - An orphan adopted while this runs, such as the child of a helper that was just
    killed, is caught by the next pass.
  - Without the child lists (a kernel built without `CONFIG_PROC_CHILDREN`) cleanup
    relies on the group scan alone.
  - On macOS a CLI that starts its own session still escapes cleanup.

The SDK signals only the core process itself. It never signals provider groups, avoiding stale group IDs.

## If the core is killed

On Linux the direct CLI child also receives SIGKILL through `PR_SET_PDEATHSIG` when the core dies.

The Linux child arms the signal, then checks `getppid()` against the core PID. It exits before `exec` if the core already died.

If the core alone is killed with SIGKILL, for example by the OOM killer, the CLI's
descendants on Linux and the whole CLI group on macOS can outlive it.

The fault tests assert this residual so a change in behavior is noticed.

## Windows job containment

On Windows each invocation starts inside a non-inheritable Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, assigned at creation through `PROC_THREAD_ATTRIBUTE_JOB_LIST`. No provider process runs outside the job, also under a parent job.

Nested jobs are supported, including under a parent job that denies breakaway.

When the core exits for any reason, Windows ends the provider tree. If the job cannot be created or assigned, the operation fails with `provider_error` and no provider starts.

When `CreateProcessW` fails for a reason other than the executable or its image, the core starts its own executable suspended in the same job to tell the two apart; if that probe is inconclusive the launch also fails with `provider_error`.

### Confirm termination

The job's active process count can reach zero before a process has terminated, so cleanup
does not rely on it alone.

The core keeps the CLI's process handle and, before every termination of the job (also the
one that frees output pipes a descendant holds after the CLI exited), opens a handle to
every process the job lists.

Requesting termination is separate from confirming it: after that best-effort pass the job
is always terminated at once.

A PID that could not be opened stays unresolved until a later attempt opens it or shows that it no longer exists, and `finished` waits until then.

If that never succeeds, cleanup retries without limit, as on POSIX, and the SDK watchdog reports `core_error`; the processes are already terminated.

If the job's process list could not be read, a member may have gone unseen, so
confirmation then also sweeps the system's process list, which keeps a process until
its object is deleted, and retains every process there that is in the job.

The sweep counts only a complete snapshot.

System and other users' processes routinely refuse to be opened. A refused process keeps
cleanup unconfirmed if its parent chain reaches a retained job member, including one
retained in the same sweep. Other refused processes are skipped.

A member whose parent ended before the core ever retained it breaks that chain, and is then
missed only if the core may not open it either, which needs a member that changed its own
security descriptor.

An unrelated refused process whose recorded parent ID a member reused keeps cleanup retrying
until it ends. Confirmation holds only when every handle has signaled, the job reports no
active process and no process joined the job during the check.

A process that joins and leaves the job between two checks, before Windows signals its
handle, is not observed. The checks run every 10 ms during cleanup, so this needs a member
that is created and killed within that window.
