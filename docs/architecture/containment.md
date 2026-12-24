# Process containment

How the core cleans up provider processes on each operating system.

## Process containment

The core owns provider cleanup. The OS covers the core's own death where it
can: the Windows job closes with the core, and on Linux the direct CLI
child receives a parent-death signal.

### POSIX

Each provider invocation, including version and account
probes, runs in its own process group, as it does today. The core owns
those groups and cleans each one up on every path it controls:

- normal completion, cancellation, deadline and protocol errors;
- stdin EOF, which covers the SDK host dying (an improvement on 0.3, where
  a killed Python host leaves the CLI group running);
- a Rust panic: the core builds with `panic = "abort"` and a panic hook that
  signals every live provider group before the process ends.

On Linux the core also sets `PR_SET_PDEATHSIG` on each provider child, so
the direct CLI process receives SIGKILL when the core dies.

The child arms
the signal, then compares `getppid()` with the core's PID and exits before
`exec` if the core already died.

The SDK signals
only the core process itself, never provider groups, so there are no stale
group IDs to reuse.

### Residual risk

 if the core alone is killed with SIGKILL (for example by the
OOM killer), descendants of the CLI on Linux and the whole CLI group on
macOS can outlive it.

Version 0.3 has the same exposure when its Python
host is killed. Closing it would need a supervisor process that outlives
the core with its own crash exposure, which is not worth the complexity
now.

The provider guide records the residual, and a later phase can add a
supervisor if a consuming project needs it.

On Linux the core is a child
subreaper, so a CLI descendant that starts its own session is still the
core's to kill and reap; on macOS it escapes this model, as it does today.

### Windows

The core creates a non-inheritable Job Object with
`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and assigns it at process creation
through `PROC_THREAD_ATTRIBUTE_JOB_LIST`, so no window exists in which a
provider process runs outside the job.

If job creation or assignment fails,
the run fails closed with `provider_error`, as today, and no provider
starts.

Nested jobs are supported on current Windows, including under a
parent job that denies breakaway.

When
the core exits for any reason, the last job handle closes and Windows ends
the provider tree. This replaces the Python bootstrap launcher in
`_windows.py`.

### Fault tests

Fault tests on macOS, Linux and Windows cover:

| Scenario | Fault |
| --- | --- |
| Probe or run | Kill the core |
| SDK host | Kill the host |
| Deadline | Fake CLI ignores SIGTERM and spawns a grandchild |
| Run (test build only) | Panic the core |
| Provider spawn | Hold spawn past cancellation and watchdog, check the core still reaps the provider |
| Concurrent probes | Grandchild holds a probe's pipes open |
| Activity flood | Stall SDK pipe |
| Windows job | Inject assignment failure |
| Windows parent job | Run under a parent job denying breakaway |
