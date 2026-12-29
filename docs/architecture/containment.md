# Process containment

Why the core owns provider cleanup, and which risk stays.

## Process containment

The core owns provider cleanup. POSIX uses process groups and Linux child subreaping. Windows uses a Job Object assigned at creation, with kill-on-close.

See [process containment](../reference/process-containment.md#process-containment-in-the-rust-core) for the guarantees, checks and failure handling.

### Residual risk

A SIGKILL of the core, including an OOM kill, can leave Linux CLI descendants or the whole macOS CLI group running. On macOS, descendants that start their own session can escape group cleanup.

A supervisor would add complexity and have its own crash exposure. A later phase can add one if a consuming project needs it.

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
